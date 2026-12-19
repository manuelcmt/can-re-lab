// End-to-end check of the live sweep ranking in a real Chromium browser (headless, DevTools protocol):
// lab page + driver simulator, a sweep started over MCP, the slider driven like a user (it also
// drives the simulated throttle), the live ranking + gauges, "This one", get_user_picks, then the
// assistant's confirmation chain (stop_recording -> bitsearch_signal -> fit_signal -> verify_signal).
//
//   cargo run --release -p can_mcp_server -- --listen 127.0.0.1:8766 &   # a server of its own, no --simulate
//   python3 -m http.server 8000 --bind 127.0.0.1 -d web &
//   node scripts/live_rank_e2e.mjs --server http://127.0.0.1:8766 [--page http://127.0.0.1:8000/lab.html]
//        [--browser microsoft-edge] [--scorer auto|cpu] [--mode sweep|guided|steps|follow]
//
// It refuses to run against a server that already has a bridge client or frames (e.g. the bench
// server with a real adapter): it starts recordings and injects simulator traffic.
//
// Needs Node 22+ (global WebSocket) and a Chromium-based browser (WebGPU is used when the headless
// browser offers it, SwiftShader counts; otherwise the JS scorer runs).
import { spawn } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';

const arg = (k, d) => { const i = process.argv.indexOf(k); return i > 0 ? process.argv[i + 1] : d; };
const pageUrl = arg('--page', 'http://127.0.0.1:8000/lab.html');
const browser = arg('--browser', process.env.BROWSER ?? 'microsoft-edge');
const server = arg('--server', 'http://127.0.0.1:8765');
const scorer = arg('--scorer', 'auto');
const mode = arg('--mode', 'sweep'); // sweep: the script moves the slider (throttle); guided: the page animates a steering pattern and the simulated car follows 0.6 s late; steps: landmark steps, a simulated driver confirms each one; follow: real-car script without readouts, the virtual wheel moves and the simulated car follows 0.9 s late
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let cleanup = () => {};
const fail = (msg) => { console.error(`FAIL: ${msg}`); cleanup(); process.exit(1); };

let rpcId = 0;
async function tool(name, args = {}) {
  const res = await fetch(`${server}/mcp`, {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ jsonrpc: '2.0', id: ++rpcId, method: 'tools/call', params: { name, arguments: args } }),
  });
  const body = await res.json();
  const r = body.result;
  if (!r) fail(`${name}: ${JSON.stringify(body.error ?? body)}`);
  if (r.isError) fail(`${name}: ${r.content[0].text}`);
  return r.structuredContent ?? JSON.parse(r.content[0].text);
}

const status = await (await fetch(`${server}/api/status`).catch(() => fail(`no server at ${server}`))).json();
if (status.source?.bridge_clients > 0 || status.total_frames > 0) {
  fail(`${server} is in use (${status.source?.bridge_clients} bridge clients, ${status.total_frames} frames): start a fresh server on another port for this test`);
}
const wsUrl = server.replace(/^http/, 'ws') + '/ws';

const prof = mkdtempSync(path.join(tmpdir(), 'canlab-e2e-'));
const port = 9400 + Math.floor(Math.random() * 400);
const proc = spawn(browser, ['--headless=new', `--user-data-dir=${prof}`, `--remote-debugging-port=${port}`,
  '--enable-unsafe-webgpu', '--no-first-run', 'about:blank'], { stdio: 'ignore' });
cleanup = () => { proc.kill(); try { rmSync(prof, { recursive: true, force: true }); } catch { /* */ } };
process.on('uncaughtException', (e) => fail(e?.stack ?? e));
process.on('unhandledRejection', (e) => fail(e?.stack ?? e));

let targets;
for (let i = 0; i < 60 && !targets; i++) {
  try { targets = await (await fetch(`http://127.0.0.1:${port}/json`)).json(); } catch { await sleep(500); }
}
if (!targets) fail(`could not start ${browser}`);
const ws = new WebSocket(targets.find((t) => t.type === 'page').webSocketDebuggerUrl);
await new Promise((r) => { ws.onopen = r; });
let id = 0;
const pending = new Map();
const consoleErrors = [];
ws.onmessage = (m) => {
  const d = JSON.parse(m.data);
  if (d.id && pending.has(d.id)) { pending.get(d.id)(d); pending.delete(d.id); }
  else if (d.method === 'Runtime.exceptionThrown') consoleErrors.push(d.params.exceptionDetails.exception?.description ?? d.params.exceptionDetails.text);
};
const cdp = (method, params = {}) => new Promise((r) => { const i = ++id; pending.set(i, r); ws.send(JSON.stringify({ id: i, method, params })); });
async function js(expr) {
  const r = await cdp('Runtime.evaluate', { expression: expr, awaitPromise: true, returnByValue: true });
  if (r.result?.exceptionDetails) fail(`page: ${r.result.exceptionDetails.exception?.description ?? r.result.exceptionDetails.text}`);
  return r.result?.result?.value;
}
async function until(expr, ms, what) {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    const v = await js(expr);
    if (v) return v;
    await sleep(250);
  }
  fail(`timed out waiting for ${what}`);
}

