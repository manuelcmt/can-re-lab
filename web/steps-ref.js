// Landmark steps for the lab page: the wizard gives one instruction at a time ("turn right to the
// lock", "a quarter turn left: spokes vertical"), the user confirms when the control is there
// (Space or the ✓ button), holds it while a countdown runs, and the next step follows. No timing
// to keep up with, so no drifting reaction delay.
//
// The reference is built from the user's own timing: the confirmations pin the plan to real time
// and each hold is sent live. The move before a confirmation was not observed (a person waits,
// moves, then confirms), so for the analysis it is a gap (onGap); only the live ranking gets a
// back-filled ramp (onSample with backfill = true), good enough to rank. Steps with a value a person can actually read
// exactly (the rest states: wheel centred, pedal released; a readout on the bench) are `known` and
// also get an anchor tag; limits and visual landmarks ("lock", "about a quarter turn") are only
// approximate. Every step is also marked with an event ("step N: <instruction>[ = value]") so the
// server can read the field at each landmark and propose scale interpretations (propose_scales).
//
//   const s = new StepsReference(container, { steps, min, max, unit, visual }, { onSample, onGap, onAnchor, onDone });
//   onSample(tMs, value, backfill)   backfill: a guessed ramp, for the live ranking only
//   s.confirm()            // the user is at the current step's position
//   s.tick(now)            // every ~50 ms: live samples during holds, advances steps

const HOLD_S = 2;
const ANCHOR_DELAY_S = 0.3; // the anchor window starts a little after the confirmation

/** Default script for a control over min..max. Steering with a real-car range (>= 180) uses
 * landmarks a driver can see on the wheel; otherwise the limits and the centre/rest. */
export function defaultSteps(visual, min, max) {
  const lockR = { value: max, known: false };
  const lockL = { value: min, known: false };
  if (visual === 'steering') {
    const turns = max >= 180 && min <= -180;
    return [
      { say: 'Centre the wheel (straight ahead)', value: 0, known: true },
      { say: 'Turn RIGHT to the lock (until it stops)', ...lockR },
      { say: 'Back to the centre', value: 0, known: true },
      turns
        ? { say: 'About a quarter turn LEFT (spokes vertical)', value: -90, known: false }
        : { say: 'A little LEFT of centre', value: Math.round(min * 0.3), known: false },
      { say: 'Turn RIGHT to the lock', ...lockR },
      { say: 'Turn LEFT to the lock', ...lockL },
      turns
        ? { say: 'About a half turn RIGHT (logo upside down)', value: 180, known: false }
        : { say: 'A little RIGHT of centre', value: Math.round(max * 0.4), known: false },
      { say: 'Back to the centre', value: 0, known: true },
    ];
  }
  const rest = { value: min, known: true };
  return [
    { say: 'Release completely', ...rest },
    { say: 'Press all the way (floor it)', value: max, known: false },
    { say: 'Release completely', ...rest },
    { say: 'About half way', value: (min + max) / 2, known: false },
    { say: 'All the way', value: max, known: false },
    { say: 'Release completely', ...rest },
  ];
}

export class StepsReference {
  constructor(container, { steps, min = 0, max = 100, unit = '', visual = 'bar' } = {}, { onSample = () => {}, onGap = () => {}, onAnchor = () => {}, onMark = () => {}, onDone = () => {} } = {}) {
    this.min = Number(min);
    this.max = Number(max);
    this.unit = unit ?? '';
    this.visual = visual ?? 'bar';
    this.steps = (steps?.length ? steps : defaultSteps(this.visual, this.min, this.max)).map((s) => ({
      say: s.say ?? s.label ?? `Go to ${s.value}`,
      value: Number(s.value),
      known: s.known === true,
      hold_s: s.hold_s ?? HOLD_S,
    }));
    Object.assign(this, { onSample, onGap, onAnchor, onMark, onDone });
    this.i = 0; // current step
    this.phase = 'move'; // move | hold | done
    this.holdEnd = null; // ms
    this.lastHoldEnd = null; // ms: where the next back-filled ramp starts
    this.confirms = [];
    this.#build(container);
    this.#render();
  }

  get step() {
    return this.steps[this.i];
  }

