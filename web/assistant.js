// The lab's embedded assistant: a small language model running in the browser on the user's GPU
// (WebLLM, WebGPU; weights downloaded once from Hugging Face and cached by the browser). It explains
// what the engine finds and guides the "find a signal" wizard. It never computes numbers itself:
// every ID, field, factor and verdict comes from the engine's tools (lab.rs), which it calls with
// Qwen's <tool_call> convention. Tool results are condensed to short text for a small context.

export const MODELS = [
  { id: 'Qwen3-4B-q4f16_1-MLC', label: 'Qwen3 4B · 3.5–4.5 GB free GPU memory (recommended)' },
  { id: 'Qwen3-8B-q4f16_1-MLC', label: 'Qwen3 8B · 6–7 GB (best explanations, slower)' },
  { id: 'Qwen3-1.7B-q4f16_1-MLC', label: 'Qwen3 1.7B · 2–2.7 GB (light)' },
  { id: 'Qwen3-0.6B-q4f16_1-MLC', label: 'Qwen3 0.6B · 1.5–2 GB (minimal: guidance only)' },
];
// when a model does not fit in the free GPU memory, the next smaller one is tried
const SMALLER = ['Qwen3-8B', 'Qwen3-4B', 'Qwen3-1.7B', 'Qwen3-0.6B'];

/** The build of a model this GPU can run: 16-bit float shaders when the GPU offers them,
 * otherwise the 32-bit build of the same model (WebLLM ships both). */
export async function pickBuild(modelId) {
  const a = await navigator.gpu?.requestAdapter({ powerPreference: 'high-performance' });
  if (!a) throw new Error('no WebGPU adapter: enable WebGPU (Chrome / Edge) or check the GPU driver');
  const info = a.info ?? {};
  if (info.isFallbackAdapter || info.architecture === 'swiftshader') {
    throw new Error('WebGPU is running on the CPU emulator (SwiftShader), not on the GPU: start the browser with GPU acceleration (on Linux: --enable-features=Vulkan --use-angle=vulkan)');
  }
  const f16 = a.features.has('shader-f16');
  return { id: f16 ? modelId : modelId.replace('q4f16_1', 'q4f32_1'), gpu: `${info.vendor ?? 'GPU'} ${info.architecture ?? ''}`.trim(), f16 };
}

const MAX_ROUNDS = 3; // tool rounds per turn; the last one must answer in words
const MAX_TOOL_TEXT = 2400;
const n = (v, d = 3) => (Number.isFinite(v) ? Number(v.toPrecision(d)) : v);
const fieldStr = (f) => `${f.start_bit}|${f.length} ${f.byte_order === 'big_endian' ? 'big-endian' : 'little-endian'} ${f.is_signed ? 'signed' : 'unsigned'}`;

export class Assistant {
  /** actions: { selectId(id), pinGauge(signalKey, style), startWizard({control, name, can_id}), state() -> {profile, selected, wizard} } */
  constructor({ engine, profiles, recordings, actions, onMessage, onStatus, onBusy }) {
    Object.assign(this, { engine, profiles, recordings, actions, onMessage, onStatus, onBusy });
    this.llm = null;
    this.model = null;
    this.history = []; // {role, content}
    this.busy = false;
    this.queue = [];
  }

  get loaded() { return Boolean(this.llm); }