await cdp('Runtime.enable');
await cdp('Page.navigate', { url: pageUrl });
await until(`document.readyState === 'complete' && !!document.getElementById('simulate')`, 15000, 'the lab page');
await js(`document.getElementById('wsUrl').value = ${JSON.stringify(wsUrl)}`);
await js(`document.getElementById('liveUse').value = ${JSON.stringify(scorer)}; document.getElementById('liveUse').dispatchEvent(new Event('change')); document.getElementById('simulate').click()`);
await until(`document.getElementById('bridgeStatus').textContent === 'connected'`, 15000, 'the bridge');
await js(`document.getElementById('simFollow').checked = true`);
const backend = await until(`(t => t && t !== '…' && t)(document.getElementById('liveBackend').textContent)`, 15000, 'the scorer');
console.log(`scorer: ${backend}`);

const rec = `live-${mode}-${Date.now()}`;
const expect = mode !== 'sweep'
  ? { id: '0x2E4', start_bit: 0, length: 16, signed: true, factor: 0.1, name: 'SteeringAngle' }
  : { id: '0x204', start_bit: 8, length: 8, signed: false, factor: 0.4, name: 'ThrottlePosition' };
const STEPS = [
  { say: 'Centre the wheel', value: 0, known: true },
  { say: 'Turn RIGHT to the lock', value: 45, known: false },
  { say: 'Back to the centre', value: 0, known: true },
  { say: 'Left to -20 on the readout', value: -20, known: true },
  { say: 'Turn RIGHT to the lock', value: 45, known: false },
  { say: 'Turn LEFT to the lock', value: -45, known: false },
  { say: 'Right to +30 on the readout', value: 30, known: true },
  { say: 'Back to the centre', value: 0, known: true },
];
const FOLLOW = [
  { say: 'Centre the wheels (straight ahead)', value: 0, known: true },
  { say: 'Turn RIGHT to the lock', value: 45, known: false },
  { say: 'Back to the centre', value: 0, known: true },
  { say: 'A little LEFT of centre', value: -12, known: false },
  { say: 'Turn RIGHT to the lock', value: 45, known: false },
  { say: 'Turn LEFT to the lock', value: -45, known: false },
  { say: 'A little RIGHT of centre', value: 15, known: false },
  { say: 'Back to the centre', value: 0, known: true },
];
if (mode === 'follow') {
  await tool('start_recording', { name: rec, reference: 'follow', visual: 'steering', unit: 'deg', min: -45, max: 45, steps: FOLLOW });
  await until(`!document.getElementById('refGuided').hidden && !!document.querySelector('#refGuided .follow-head') && !!document.querySelector('#refGuided svg')`, 5000, 'the follow wheel');
} else if (mode === 'steps') {
  await tool('start_recording', { name: rec, reference: 'steps', visual: 'steering', unit: 'deg', min: -45, max: 45, steps: STEPS });
  await until(`!document.getElementById('refSteps').hidden && !!document.querySelector('#refSteps .steps-say')`, 5000, 'the steps panel');
} else if (mode === 'guided') {
  await tool('start_recording', { name: rec, reference: 'guided', visual: 'steering', prompt: 'Follow the wheel', unit: 'deg', min: -45, max: 45 });
  await until(`!document.getElementById('refGuided').hidden && !!document.querySelector('#refGuided svg')`, 5000, 'the guided wheel');
} else {
  await tool('start_recording', { name: rec, reference: 'sweep', prompt: 'Press the throttle and track it with the slider', unit: '%', min: 0, max: 100 });
}
await until(`!document.getElementById('livePanel').hidden`, 5000, 'the live panel');

// sweep: a user sweeping the pedal: slow and fast moves, a hold, a little tracking noise
if (mode === 'sweep') await js(`(async () => {
  const s = document.getElementById('refSlider');
  const t0 = performance.now();
  let seed = 3;
  const rnd = () => { seed = (seed * 1103515245 + 12345) & 0x7fffffff; return seed / 0x7fffffff; };
  window.__sweepStop = false;
  (function step() {
    if (window.__sweepStop) return;
    const t = (performance.now() - t0) / 1000;
    const v = 50 + 40 * Math.sin(t * 0.7) + 8 * Math.sin(t * 2.3) + (rnd() - 0.5) * 3;
    s.value = String(Math.max(0, Math.min(100, v)));
    s.dispatchEvent(new Event('input'));
    setTimeout(step, 40);
  })();
})()`);