  /** The user says the control is at the current step's position. */
  confirm(now = performance.now()) {
    if (this.phase !== 'move') return false;
    const s = this.step;
    const prev = this.i > 0 ? this.steps[this.i - 1] : null;
    // back-fill the move: from the end of the previous hold to now, previous value -> this value
    if (prev && this.lastHoldEnd !== null && now > this.lastHoldEnd) {
      const n = Math.max(1, Math.round((now - this.lastHoldEnd) / 50));
      for (let k = 1; k < n; k++) {
        const f = k / n;
        this.onSample(this.lastHoldEnd + f * (now - this.lastHoldEnd), prev.value + f * (s.value - prev.value), true);
      }
    }
    this.onSample(now, s.value);
    if (s.known) this.onAnchor(now + ANCHOR_DELAY_S * 1000, s.value, s.say);
    this.onMark(now, `step ${this.i + 1}: ${s.say}${s.known ? ` = ${s.value}` : Number.isFinite(s.value) ? ` ~ ${s.value}` : ''}`);
    this.confirms.push({ step: this.i, t: now });
    this.phase = 'hold';
    this.holdEnd = now + s.hold_s * 1000;
    this.#render(now);
    return true;
  }

  /** Call every ~50 ms: live samples while holding, then the next step. */
  tick(now = performance.now()) {
    if (this.phase === 'hold') {
      this.onSample(now, this.step.value);
      if (now >= this.holdEnd) {
        this.lastHoldEnd = now;
        this.onGap(now + 1); // the user may move from here: unknown until the next confirmation
        if (this.i + 1 < this.steps.length) {
          this.i++;
          this.phase = 'move';
        } else {
          this.phase = 'done';
          this.onDone();
        }
      }
    }
    this.#render(now);
  }

  #fmt(v) {
    return `${v > 0 && this.min < 0 ? '+' : ''}${Math.round(v * 10) / 10}${this.unit ? ` ${this.unit}` : ''}`;
  }

  #build(container) {
    container.replaceChildren();
    const wrap = document.createElement('div');
    wrap.className = 'steps';
    wrap.innerHTML = `<div class="steps-count"></div>
      <div class="steps-say"></div>
      <div class="steps-sub"></div>
      <div class="steps-row"><button class="steps-ok">✓ I'm there <kbd>Space</kbd></button><div class="steps-bar"><div></div></div></div>
      <ol class="steps-list"></ol>`;
    container.append(wrap);
    this.el = {
      count: wrap.querySelector('.steps-count'), say: wrap.querySelector('.steps-say'), sub: wrap.querySelector('.steps-sub'),
      ok: wrap.querySelector('.steps-ok'), bar: wrap.querySelector('.steps-bar > div'), list: wrap.querySelector('.steps-list'),
    };
    this.el.ok.onclick = () => this.confirm();
    this.el.list.replaceChildren(...this.steps.map((s) => {
      const li = document.createElement('li');
      li.textContent = s.say + (s.known ? ` (${this.#fmt(s.value)})` : '');
      return li;
    }));
  }

  #render(now = performance.now()) {
    const s = this.step;
    const e = this.el;
    [...e.list.children].forEach((li, k) => {
      li.className = k < this.i || this.phase === 'done' ? 'done' : k === this.i ? 'now' : '';
    });
    if (this.phase === 'done') {
      e.count.textContent = `All ${this.steps.length} steps done`;
      e.say.textContent = 'Done: keep the control still';
      e.sub.textContent = 'The recording stops by itself in a moment.';
      e.ok.disabled = true;
      e.bar.style.width = '100%';
      return;
    }
    e.count.textContent = `Step ${this.i + 1} of ${this.steps.length}`;
    e.say.textContent = s.say;
    if (this.phase === 'move') {
      e.sub.textContent = s.known ? `Target ${this.#fmt(s.value)}. Press ✓ (or Space) when you are there.` : 'Press ✓ (or Space) when you are there.';
      e.ok.disabled = false;
      e.bar.style.width = '0%';
    } else {
      const left = Math.max(0, (this.holdEnd - now) / 1000);
      e.sub.textContent = `Hold it still… ${left.toFixed(1)} s`;
      e.ok.disabled = true;
      e.bar.style.width = `${(1 - left / s.hold_s) * 100}%`;
    }
  }
}