  /** Loads the model, or the next smaller one when the GPU runs out of memory (other tabs and
   * apps share it). Returns the model id that runs. */
  async load(modelId) {
    if (!navigator.gpu) throw new Error('this browser has no WebGPU: use a recent Chrome or Edge');
    const webllm = await import('./vendor/web-llm.js');
    let base = modelId.replace(/-q4f(16|32)_1-MLC$/, '');
    for (;;) {
      const build = await pickBuild(`${base}-q4f16_1-MLC`);
      // 32-bit builds keep 4 bytes per cached value: a shorter context keeps them in memory
      const context = build.f16 ? 8192 : 4096;
      this.onStatus?.(`loading ${build.id} on ${build.gpu}${build.f16 ? '' : ' (no 16-bit shaders: the 32-bit build)'}…`);
      const worker = new Worker(new URL('./llm-worker.js', import.meta.url), { type: 'module' });
      try {
        this.llm = await webllm.CreateWebWorkerMLCEngine(worker, build.id, {
          initProgressCallback: (p) => this.onStatus?.(p.text),
        }, { context_window_size: context });
        this.model = build.id;
        this.context = context;
        const smaller = base !== modelId.replace(/-q4f(16|32)_1-MLC$/, '');
        this.onStatus?.(`ready: ${build.id} on ${build.gpu}${smaller ? ` — a smaller model, because the GPU memory was short: its explanations are less reliable. Close GPU-heavy tabs and press Reload for ${modelId.split('-q4')[0]}.` : ''}`);
        return build.id;
      } catch (e) {
        worker.terminate();
        const oom = /device was lost|out of memory|OOM/i.test(String(e?.message ?? e));
        const next = SMALLER[SMALLER.indexOf(base) + 1];
        if (!oom || !next) throw e;
        this.onStatus?.(`${base} does not fit in the free GPU memory (close other GPU-heavy tabs to use it); trying ${next}…`);
        base = next;
      }
    }
  }

  async unload() {
    await this.llm?.unload?.();
    this.llm = null;
    this.onStatus?.('not loaded');
  }

  stop() { this.llm?.interruptGenerate?.(); }

  // --- the model's tools: the engine (condensed) plus a few UI actions ---
  tools() {
    const id = { type: 'string', description: 'CAN id in hex, e.g. 0x2E4' };
    const rec = { type: 'string', description: 'recording name (see list_recordings)' };
    const fld = { recording: rec, can_id: id, start_bit: { type: 'integer' }, length: { type: 'integer' }, byte_order: { type: 'string', enum: ['little_endian', 'big_endian'] }, is_signed: { type: 'boolean' } };
    const t = (name, description, properties = {}, required = []) => ({ type: 'function', function: { name, description, parameters: { type: 'object', properties, required } } });
    return [
      t('bus_overview', 'All IDs on the bus now: rate, payload, which bits change (C counter/checksum, S continuous, E event), the profile message name.'),
      t('inspect_id', 'One ID in detail: per-byte bit classes and change counts, recent payloads, decoded profile signals.', { id }, ['id']),
      t('list_signals', 'The signals of the active vehicle profile: field, scale, unit, live value, how each was found and verified.'),
      t('list_recordings', 'Recordings made in this browser (name, duration, reference).'),
      t('survey', 'Which IDs and bytes changed during a recording, optionally against an idle baseline recording.', { recording: rec, baseline_recording: rec }, ['recording']),
      t('correlate', 'Rank the IDs that follow the control moved during a recording (type events for on/off actions).', { recording: rec, type: { type: 'string', enum: ['continuous', 'events'] } }, ['recording']),
      t('bitsearch', 'The exact field in one ID that follows the control of a recording.', { recording: rec, can_id: id }, ['recording', 'can_id']),
      t('propose_scales', 'Plausible scales for a located field, with what each reads at the recording landmarks.', { ...fld, quantity: { type: 'string', enum: ['steering_angle', 'pedal_percent', 'speed_kmh', 'rpm', 'temperature_c', 'other'] } }, ['recording', 'can_id', 'start_bit', 'length']),
      t('verify', 'Verify a profile signal on a recording (landmarks true for wizard follow runs).', { recording: rec, signal: { type: 'string' }, landmarks: { type: 'boolean' } }, ['recording', 'signal']),
      t('start_wizard', 'Start the guided "find a signal" run: the user follows a virtual steering wheel or pedal (or tracks another control with a slider) while the lab records; the lab then locates the field and asks the user to pick the scale.',
        { control: { type: 'string', enum: ['steering', 'accelerator', 'brake', 'other'] }, name: { type: 'string', description: 'DBC signal name, e.g. SteeringAngle' }, can_id: { type: 'string', description: 'only if the user named a specific ID; the lab finds the ID itself' } }, ['control', 'name']),
      t('select_id', 'Show one ID in the traffic view (heatmap and history) for the user.', { id }, ['id']),
      t('pin_gauge', 'Save a gauge for a profile signal on the dashboard.', { signal: { type: 'string', description: 'CANID/Name, e.g. 0x2E4/SteeringAngle' }, style: { type: 'string', enum: ['dial', 'bar', 'trend', 'number'] } }, ['signal']),
    ];
  }

