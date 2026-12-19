// Follow reference for the lab page (the real-car mode): the user centres the wheels (or releases
// the pedal) and clicks Ready; then a virtual steering wheel (or bar) moves through the script and
// the user follows it on the real control. Each position is held long enough for the user to catch
// up; only the settled part of every hold is used for the analysis (a landmark with its step
// event, plus an anchor for the centre/rest steps), the moves in between are gaps. Neither reaction
// time nor move speed matters; the live ranking gets the whole planned curve (lag search).
//
//   const f = new FollowReference(container, { steps, min, max, unit, visual, settle_s }, { onSample, onGap, onAnchor, onMark, onLive, onDone });
//   f.ready()        // the user is at the start position (Space / button)
//   f.tick(now)      // every ~50 ms

import { GuidedReference } from './guided-ref.js';
import { defaultSteps } from './steps-ref.js';

const START_HOLD_S = 2; // the start position, held after Ready (an anchor window)
// a bigger move (a fraction d of the range: lock to lock is 1) takes a person longer to make and to
// settle after; defaults per step: ramp 1.2 + 1.5 d, hold 4 + 3 d, left out of the hold 1.5 + 1.5 d
const HOLD_S = 4;
const HOLD_PER_RANGE_S = 3;
const RAMP_S = 1.2;
const RAMP_PER_RANGE_S = 1.5;
const SETTLE_S = 1.5;
const SETTLE_PER_RANGE_S = 1.5;

export class FollowReference {
  constructor(container, { steps, min = 0, max = 100, unit = '', visual = 'bar', settle_s } = {}, cbs = {}) {
    this.min = Number(min);
    this.max = Number(max);
    this.visual = visual ?? 'bar';
    const range = Math.abs(this.max - this.min) || 1;
    const src = steps?.length ? steps : defaultSteps(this.visual, this.min, this.max);
    this.settle = Math.max(0.3, Number(settle_s ?? SETTLE_S));
    const all = src.map((s, i) => {
      const d = i === 0 ? 0 : Math.min(1, Math.abs(Number(s.value) - Number(src[i - 1].value)) / range);
      return {
        say: s.say ?? `Go to ${s.value}`, value: Number(s.value), known: s.known === true,
        hold_s: Math.max(2, s.hold_s ?? HOLD_S + HOLD_PER_RANGE_S * d),
        ramp_s: Math.max(0.3, s.ramp_s ?? RAMP_S + RAMP_PER_RANGE_S * d),
        settle_s: this.settle + SETTLE_PER_RANGE_S * d,
      };
    });
    // the first step is the start position the user sets by themselves
    this.first = all[0];
    this.steps = all;
    this.cb = { onSample() {}, onGap() {}, onAnchor() {}, onMark() {}, onLive() {}, onDone() {}, ...cbs };
    // the guided wheel: start hold, then one ramp + hold per further step
    const pattern = [{ value: this.first.value, hold_s: START_HOLD_S, say: this.first.say },
      ...all.slice(1).map((s) => ({ value: s.value, ramp_s: s.ramp_s, hold_s: s.hold_s, say: s.say }))];
    container.replaceChildren();
    this.head = document.createElement('div');
    this.head.className = 'follow-head';
    this.head.innerHTML = `<div class="steps-say"></div><div class="steps-sub"></div>
      <div class="steps-row"><button class="steps-ok">✓ Ready <kbd>Space</kbd></button></div>`;
    const body = document.createElement('div');
    container.append(this.head, body);
    this.g = new GuidedReference(body, { min: this.min, max: this.max, unit, visual: this.visual, pattern, countdown_s: 0 });
    this.knots = this.g.knots;
    // the analysis windows: [from, to] in pattern seconds, step index; the first is the start hold
    this.windows = [{ from: 0.3, to: START_HOLD_S, i: 0 }];
    let t = START_HOLD_S;
    for (let k = 1; k < all.length; k++) {
      t += all[k].ramp_s;
      this.windows.push({ from: t + Math.min(all[k].settle_s, all[k].hold_s - 1), to: t + all[k].hold_s, i: k });
      t += all[k].hold_s;
    }
    this.endT = t;
    this.g.windows = this.windows;
    this.phase = 'ready'; // ready | run | done
    this.w = -1; // index of the window being sent
    this.el = { say: this.head.querySelector('.steps-say'), sub: this.head.querySelector('.steps-sub'), ok: this.head.querySelector('.steps-ok') };
    this.el.ok.onclick = () => this.ready();
    this.el.say.textContent = `${this.first.say}, then press Ready`;
    this.el.sub.textContent = 'Then follow the wheel below on the real control, and hold still while it holds (the green parts are what is measured).';
    this.g.render(performance.now(), { idle: true });
  }

  get value() {
    return this.phase === 'ready' ? this.first.value : this.g.value();
  }

  ready(now = performance.now()) {
    if (this.phase !== 'ready') return false;
    this.phase = 'run';
    this.g.start(now);
    this.el.ok.disabled = true;
    this.el.ok.textContent = 'Following…';
    this.el.say.textContent = 'Follow the wheel';
    this.el.sub.textContent = 'Move when it moves, hold while it holds.';
    return true;
  }

  tick(now = performance.now()) {
    if (this.phase === 'ready') return;
    const t = this.g.elapsed(now);
    const v = this.g.value(now);
    this.cb.onLive(now, v);
    const w = this.windows.findIndex((x) => t >= x.from && t < x.to);
    if (w !== this.w) {
      if (this.w >= 0) this.cb.onGap(now); // left a window: the user moves next
      this.w = w;
      if (w >= 0) {
        const s = this.steps[this.windows[w].i];
        this.cb.onMark(now, `step ${this.windows[w].i + 1}: ${s.say}${s.known ? ` = ${s.value}` : ` ~ ${s.value}`}`);
        if (s.known) this.cb.onAnchor(now, s.value, s.say);
      }
    }
    if (w >= 0) this.cb.onSample(now, this.steps[this.windows[w].i].value);
    if (this.phase === 'run' && t >= this.endT) {
      this.phase = 'done';
      this.el.say.textContent = 'Done: keep the control still';
      this.el.sub.textContent = 'The recording stops by itself in a moment.';
      this.cb.onDone();
    }
  }

  render(now) {
    if (this.phase !== 'ready') this.g.render(now);
  }
}
