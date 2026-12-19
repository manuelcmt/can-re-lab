// Guided reference for the lab page: the wizard animates a target (a steering wheel, a pedal or a
// bar) moving through a planned pattern, with the next move and a scrolling timeline, and the user
// follows it on the real control. The planned value is the reference; the analysis' lag search
// absorbs the reaction time (the bus trails the plan, lag < 0).
//
//   const g = new GuidedReference(container, { min, max, unit, visual, pattern });
//   g.start();               // 3 s countdown at the first target, then the pattern
//   g.value(now)             // target at performance.now() (ms), null before the start
//   g.done                   // true once the pattern ended (the last target is held)

const COUNTDOWN_S = 3;

/** Default pattern: a staircase over min..max that crosses the middle several times. */
export function defaultPattern(min, max) {
  const mid = (min + max) / 2;
  const half = (max - min) / 2;
  const centered = min < 0 && max > 0;
  const at = (f) => Math.round((centered ? f * Math.max(-min, max) : mid + f * half) * 10) / 10;
  const steps = [0, 0.65, -0.45, 0.9, -0.9, 0.25, -0.7, 0.5, 0];
  // a non-centred range (pedal 0..100) starts at rest = min
  const fs = centered ? steps : [-1, 0.2, -0.6, 0.9, -1, 0.5, -0.2, 1, -1];
  return fs.map((f, i) => ({ value: at(f), ramp_s: i % 3 === 2 ? 0.8 : 1.6, hold_s: 2 }));
}

/** Piecewise-linear plan: [{t (s from the pattern start), v}] knots, the countdown before t = 0. */
export function compile(pattern, countdown = COUNTDOWN_S) {
  const knots = [{ t: -Math.max(countdown, 0.001), v: pattern[0].value }, { t: 0, v: pattern[0].value }];
  let t = Math.max(0, pattern[0].hold_s ?? 0);
  if (t > 0) knots.push({ t, v: pattern[0].value, i: 0 });
  for (let i = 1; i < pattern.length; i++) {
    const p = pattern[i];
    t += Math.max(0.1, p.ramp_s ?? 1.5);
    knots.push({ t, v: p.value, i });
    t += Math.max(0, p.hold_s ?? 2);
    knots.push({ t, v: p.value, i });
  }
  return knots;
}

export function planAt(knots, t) {
  if (t <= knots[0].t) return knots[0].v;
  for (let i = 1; i < knots.length; i++) {
    const a = knots[i - 1];
    const b = knots[i];
    if (t <= b.t) return b.t === a.t ? b.v : a.v + ((b.v - a.v) * (t - a.t)) / (b.t - a.t);
  }
  return knots[knots.length - 1].v;
}

const SVG_NS = 'http://www.w3.org/2000/svg';
const el = (tag, attrs = {}, parent) => {
  const e = document.createElementNS(SVG_NS, tag);
  for (const [k, v] of Object.entries(attrs)) e.setAttribute(k, v);
  parent?.append(e);
  return e;
};

export class GuidedReference {
  constructor(container, { min = 0, max = 100, unit = '', visual = 'bar', pattern = null, countdown_s = COUNTDOWN_S } = {}) {
    this.min = Number(min);
    this.max = Number(max);
    this.unit = unit ?? '';
    this.visual = visual ?? 'bar';
    this.pattern = pattern?.length ? pattern : defaultPattern(this.min, this.max);
    this.countdown = countdown_s;
    this.knots = compile(this.pattern, countdown_s);
    this.endT = this.knots[this.knots.length - 1].t;
    this.windows = null; // optional [{from, to}] pattern seconds shaded on the timeline (measured holds)
    this.t0 = null;
    this.done = false;
    this.#build(container);
  }

  start(now = performance.now()) {
    this.t0 = now + this.countdown * 1000;
  }

  /** Seconds from the pattern start (negative during the countdown). */
  elapsed(now = performance.now()) {
    return this.t0 === null ? null : (now - this.t0) / 1000;
  }

  value(now = performance.now()) {
    const t = this.elapsed(now);
    if (t === null) return null;
    if (t >= this.endT) this.done = true;
    return planAt(this.knots, t);
  }

  get durationS() {
    return this.endT + this.countdown;
  }