  async runTool(name, a = {}) {
    const E = (t, args) => this.engine.call(t, args);
    switch (name) {
      case 'bus_overview': {
        const [s, layout] = await Promise.all([E('bus_summary', { limit: 200 }), E('layout')]);
        const names = new Map(layout.messages.map((m) => [m.id, m.name]));
        // spelled out: a small model misreads compact codes
        const kinds = ([c, sb, e]) => {
          const k = [c && `${c} counter/checksum bits`, sb && `${sb} continuous bits`, e && `${e} event bits`].filter(Boolean);
          return k.length ? `changing: ${k.join(', ')}` : 'static: no bit has changed';
        };
        const rows = s.ids.filter((x) => !x.muted && !x.stale).slice(0, 60)
          .map((x) => `${x.id}${names.has(x.id.split('@')[0]) ? ` (profile message ${names.get(x.id.split('@')[0])})` : ''}: ${n(x.hz)} Hz, ${x.dlc} bytes [${x.data}], ${kinds(x.dynamic_bits)}`);
        return `${s.active_ids} IDs, ${n(s.frames_per_sec)} frames/s, load ${s.bus_load_pct ?? '?'}%. Profile signals: ${s.dbc_signals}.\n${rows.join('\n')}`;
      }
      case 'inspect_id': {
        const h = await E('heatmap', { id: a.id, history: 8 });
        return [`${h.id} ${n(h.hz)} Hz dlc ${h.dlc}, ${h.count} frames. Bit grid per byte (bit7..bit0): ${h.legend}`, ...h.grid.map((g, i) => `byte ${i}: ${g}`),
          `changing bits: ${(h.dynamic_bits ?? []).map((b) => `bit ${b.bit} (${b.class}, ${b.changes} changes)`).join(', ') || 'none'}`,
          `decoded: ${(h.decoded ?? []).map((d) => `${d.name}=${n(d.value)} ${d.unit}`).join(', ') || 'no profile signals'}`,
          `recent payloads: ${(h.history ?? []).slice(0, 6).map((x) => x.data).join(' | ')}`].join('\n');
      }
      case 'list_signals': {
        const [layout, values] = await Promise.all([E('layout'), E('values')]);
        const prov = this.profiles.active?.signals ?? {};
        const rows = layout.messages.flatMap((m) => m.signals.map((s) => {
          const key = `${m.id}/${s.name}`;
          const p = prov[key] ?? {};
          const v = values[key];
          return `${key}: ${fieldStr(s)} ×${s.factor} +${s.offset} ${s.unit} · now ${v ? `${n(v.value, 4)} ${s.unit}` : 'not on the bus'} · ${p.verified ?? 'unverified'}${p.method ? ` · found by ${p.method}` : ''}`;
        }));
        return `Profile ${this.profiles.active?.name ?? '(none)'}: ${rows.length} signals\n${rows.join('\n')}`;
      }
      case 'list_recordings': {
        const r = await E('list_recordings');
        return r.recordings.map((x) => `${x.name}: ${n(x.duration_s)} s, ${x.frames} frames, ${x.ids} IDs, reference ${x.reference_values} values, ${x.reference_anchors} anchors, ${x.reference_events} marks`).join('\n') || 'no recordings';
      }
      case 'survey': {
        const s = await E('survey', { recording: a.recording, baseline_recording: a.baseline_recording || undefined, limit: 30 });
        return [`${s.unique_ids} IDs (${s.static_ids} static) in ${n(s.duration_s)} s${s.baseline ? ` vs ${s.baseline}` : ''}`,
          ...s.ids.map((x) => `${x.id} ${n(x.hz)} Hz bytes ${x.byte_map} changing ${x.changing_bits}${x.repeat_unit ? ` repeats ${x.repeat_unit}` : ''}`), ...(s.notes ?? [])].join('\n');
      }
      case 'correlate': {
        const c = await E('correlate', { recording: a.recording, type: a.type ?? 'continuous', limit: 6, max_lag_s: 3 });
        if (a.type === 'events') return JSON.stringify(c).slice(0, MAX_TOOL_TEXT);
        return [`${c.candidates_tested} fields tested; ${c.hint ?? ''}`, ...c.ranked.map((x, i) => `${i + 1}. ${x.id} ${fieldStr(x)} R²=${n(x.r2)} spearman=${n(x.spearman)} lag=${n(x.lag_s, 2)} s`)].join('\n');
      }
      case 'bitsearch': {
        const b = await E('bitsearch', { recording: a.recording, can_id: a.can_id });
        const w = b.winner;
        return [`${b.id}: changing bits ${b.changing_bits}`, w ? `winner ${fieldStr(w)} R²=${n(w.r2)} plausibility=${n(w.plausibility)}` : 'no winner',
          `decision: ${b.decision}`, ...b.top.slice(0, 3).map((x) => `alt ${fieldStr(x)} R²=${n(x.r2)}`), b.scale_check ?? ''].join('\n');
      }
      case 'propose_scales': {
        const p = await E('propose_scales', a);
        return [`${p.id} ${p.field} as ${p.quantity ?? 'unknown quantity'}`, ...p.options.slice(0, 5).map((o) => `×${o.factor} ${o.offset ? `${o.offset > 0 ? '+' : ''}${o.offset} ` : ''}${o.unit}${o.as_quantity ? ` (${o.as_quantity})` : ''}: reads ${o.readings.map(([l, v]) => `${l.replace(/^step \d+: /, '')}=${n(v)}`).join(', ')}; ${o.why.join('; ')}`),
          ...(p.warnings ?? []).map((w) => `warning: ${w}`)].join('\n');
      }
      case 'verify': {
        const v = await E('verify', { recording: a.recording, signal: a.signal, landmarks: Boolean(a.landmarks) });
        return `${v.verdict}${v.mode ? ` (${v.mode})` : ''}. ${(v.reasons ?? []).join('; ')} ${(v.checks ?? []).map((c) => `${c.check}: ${c.ok ? 'ok' : 'failed'} (${c.detail})`).join(', ')}${v.next_action ? ` Next: ${v.next_action}` : ''}`;
      }
      case 'start_wizard':
        await this.actions.startWizard({ control: a.control, name: a.name, can_id: a.can_id });
        return `The wizard started (${a.control}, signal ${a.name}). The user now follows the instructions on screen; you will get the results when the analysis is done.`;
      case 'select_id':
        this.actions.selectId(a.id);
        return `${a.id} is now shown in the traffic view.`;
      case 'pin_gauge':
        await this.actions.pinGauge(a.signal, a.style ?? 'dial');
        return `Gauge saved for ${a.signal}.`;
      default:
        throw new Error(`unknown tool ${name}`);
    }
  }

