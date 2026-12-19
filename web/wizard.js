// "Find a signal": extends the active vehicle profile, entirely in the browser. The page records
// while the user follows a virtual wheel / pedal (or tracks anything else with a slider); then the
// engine finds the carrier ID (correlate), the exact field (bitsearch, low bits judged on the bus)
// and the scale interpretations (propose_scales). The user picks the reading that makes sense; it
// is registered in the profile, verified (landmarks for follow runs) and its provenance noted.
// Stages, to listeners: recording -> analysing -> choose -> done | failed | cancelled.

export const STEERING_STEPS = [
  { say: 'Centre the wheels (straight ahead)', value: 0, known: true },
  { say: 'Turn RIGHT to the lock', value: 100, known: false },
  { say: 'Back to the centre', value: 0, known: true },
  { say: 'A little LEFT of centre', value: -30, known: false },
  { say: 'Turn RIGHT to the lock', value: 100, known: false },
  { say: 'Turn LEFT to the lock', value: -100, known: false },
  { say: 'A little RIGHT of centre', value: 35, known: false },
  { say: 'Back to the centre', value: 0, known: true },
];
export const PEDAL_STEPS = [
  { say: 'Foot off the pedal (released)', value: 0, known: true },
  { say: 'Press all the way down', value: 100, known: false },
  { say: 'Release completely', value: 0, known: true },
  { say: 'About half way', value: 50, known: false },
  { say: 'All the way down', value: 100, known: false },
  { say: 'A little (just touching)', value: 20, known: false },
  { say: 'Release completely', value: 0, known: true },
];

const IDENT = /^[A-Za-z_][A-Za-z0-9_]*$/;

export class Wizard {
  /** ui: { startReference(ev, onFinished), showScales(ev, onChoose), stopReference() } */
  constructor({ engine, profiles, recordings, ui }) {
    Object.assign(this, { engine, profiles, recordings, ui });
    this.run = null;
    this.listeners = new Set();
  }