const lead = await until(`(() => {
  const g = document.querySelector('#gauges .gauge.lead .tag');
  const rows = document.querySelectorAll('#liveTable tbody tr').length;
  return g && rows ? { tag: g.textContent, sub: document.querySelector('#gauges .gauge.lead .sub').textContent, status: document.getElementById('liveStatus').textContent } : null;
})()`, 45000, 'a live ranking');
console.log(`lead gauge: ${lead.tag} | ${lead.sub}`);
console.log(`status: ${lead.status}`);
await sleep(mode !== 'sweep' ? 12000 : 6000); // let the window fill a little more
const top = await js(`[...document.querySelectorAll('#liveTable tbody tr')].slice(0, 4).map((r) => [...r.cells].map((c) => c.textContent).join(' '))`);
console.log('top rows:\n  ' + top.join('\n  '));
const leadNow = await js(`document.querySelector('#gauges .gauge.lead .tag').textContent`);
if (mode !== 'sweep' ? !leadNow.startsWith('0x2E4 ') : !/^0x(204|0C9|1F5) /.test(leadNow)) fail(`the lead gauge is ${leadNow}`);
const gaugeVal = await js(`document.querySelector('#gauges .gauge.lead .err').textContent`);
console.log(`lead gauge vs slider: ${gaugeVal}`);

// the user presses "This one" on the throttle gauge (or the lead one)
await js(`document.getElementById('liveName').value = ${JSON.stringify(expect.name)}`);
const pickedTag = await js(`(() => {
  const cards = [...document.querySelectorAll('#gauges .gauge')];
  const card = cards.find((c) => c.querySelector('.tag').textContent.startsWith(${JSON.stringify(expect.id + ' ')})) ?? cards[0];
  card.querySelector('button').click();
  return card.querySelector('.tag').textContent;
})()`);
console.log(`picked: ${pickedTag}`);
const picks = await (async () => {
  for (let i = 0; i < 20; i++) {
    const r = await tool('get_user_picks');
    if (r.picks.length) return r;
    await sleep(250);
  }
  return fail('the pick did not reach the server');
})();
// pressing again must not send the same field again
await js(`(async () => { for (let i = 0; i < 4; i++) { const b = [...document.querySelectorAll('#gauges .gauge button')].find((x) => x.textContent !== 'This one') ?? document.querySelector('#gauges .gauge button'); b?.click(); await new Promise((r) => setTimeout(r, 300)); } })()`);
await sleep(1500);
const again = await tool('get_user_picks');
console.log(`picks after pressing again: ${again.picks.length} (${again.picks.map((x) => `${x.can_id}:${x.start_bit}|${x.length}`).join(', ')})`);
const p = picks.picks[0];
console.log(`get_user_picks: ${p.can_id} ${p.start_bit}|${p.length} ${p.byte_order} lag ${p.lag_s} factor ${p.factor?.toFixed(4)} r2 ${p.r2?.toFixed(4)} (recording running: ${p.recording_running})`);
await js(`window.__sweepStop = true`);
const g = await js(`(document.querySelector('#refGuided .guided-next') ?? document.querySelector('#refSteps .steps-count'))?.textContent ?? ''`);
if (g) console.log(`guided panel: ${g}`);