  #system(withTools = true) {
    const st = this.actions.state();
    return `You are the assistant of CAN Lab, a browser workbench for reverse engineering a vehicle's CAN bus. You help the user understand the traffic and extend the active vehicle profile (a DBC file).

Ground rules:
- Every number you state (IDs, bits, factors, values, verdicts) must come from a tool result in this conversation. If you don't have it, call a tool. Never guess a scale.
- To find a new signal (steering, pedals, anything the user can move), offer and use start_wizard. The lab records while the user follows instructions, then shows scale options; the user chooses.
- Bit classes: C = counter or checksum (changes every frame, not a physical value), S = continuous (a quantity that moves smoothly), E = event (flags, buttons, states).
- Explain briefly and concretely, in the user's language. Short paragraphs, no tables unless asked.

Current state: vehicle profile ${st.profile ?? 'none (ask the user to create one)'}; selected ID ${st.selected ?? 'none'}; wizard ${st.wizard ?? 'idle'}.${withTools ? '' : '\n\nAnswer the user now in plain words, from the information above. Tools are not available for this answer.'}`
      + (!withTools ? '' : `

# Tools

You may call one or more functions to assist with the user query.

You are provided with function signatures within <tools></tools> XML tags:
<tools>
${this.tools().map((t) => JSON.stringify(t)).join('\n')}
</tools>

For each function call, return a json object with function name and arguments within <tool_call></tool_call> XML tags:
<tool_call>
{"name": <function-name>, "arguments": <args-json-object>}
</tool_call>`);
  }

  /** A user message (or a lab event to comment on). Serialised: one conversation turn at a time. */
  ask(text, { event = false } = {}) {
    return new Promise((resolve) => {
      this.queue.push({ text, event, resolve });
      if (!this.busy) this.#drain();
    });
  }

  async #drain() {
    this.busy = true;
    this.onBusy?.(true);
    while (this.queue.length) {
      const q = this.queue.shift();
      try { await this.#turn(q.text, q.event); } catch (e) { console.error('assistant turn', e); this.onMessage?.({ role: 'error', text: `${e?.name ?? 'Error'}: ${e?.message || String(e) || 'unknown'}` }); }
      q.resolve();
    }
    this.busy = false;
    this.onBusy?.(false);
  }

  async #turn(text, event) {
    if (!this.llm) throw new Error('load the assistant model first');
    this.onMessage?.({ role: event ? 'event' : 'user', text });
    this.history.push({ role: 'user', content: text });
    const done = new Map(); // tool calls already run in this turn: a small model tends to repeat them
    for (let round = 0; round < MAX_ROUNDS; round++) {
      const last = round === MAX_ROUNDS - 1;
      const system = this.#system(!(last || event));
      const messages = [{ role: 'system', content: system }, ...this.#fit(system)];
      // small models follow the last user message more than the system prompt
      if (last && !event) messages.push({ role: 'user', content: 'Now answer my question in plain words, using the tool results above. Do not call any tool.' });
      const bubble = this.onMessage?.({ role: 'assistant', text: '', streaming: true });
      let out = '';
      const chunks = await this.llm.chat.completions.create({ messages, stream: true, temperature: 0.3, max_tokens: 700, extra_body: { enable_thinking: false } });
      for await (const ch of chunks) {
        out += ch.choices[0]?.delta?.content ?? '';
        bubble?.update(visible(out));
      }
      let calls = (last || event) ? [] : parseToolCalls(out);
      bubble?.update(visible(out), { done: true });
      this.history.push({ role: 'assistant', content: out });
      if (!calls.length) {
        if (!visible(out) && !last) {
          // only tool calls we refused, or nothing: ask once more for words
          this.history.push({ role: 'user', content: 'Answer in plain words now, from the results above.' });
          continue;
        }
        return;
      }
      const results = [];
      let fresh = 0;
      for (const c of calls) {
        const key = `${c.name} ${JSON.stringify(c.arguments ?? {})}`;
        let r;
        if (done.has(key)) {
          r = 'You already have this result above. Do not repeat calls: answer the user now.';
        } else {
          fresh++;
          try { r = await this.runTool(c.name, c.arguments ?? {}); } catch (e) { r = `error: ${e.message}`; }
          r = String(r);
          if (r.length > MAX_TOOL_TEXT) r = `${r.slice(0, MAX_TOOL_TEXT)}\n…(truncated)`;
          done.set(key, r);
          this.onMessage?.({ role: 'tool', name: c.name, args: c.arguments, text: r });
        }
        results.push(`<tool_response>\n${r}\n</tool_response>`);
      }
      this.history.push({ role: 'user', content: results.join('\n') });
      if (!fresh) round = MAX_ROUNDS - 2; // only repeats: the next round answers
    }
  }

  /** The recent conversation, within the context window: roughly 3 characters per token, room
   * for the system prompt and the reply; older tool results shortened first, then old turns dropped. */
  #fit(system) {
    const budget = (this.context ?? 4096) * 3 - system.length - 700 * 3;
    let h = this.history.map((m, i, all) => (i < all.length - 3 && m.content.startsWith('<tool_response>') ? { ...m, content: `${m.content.slice(0, 400)}…` } : m));
    const size = () => h.reduce((n, m) => n + m.content.length, 0);
    while (h.length > 1 && size() > budget) h = h.slice(1);
    while (h.length > 1 && h[0].role !== 'user') h = h.slice(1);
    if (size() > budget) h = h.map((m) => ({ ...m, content: m.content.slice(-Math.max(500, budget)) }));
    return h;
  }

  reset() { this.history = []; }
}