  #build(container) {
    container.replaceChildren();
    const wrap = document.createElement('div');
    wrap.className = 'guided';
    const fig = document.createElement('div');
    fig.className = 'guided-fig';
    const svg = el('svg', { viewBox: '-110 -110 220 220', width: 200, height: 200, role: 'img' });
    if (this.visual === 'steering') {
      svg.setAttribute('aria-label', 'target steering wheel position');
      this.rot = el('g', {}, svg);
      el('circle', { r: 92, fill: 'none', stroke: 'currentColor', 'stroke-width': 14, opacity: 0.85 }, this.rot);
      el('circle', { r: 22, fill: 'currentColor', opacity: 0.85 }, this.rot);
      for (const a of [90, 210, 330]) {
        const r = (a * Math.PI) / 180;
        el('line', { x1: 0, y1: 0, x2: 85 * Math.cos(r), y2: 85 * Math.sin(r), stroke: 'currentColor', 'stroke-width': 12, opacity: 0.85 }, this.rot);
      }
      el('rect', { x: -6, y: -106, width: 12, height: 22, rx: 3, fill: '#f59e0b' }, this.rot); // top-dead-centre mark
    } else {
      svg.setAttribute('aria-label', `target ${this.visual} position`);
      svg.setAttribute('viewBox', '0 0 80 220');
      svg.setAttribute('width', 80);
      el('rect', { x: 20, y: 10, width: 40, height: 200, rx: 8, fill: 'currentColor', opacity: 0.12 }, svg);
      this.bar = el('rect', { x: 20, y: 210, width: 40, height: 0, rx: 8, fill: '#7c3aed' }, svg);
    }
    fig.append(svg);
    const txt = document.createElement('div');
    txt.className = 'guided-text';
    this.big = document.createElement('div');
    this.big.className = 'guided-value';
    this.next = document.createElement('div');
    this.next.className = 'guided-next';
    txt.append(this.big, this.next);
    fig.append(txt);
    this.canvas = document.createElement('canvas');
    this.canvas.className = 'guided-timeline';
    this.canvas.width = 900;
    this.canvas.height = 120;
    this.canvas.setAttribute('aria-hidden', 'true');
    wrap.append(fig, this.canvas);
    container.append(wrap);
  }

  /** Redraws the target and the timeline for `now`. */
  render(now = performance.now(), { idle = false } = {}) {
    const t = idle ? -0.001 : this.elapsed(now);
    const v = idle ? this.pattern[0].value : this.value(now);
    const fmt = (x) => `${x > 0 && this.min < 0 ? '+' : ''}${x.toFixed(Math.abs(this.max - this.min) >= 20 ? 0 : 1)}${this.unit ? ` ${this.unit}` : ''}`;
    if (v === null) return;
    if (this.rot) this.rot.setAttribute('transform', `rotate(${v})`); // + = clockwise (right)
    if (this.bar) {
      const f = Math.max(0, Math.min(1, (v - this.min) / (this.max - this.min || 1)));
      this.bar.setAttribute('y', 210 - 200 * f);
      this.bar.setAttribute('height', 200 * f);
    }
    if (t < 0 && this.pattern[0].say) {
      this.big.textContent = this.pattern[0].say;
      this.next.textContent = '';
    } else if (t < 0) {
      this.big.textContent = `Start at ${fmt(v)}`;
      this.next.textContent = `get ready… ${Math.ceil(-t)}`;
    } else if (this.done) {
      this.big.textContent = `Hold ${fmt(v)}`;
      this.next.textContent = 'Pattern done: tell the assistant (or press This one on the matching gauge).';
    } else if (this.pattern.some((p) => p.say)) {
      // a script with instructions (follow mode): words, not numbers (a real car has no readout)
      const k = this.knots.findIndex((x) => x.t > t);
      const ramping = k > 0 && this.knots[k].v !== this.knots[k - 1].v;
      const cur = this.pattern[this.knots[k]?.i ?? 0];
      const nextK = this.knots.slice(k + 1).find((x) => x.i !== this.knots[k].i);
      const nxt = nextK ? this.pattern[nextK.i] : null;
      this.big.textContent = ramping ? `→ ${cur.say}` : `Hold: ${cur.say}`;
      this.next.textContent = ramping ? 'follow the wheel now' : nxt ? `next: ${nxt.say} in ${Math.max(0, this.knots[k].t - t).toFixed(1)} s` : 'last one: hold';
    } else {
      this.big.textContent = fmt(v);
      const k = this.knots.findIndex((x) => x.t > t);
      // the next target: the end of the current ramp, or of the coming ramp during a hold
      const ramping = k > 0 && this.knots[k].v !== this.knots[k - 1].v;
      const tgt = ramping ? this.knots[k] : this.knots[k + 1] ?? this.knots[k];
      const when = ramping ? 0 : Math.max(0, this.knots[k].t - t);
      const dir = tgt.v > v ? (this.visual === 'steering' ? 'turn right to' : 'up to') : tgt.v < v ? (this.visual === 'steering' ? 'turn left to' : 'down to') : 'hold';
      this.next.textContent = ramping ? `${dir} ${fmt(tgt.v)} now` : `hold · next: ${dir} ${fmt(tgt.v)} in ${when.toFixed(1)} s`;
    }
    this.#timeline(t);
  }

  #timeline(t) {
    const c = this.canvas;
    const g = c.getContext('2d');
    const W = c.width;
    const H = c.height;
    const past = 4;
    const ahead = 8;
    const x = (s) => ((s - (t - past)) / (past + ahead)) * W;
    const y = (v) => H - 8 - ((v - this.min) / (this.max - this.min || 1)) * (H - 16);
    g.clearRect(0, 0, W, H);
    const fg = getComputedStyle(c).color;
    g.globalAlpha = 0.15;
    g.fillStyle = fg;
    if (this.min < 0 && this.max > 0) g.fillRect(0, y(0), W, 1);
    g.globalAlpha = 0.22;
    g.fillStyle = '#16a34a';
    for (const w of this.windows ?? []) g.fillRect(x(w.from), 0, x(w.to) - x(w.from), H);
    g.globalAlpha = 1;
    g.lineWidth = 3;
    g.strokeStyle = '#7c3aed';
    g.beginPath();
    for (let px = 0; px <= W; px += 3) {
      const s = t - past + (px / W) * (past + ahead);
      const py = y(planAt(this.knots, s));
      if (px === 0) g.moveTo(px, py);
      else g.lineTo(px, py);
    }
    g.stroke();
    g.fillStyle = '#f59e0b';
    g.fillRect(x(t) - 1, 0, 3, H);
    g.beginPath();
    g.arc(x(t), y(planAt(this.knots, t)), 7, 0, 2 * Math.PI);
    g.fill();
  }
}