// the assistant's confirmation chain, exactly as get_user_picks proposes it
if (mode !== 'sweep') {
  // the page stops a guided / steps recording by itself 3 s after the pattern ends
  const t0 = Date.now();
  for (;;) {
    const l = await tool('list_recordings');
    if (!l.active.some((a) => a.name === rec)) break;
    if (Date.now() - t0 > 60000) fail('the guided recording did not stop by itself');
    await sleep(500);
  }
  console.log(`guided recording stopped by itself after the pattern (${((Date.now() - t0) / 1000).toFixed(1)} s after the pick)`);
}
let winner = null;
for (const step of p.confirm_chain) {
  if (step.tool === 'stop_recording' && mode !== 'sweep') continue;
  if (step.tool === 'fit_signal' && mode === 'steps') step.arguments.ref_window_s = 1.5; // calibrate on the known steps
  const a = { ...step.arguments };
  if (step.tool === 'fit_signal' && winner) Object.assign(a, { start_bit: winner.start_bit, length: winner.length, byte_order: winner.byte_order, is_signed: winner.is_signed });
  const r = await tool(step.tool, a);
  if (step.tool === 'bitsearch_signal') {
    winner = r.winner;
    console.log(`bitsearch_signal: ${winner ? `${winner.start_bit}|${winner.length} ${winner.byte_order} r2 ${winner.r2}` : 'no winner'} ${r.decision ?? ''}`);
  } else if (step.tool === 'fit_signal') {
    console.log(`fit_signal: factor ${r.scale} offset ${r.offset} r2 ${r.r2} registered ${!!r.registered}`);
    if (Math.abs(Math.abs(r.scale) - expect.factor) > expect.factor * 0.02) {
      fail(`fit factor ${r.scale}, expected ${expect.factor}: ${JSON.stringify({ fitted_scale: r.fitted_scale, fitted_offset: r.fitted_offset, bias_pct: r.bias_pct, raw_range: r.raw_range, reference_range: r.reference_range, samples: r.samples, notes: r.notes, lag_s: a.lag_s })}`);
    }
  } else if (step.tool === 'verify_signal') {
    console.log(`verify_signal: ${r.verdict ?? r.status ?? JSON.stringify(r).slice(0, 200)}`);
    if (!/PASS/.test(JSON.stringify(r.verdict ?? r.status ?? r))) fail('verify_signal did not pass');
  } else {
    console.log(`${step.tool}: ok`);
  }
}
if (p.can_id === expect.id && winner && !(winner.start_bit === expect.start_bit && winner.length === expect.length && winner.is_signed === expect.signed)) {
  fail(`bitsearch winner ${winner.start_bit}|${winner.length} signed=${winner.is_signed}, expected ${expect.start_bit}|${expect.length} signed=${expect.signed}`);
}
if (consoleErrors.length) fail(`page errors: ${consoleErrors.join(' | ')}`);
if (mode === 'steps' || mode === 'follow') {
  const lm = await tool('propose_scales', { recording: rec, can_id: '0x2E4', start_bit: 0, length: 16, is_signed: true, quantity: 'steering_angle' });
  console.log(`steering_angle readings: ${lm.options.map((o) => `x${o.factor} ${o.as_quantity ?? ''}`).join(', ')}; warnings ${lm.warnings.length}`);
  console.log(`landmarks: ${lm.landmarks.map((l) => `${l.label.replace(/^step /, '#')}=${l.raw}`).join(' | ')}`);
  if (!lm.options.some((o) => o.factor === 1 && o.as_quantity === 'steering_wheel_angle')) fail('x1 as a steering-wheel angle should be offered');
  if (lm.landmarks.length !== STEPS.length) fail(`${lm.landmarks.length} landmarks, expected ${STEPS.length}`);
  // scale interpretations: as a road-wheel angle the bench reads 0.1 deg/bit; the user picks it in the page
  const ps = await tool('propose_scales', { recording: rec, can_id: '0x2E4', start_bit: 0, length: 16, is_signed: true, quantity: 'road_wheel_angle', name: expect.name, show: true });
  console.log(`propose_scales: ${ps.options.map((o) => `x${o.factor}${o.offset ? `${o.offset > 0 ? '+' : ''}${o.offset}` : ''} (${o.score})`).join(', ')}; landmarks ${ps.landmarks.length}`);
  if (ps.options[0].factor !== 0.1) fail('0.1 deg/bit should lead as a road-wheel angle');
  const lockR = ps.options[0].readings.find(([l]) => /RIGHT to the lock/.test(l));
  if (!lockR || Math.abs(lockR[1] - 45) > 1) fail(`right lock reads ${lockR?.[1]}`);
  await until(`document.querySelectorAll('#scaleCards .scale-card').length > 0`, 5000, 'the scale cards');
  await js(`[...document.querySelectorAll('#scaleCards .scale-card')].find((c) => c.querySelector('.head').textContent.startsWith('×0.1 '))?.querySelector('button').click()`);
  let choice;
  for (let i = 0; i < 20 && !choice; i++) {
    choice = (await tool('get_user_picks')).picks.find((x) => x.kind === 'scale');
    if (!choice) await sleep(250);
  }
  if (!choice) fail('the scale choice did not reach the server');
  console.log(`scale choice: ${choice.can_id} x${choice.factor} offset ${choice.offset} ${choice.unit} -> ${choice.confirm_chain[0].tool}`);
  await tool(choice.confirm_chain[0].tool, choice.confirm_chain[0].arguments);
  const v = await tool('verify_signal', { recording: rec, signal: expect.name, ref_window_s: mode === 'follow' ? 1.0 : 1.5 });
  console.log(`verify_signal on the known steps (anchors): ${v.verdict} ${(v.anchors ?? []).map((a) => `${a.value}->${a.decoded}`).join(' ')}`);
  if (v.verdict !== 'PASS') fail('anchor verification failed');
  const lv = await tool('verify_signal', { recording: rec, signal: expect.name, landmarks: true });
  console.log(`verify_signal landmarks: ${lv.verdict} ${lv.checks.map((c) => `${c.check}:${c.ok ? 'ok' : 'FAIL'}`).join(' ')}`);
  if (lv.verdict !== 'PASS') fail(`landmark verification: ${lv.reasons.join('; ')}`);
}
console.log('PASS');
cleanup();
process.exit(0);