export function parseToolCalls(text) {
  const calls = [];
  for (const m of text.matchAll(/<tool_call>\s*([\s\S]*?)\s*<\/tool_call>/g)) {
    try {
      const j = JSON.parse(m[1]);
      if (j?.name) calls.push({ name: j.name, arguments: typeof j.arguments === 'string' ? JSON.parse(j.arguments) : j.arguments });
    } catch { /* malformed call: ignored */ }
  }
  return calls;
}

/** What the user sees of a reply: without tool calls or thinking. */
function visible(text) {
  return text.replace(/<think>[\s\S]*?(<\/think>|$)/g, '').replace(/<tool_call>[\s\S]*?(<\/tool_call>|$)/g, '').trim();
}

/** A wizard event, as a message for the assistant to explain. */
export function wizardEventText(ev) {
  if (ev.stage === 'choose') {
    const ids = [...new Map((ev.candidates ?? []).slice().reverse().map((x) => [x.id, x])).values()].reverse().slice(0, 3).map((x) => `${x.id} (R²=${n(x.r2)})`).join(', ');
    const reads = (o) => {
      const vals = o.readings.map(([, v]) => v);
      return `extremes ${n(Math.min(...vals))} … ${n(Math.max(...vals))} ${o.unit}`;
    };
    const o = (ev.options ?? []).slice(0, 4).map((x, i) => `${i + 1}) ×${x.factor} ${x.unit}${x.as_quantity ? ` as ${x.as_quantity.replaceAll('_', ' ')}` : ''}: ${reads(x)}`).join('; ');
    return `[Lab event] The run for ${ev.name} (${ev.control}) is analysed. Best IDs: ${ids}. Field: ${ev.field.can_id} bits ${fieldStr(ev.field)}, fits the movement with R²=${n(ev.field.r2)}. Scale options on screen: ${o}.${(ev.warnings ?? []).length ? ` Warnings: ${ev.warnings.join('; ')}.` : ''} In 3 or 4 sentences, tell the user what was found and how to choose: which extremes are realistic for this vehicle's ${ev.control}. The user decides.`;
  }
  if (ev.stage === 'done') {
    return `[Lab event] ${ev.name} is now in the profile: ${ev.can_id} bits ${fieldStr(ev.field)}, verification ${ev.verdict}${ev.reasons?.length ? ` (${ev.reasons.join('; ')})` : ''}, value now ${n(ev.current_value)} ${ev.unit}. In 2 sentences, say what this means and suggest a next step.`;
  }
  if (ev.stage === 'failed') return `[Lab event] The run for ${ev.name} failed: ${ev.error}. In 2 sentences, suggest what the user can check or try.`;
  return null;
}