  on(fn) { this.listeners.add(fn); }
  #emit(stage, info = {}) {
    const ev = { stage, ...info, recording: this.run?.recording, name: this.run?.name, control: this.run?.control };
    if (this.run) this.run.stage = stage;
    for (const fn of this.listeners) fn(ev);
  }

  get busy() { return Boolean(this.run && !['done', 'failed', 'cancelled'].includes(this.run.stage)); }

  /** {control: steering|accelerator|brake|other, name, can_id?, unit?, min?, max?} */
  async start(o) {
    if (!this.profiles.active) throw new Error('create or choose a vehicle profile first: the signal goes into it');
    if (this.busy) throw new Error('a run is in progress: cancel it first');
    const name = (o.name ?? '').trim();
    if (!IDENT.test(name)) throw new Error(`'${name}' is not a valid signal name (letters, digits, _; e.g. SteeringAngle)`);
    const control = o.control ?? 'other';
    const recording = `find-${name.toLowerCase()}-${new Date().toISOString().slice(0, 19).replace(/[-:T]/g, '')}`;
    let ev;
    if (control === 'steering') {
      ev = { mode: 'follow', visual: 'steering', min: -100, max: 100, unit: '', steps: STEERING_STEPS, quantity: 'steering_angle', sigUnit: 'deg' };
    } else if (control === 'accelerator' || control === 'brake') {
      ev = { mode: 'follow', visual: 'pedal', min: 0, max: 100, unit: '%', steps: PEDAL_STEPS, quantity: 'pedal_percent', sigUnit: '%' };
    } else {
      ev = { mode: 'sweep', min: Number(o.min ?? 0), max: Number(o.max ?? 100), unit: o.unit ?? '', quantity: 'other', sigUnit: o.unit ?? '',
        prompt: `Move the control and track it with the slider, across its whole range: ${name}` };
    }
    await this.engine.call('start_recording', { name: recording });
    this.run = { recording, name, control, can_id: o.can_id || null, quantity: ev.quantity, unit: ev.sigUnit, reference: ev.mode, field: null, stage: 'recording' };
    this.#emit('recording', { reference: ev.mode });
    this.ui.startReference({ ...ev, recording, origin: 'local', state: 'started' }, () => this.#finished(recording));
  }

  async cancel() {
    const r = this.run;
    if (!r || !this.busy) return;
    this.ui.stopReference?.();
    await this.engine.call('stop_recording', { name: r.recording }).catch(() => {});
    this.#emit('cancelled');
    this.run = null;
  }

  async #finished(recording) {
    const r = this.run;
    if (!r || r.recording !== recording || r.stage !== 'recording') return;
    try {
      const info = await this.engine.call('stop_recording', { name: recording });
      await this.recordings.save(recording, { profile: this.profiles.active?.id, purpose: `find ${r.name} (${r.control})` });
      if (!info.frames) throw new Error('no frames were recorded: is the adapter connected?');
      await this.#analyse(r);
    } catch (e) {
      this.#emit('failed', { error: e.message });
    }
  }

  async #analyse(r) {
    this.#emit('analysing', { step: 'which ID follows the control' });
    const c = await this.engine.call('correlate', { recording: r.recording, limit: 5, max_lag_s: 3 });
    const ranked = c.ranked ?? [];
    if (!ranked.length) throw new Error('no ID follows the control: did the control move while recording?');
    const canId = (r.can_id && ranked.some((x) => x.id === r.can_id)) ? r.can_id : ranked[0].id;
    const candidates = ranked.slice(0, 5).map((x) => ({ id: x.id, r2: x.r2, spearman: x.spearman, lag_s: x.lag_s }));
    this.#emit('analysing', { step: `the exact field in ${canId}`, candidates });
    const b = await this.engine.call('bitsearch', { recording: r.recording, can_id: canId });
    const w = b.winner;
    if (!w) throw new Error(`no field in ${canId} follows the control well enough`);
    r.field = { can_id: canId, start_bit: w.start_bit, length: w.length, byte_order: w.byte_order, is_signed: w.is_signed, r2: w.r2 };
    this.#emit('analysing', { step: 'scale interpretations', field: r.field, candidates, decision: b.decision });
    const p = await this.engine.call('propose_scales', { recording: r.recording, ...r.field, quantity: r.quantity, unit: r.unit });
    r.proposal = p;
    this.ui.showScales({ recording: r.recording, can_id: canId, field: p.field, name: r.name, quantity: p.quantity, options: p.options, landmarks: p.landmarks,
      warnings: p.warnings, ...r.field }, (option) => this.choose(option));
    this.#emit('choose', { field: r.field, candidates, warnings: p.warnings, options: p.options });
  }

  /** The user's reading (a scale option {factor, offset, unit}): register, verify, note. */
  async choose(option) {
    const r = this.run;
    if (!r?.field || r.stage !== 'choose') return;
    r.stage = 'registering';
    try {
      const { can_id, start_bit, length, byte_order, is_signed } = r.field;
      const n = 2 ** length;
      const [rmin, rmax] = is_signed ? [-n / 2, n / 2 - 1] : [0, n - 1];
      const a = option.factor * rmin + (option.offset ?? 0);
      const b = option.factor * rmax + (option.offset ?? 0);
      const unit = option.unit ?? r.unit;
      const reg = await this.engine.call('register_signal', { can_id, name: r.name, start_bit, length, byte_order, is_signed, factor: option.factor,
        offset: option.offset ?? 0, unit, min: Math.min(a, b), max: Math.max(a, b), replace: true,
        comment: `CAN Lab wizard (${r.reference} run '${r.recording}'), scale x${option.factor} chosen by the user` });
      const v = await this.engine.call('verify', { recording: r.recording, signal: r.name, can_id, landmarks: r.reference === 'follow' });
      const verified = v.verdict === 'PASS' ? `PASS (${v.mode ?? ''})` : `UNCONFIRMED: ${(v.reasons ?? []).join('; ')}`;
      await this.profiles.noteSignal(`${can_id}/${r.name}`, { method: `wizard: ${r.reference} (${r.control})`, recording: r.recording, verified,
        field: `${start_bit}|${length} ${byte_order} ${is_signed ? 'signed' : 'unsigned'}`, factor: option.factor, offset: option.offset ?? 0, unit,
        as: option.as_quantity ?? null, range: option.seen ?? null });
      this.#emit('done', { can_id, verdict: v.verdict, reasons: v.reasons ?? [], checks: v.checks ?? [], current_value: reg.current_value, unit, field: r.field });
    } catch (e) {
      this.#emit('failed', { error: e.message });
    }
  }
}

/** Recordings persisted in the browser (CANREC1 bytes) and reloaded into the engine at start. */
export class Recordings {
  constructor(store, engine) { Object.assign(this, { store, engine }); }

  async save(name, meta = {}) {
    const bytes = await this.engine.recordingBytes(name);
    const info = (await this.engine.call('list_recordings')).recordings.find((r) => r.name === name);
    await this.store.put('recordings', { name, bytes, info, at: Date.now(), ...meta });
  }

  async loadAll() {
    let n = 0;
    for (const r of await this.store.all('recordings')) {
      try { await this.engine.loadRecording(r.bytes); n++; } catch { /* a recording from an older format */ }
    }
    return n;
  }

  async list() { return (await this.store.all('recordings')).map(({ bytes, ...r }) => ({ ...r, size: bytes?.byteLength ?? 0 })); }

  async remove(name) {
    await this.engine.call('delete_recording', { name }).catch(() => {});
    await this.store.delete('recordings', name);
  }

  async bytes(name) { return (await this.store.get('recordings', name))?.bytes; }
}
