// Live sweep ranking, engine side (no DOM, no WebGPU): a rolling frame buffer, the per-tick
// snapshot (time grid, sample-and-held payload words, lagged reference), field enumeration, the
// CPU scorer (the fallback where WebGPU is missing, and the reference for the shader), and the
// exact float64 re-check of the top candidates (lag, Pearson R², Spearman, scale/offset fit).
//
// Conventions match can_captur_core::re: DBC Intel bit numbering (bit k = byte k/8, bit k%8),
// little-endian start_bit = LSB, big-endian start_bit = MSB in sawtooth numbering, lag > 0 means
// the reference was recorded later than the bus (human reaction): ref(t + lag) pairs with bus(t).

export const DEFAULTS = Object.freeze({
  windowS: 30, // rolling window kept and analysed
  gridHz: 20, // like re::correlate::GRID_HZ
  maxLagS: 3, // a person tracking by hand (or across two tabs) can trail by 2-3 s
  minGrid: 60, // 3 s of slider/bus overlap before the first ranking (early fits are noise)
  lagSteps: 31, // 0.2 s steps, like CorrelateOptions::default() over +/-2 s
  minLen: 4, // like BitsearchOptions::default()
  maxLen: 24,
  maxFields: 20000, // CPU fallback budget (~0.3 s a pass); the GPU path uses maxFieldsGpu
  maxFieldsGpu: 400000,
  recheck: 50,
  minR2: 0.05, // below this a field does not follow the slider at all: not reported // exact float64 re-check of this many GPU/CPU-ranked fields
  top: 8,
  // behaviour matching: besides the values, the moves (d/dt) and their starts and stops (d2/dt2) of
  // every field are correlated with the reference's, over derivK grid steps (0.25 s at 20 Hz);
  // the score is sign(r) * sqrt(w0 r0^2 + w1 r1^2 + w2 r2^2) / sqrt(sum w), a derivative term counting
  // only when it agrees in sign with the values. An approximate reference (a person's estimate,
  // a follow pattern) is off in value but right in when and which way it moves.
  derivK: 5,
  featWeights: [0.5, 0.35, 0.15],
});

/** Combined score of the value, d/dt and d2/dt2 correlations at one lag (see DEFAULTS). */
export function combineScore(r0, r1, r2, w = DEFAULTS.featWeights) {
  const sg = r0 !== 0 ? Math.sign(r0) : Math.sign(r1);
  let s = w[0] * r0 * r0;
  if (r1 * sg > 0) s += w[1] * r1 * r1;
  if (r2 * sg > 0) s += w[2] * r2 * r2;
  return sg * Math.sqrt(s / (w[0] + w[1] + w[2]));
}

/**
 * The derivative features as effective references: the k-step first difference D1 x_i =
 * x[i+k] - x[i-k] and second difference D2 x_i = x[i+k] - 2x[i] + x[i-k] are linear in x, so
 * sum_i (D x)_i * dyc_i = sum_j x_j * (D^T dyc)_j: correlating every field with every lagged
 * derivative is one more matrix product with z = D^T dyc (fields x (3 features * lags)).
 * Returns { z (2*L*N), varz (2*L) }: z rows for d1 then d2, varz = sum dyc^2 over the valid range.
 */
export function derivRefs(yc64, L, N, k) {
  const z = new Float64Array(2 * L * N);
  const varz = new Float64Array(2 * L);
  if (N <= 2 * k + 2) return { z, varz };
  const dy = new Float64Array(N);
  for (let ord = 0; ord < 2; ord++) {
    for (let l = 0; l < L; l++) {
      const y = yc64.subarray(l * N, (l + 1) * N);
      dy.fill(0);
      let m = 0;
      for (let i = k; i < N - k; i++) {
        dy[i] = ord === 0 ? y[i + k] - y[i - k] : y[i + k] - 2 * y[i] + y[i - k];
        m += dy[i];
      }
      m /= N - 2 * k;
      let v = 0;
      for (let i = k; i < N - k; i++) {
        dy[i] -= m;
        v += dy[i] * dy[i];
      }
      varz[ord * L + l] = v;
      const row = z.subarray((ord * L + l) * N, (ord * L + l + 1) * N);
      for (let j = 0; j < N; j++) {
        const a = j - k >= k && j - k < N - k ? dy[j - k] : 0;
        const b = j + k >= k && j + k < N - k ? dy[j + k] : 0;
        row[j] = ord === 0 ? a - b : a - 2 * dy[j] + b;
      }
    }
  }
  return { z, varz };
}

/** Variances (sum of squares around the mean) of a series' k-step first and second differences. */
export function derivVariances(x, k) {
  const N = x.length;
  const M = N - 2 * k;
  if (M < 2) return [0, 0];
  let s1 = 0, q1 = 0, s2 = 0, q2 = 0;
  for (let i = k; i < N - k; i++) {
    const d1 = x[i + k] - x[i - k];
    const d2 = x[i + k] - 2 * x[i] + x[i - k];
    s1 += d1; q1 += d1 * d1; s2 += d2; q2 += d2 * d2;
  }
  return [Math.max(0, q1 - (s1 * s1) / M), Math.max(0, q2 - (s2 * s2) / M)];
}

const EFF_FLAG = 0x80000000;

export function idLabel(canId, channel = 0) {
  const ext = (canId & EFF_FLAG) !== 0;
  const id = ext ? canId & 0x1fffffff : canId & 0x7ff;
  const hex = `0x${id.toString(16).toUpperCase().padStart(ext ? 8 : 3, '0')}`;
  return channel ? `${hex}@${channel}` : hex;
}

/** Frames and reference samples of the last `windowS` seconds (plus the last frame before it,
 * for sample-and-hold). Times are seconds on one clock (the page's performance.now()). */
export class RollingBuffer {
  constructor({ windowS = DEFAULTS.windowS } = {}) {
    this.windowS = windowS;
    this.ids = new Map(); // key -> { key, label, t: number[], rows: Uint8Array[], head }
    this.ref = { t: [], v: [] };
    this.now = 0;
  }

  clear() {
    this.ids.clear();
    this.ref = { t: [], v: [] };
  }

  clearReference() {
    this.ref = { t: [], v: [] };
  }

  pushFrame(t, canId, channel, data) {
    const key = `${canId >>> 0}:${channel}`;
    let s = this.ids.get(key);
    if (!s) {
      s = { key, label: idLabel(canId >>> 0, channel), t: [], rows: [], head: 0 };
      this.ids.set(key, s);
    }
    s.t.push(t);
    s.rows.push(data);
    if (t > this.now) this.now = t;
  }

  pushReference(t, v) {
    if (!Number.isFinite(v)) return;
    this.ref.t.push(t);
    this.ref.v.push(v);
    if (t > this.now) this.now = t;
  }

  /** Drops what is older than the window (keeps one frame before it per ID). */
  prune() {
    const cut = this.now - this.windowS;
    for (const [k, s] of this.ids) {
      let h = s.head;
      while (h + 1 < s.t.length && s.t[h + 1] <= cut) h++;
      s.head = h;
      if (s.head > 4096) {
        s.t.splice(0, s.head);
        s.rows.splice(0, s.head);
        s.head = 0;
      }
      if (s.t[s.t.length - 1] < cut - this.windowS) this.ids.delete(k); // gone from the bus
    }
    const r = this.ref;
    let i = 0;
    while (i + 1 < r.t.length && r.t[i + 1] <= cut) i++;
    if (i) {
      r.t.splice(0, i);
      r.v.splice(0, i);
    }
  }
}

function lagList(maxLag, steps) {
  if (steps <= 1 || maxLag <= 0) return [0];
  return Array.from({ length: steps }, (_, i) => -maxLag + (2 * maxLag * i) / (steps - 1));
}

function holdAt(ts, vs, q, from = 0) {
  // last index with ts[i] <= q, searching from `from` (monotonic queries)
  let i = from;
  while (i + 1 < ts.length && ts[i + 1] <= q) i++;
  return ts.length && ts[i] <= q ? i : -1;
}

/**
 * Freezes the buffer into what the scorers need:
 *   grid (N times), lags (L), yc (L*N centred reference per lag, Float32 and Float64), vary (L),
 *   ids [{label, key, words (N*W u32), W, width (bytes), changed (W u32 mask), latest row}],
 * or { error } when there is not enough overlap or the reference did not move.
 */
export function buildSnapshot(buf, opts = {}) {
  const o = { ...DEFAULTS, ...opts };
  const r = buf.ref;
  if (r.t.length < 2) return { error: 'move the slider to start the ranking' };
  const now = buf.now;
  const t0 = Math.max(now - o.windowS, r.t[0] + o.maxLagS);
  const t1 = now - o.maxLagS;
  const N = Math.min(Math.floor((t1 - t0) * o.gridHz) + 1, Math.round(o.windowS * o.gridHz));
  if (!(N >= Math.max(20, o.minGrid))) return { error: `collecting: keep moving the slider (${Math.max(0, N / o.gridHz).toFixed(1)} / ${(Math.max(20, o.minGrid) / o.gridHz).toFixed(0)} s)` };
  const start = t1 - (N - 1) / o.gridHz;
  const grid = new Float64Array(N);
  for (let i = 0; i < N; i++) grid[i] = start + i / o.gridHz;

  const lags = lagList(o.maxLagS, o.lagSteps);
  const L = lags.length;
  const yc64 = new Float64Array(L * N);
  const vary = new Float64Array(L);
  const refMeans = new Float64Array(L);
  let moved = false;
  for (let l = 0; l < L; l++) {
    let j = 0;
    let sum = 0;
    const row = yc64.subarray(l * N, (l + 1) * N);
    for (let i = 0; i < N; i++) {
      j = holdAt(r.t, r.v, grid[i] + lags[l], Math.max(j, 0));
      row[i] = j < 0 ? r.v[0] : r.v[j];
      sum += row[i];
    }
    const m = sum / N;
    refMeans[l] = m;
    let v = 0;
    for (let i = 0; i < N; i++) {
      row[i] -= m;
      v += row[i] * row[i];
    }
    vary[l] = v;
    if (v > 0) moved = true;
  }
  if (!moved) return { error: 'the slider has not moved in the window' };

  const ids = [];
  for (const s of buf.ids.values()) {
    if (s.t[s.head] > grid[0]) continue; // not on the bus for the whole window yet
    let width = 64;
    let maxw = 0;
    for (let k = s.head; k < s.t.length; k++) {
      width = Math.min(width, s.rows[k].length);
      maxw = Math.max(maxw, s.rows[k].length);
    }
    if (width === 0) continue;
    const W = Math.ceil(width / 4);
    const words = new Uint32Array(N * W);
    let j = s.head;
    for (let i = 0; i < N; i++) {
      while (j + 1 < s.t.length && s.t[j + 1] <= grid[i]) j++;
      const d = s.rows[j];
      for (let b = 0; b < width; b++) words[i * W + (b >> 2)] |= d[b] << ((b & 3) * 8);
    }
    const changed = new Uint32Array(W);
    let any = 0;
    for (let i = 1; i < N; i++) {
      for (let w = 0; w < W; w++) changed[w] |= words[i * W + w] ^ words[w];
    }
    // rolling counters (a byte, or its low nibble, stepping by 1 on almost every frame) are never
    // part of a signal: their bits are left out of the search, like correlate_signal does
    const counter = new Uint32Array(W);
    const nf = s.t.length - s.head;
    if (nf >= 10) {
      for (let b = 0; b < width; b++) {
        let byteSteps = 0;
        let nibSteps = 0;
        let highMoves = false;
        for (let k = s.head + 1; k < s.t.length; k++) {
          if ((s.rows[k][b] ^ s.rows[k - 1][b]) & 0xf0) highMoves = true;
          const d = (s.rows[k][b] - s.rows[k - 1][b]) & 0xff;
          if (d === 1) byteSteps++;
          if ((d & 0x0f) === 1 || ((s.rows[k][b] & 15) - (s.rows[k - 1][b] & 15) & 15) === 1) nibSteps++;
        }
        if (byteSteps >= 0.8 * (nf - 1) && highMoves) counter[b >> 2] |= 0xff << ((b & 3) * 8);
        else if (nibSteps >= 0.8 * (nf - 1)) counter[b >> 2] |= 0x0f << ((b & 3) * 8);
      }
    }
    for (let w = 0; w < W; w++) {
      changed[w] &= ~counter[w];
      any |= changed[w];
    }
    if (!any) continue;
    ids.push({ label: s.label, key: s.key, words, W, width, changed, counter, latest: s.rows[s.rows.length - 1] });
  }
  // value rows, then the d/dt and d2/dt2 effective references (see derivRefs): 3L rows of N
  const k = Math.max(1, Math.round(o.derivK));
  const { z, varz } = derivRefs(yc64, L, N, k);
  const feats = new Float64Array(3 * L * N);
  feats.set(yc64, 0);
  feats.set(z, L * N);
  const fvar = new Float64Array(3 * L);
  fvar.set(vary, 0);
  fvar.set(varz, L);
  return { N, grid, lags, L, yc64, yc: Float32Array.from(feats), feats, fvar, derivK: k, weights: o.featWeights, vary, refMeans, ids, now };
}

/** Bit positions MSB first (value significance descending), or null if the field does not fit. */
export function positionsMsbFirst(startBit, length, bigEndian, widthBytes) {
  const nbits = widthBytes * 8;
  const out = [];
  if (!bigEndian) {
    if (startBit + length > nbits) return null;
    for (let i = length - 1; i >= 0; i--) out.push(startBit + i);
    return out;
  }
  let bit = startBit;
  for (let i = 0; i < length; i++) {
    if (bit >= nbits) return null;
    out.push(bit);
    if (i + 1 < length) bit = bit % 8 === 0 ? bit + 15 : bit - 1;
  }
  return out;
}

const bitSet = (mask, p) => ((mask[p >> 5] >>> (p & 31)) & 1) === 1;

/**
 * Every (ID, start bit, length, byte order, sign) whose first and last bit both changed in the
 * window: a field with a constant end bit scores the same as the shorter field without it, so
 * this keeps the search exhaustive over distinct series. Big-endian fields that stay inside one
 * byte equal their little-endian twin and are skipped.
 * Returns { fields: Uint32Array(F*4) [idIndex, startBit, length, flags(1 = big endian, 2 = signed)], F, capped }.
 */
export function enumerateFields(snap, opts = {}) {
  const o = { ...DEFAULTS, ...opts };
  const out = [];
  const maxLen = Math.min(o.maxLen, 32);
  for (let k = 0; k < snap.ids.length; k++) {
    const { width, changed } = snap.ids[k];
    const nbits = width * 8;
    for (let lsb = 0; lsb < nbits; lsb++) {
      if (!bitSet(changed, lsb)) continue;
      let stop = lsb + 1; // first counter bit above the LSB: no field may contain it
      while (stop < nbits && !bitSet(snap.ids[k].counter, stop)) stop++;
      for (let len = o.minLen; len <= maxLen; len++) {
        const msb = lsb + len - 1;
        if (msb >= Math.min(nbits, stop)) break;
        if (!bitSet(changed, msb)) continue;
        out.push(k, lsb, len, 0, k, lsb, len, 2);
      }
    }
    // big endian: start = MSB position; walk the sawtooth to the LSB
    for (let start = 0; start < nbits; start++) {
      if (!bitSet(changed, start)) continue;
      let bit = start;
      for (let len = 1; len <= maxLen; len++) {
        if (len > 1) {
          bit = bit % 8 === 0 ? bit + 15 : bit - 1;
          if (bit >= nbits || bitSet(snap.ids[k].counter, bit)) break;
        }
        if (len < o.minLen || !bitSet(changed, bit)) continue;
        if ((start >> 3) === (bit >> 3)) continue; // single byte: same as little endian
        out.push(k, start, len, 1, k, start, len, 3);
      }
    }
  }
  let F = out.length / 4;
  let fields = Uint32Array.from(out);
  let capped = false;
  if (F > o.maxFields) {
    // fair share per ID (round-robin), byte-aligned ends first, then shorter: a noisy ID with
    // hundreds of fields must not crowd out the few fields of a quiet one
    const lsbOf = (f) => (fields[f * 4 + 3] & 1
      ? positionsMsbFirst(fields[f * 4 + 1], fields[f * 4 + 2], true, 64).at(-1)
      : fields[f * 4 + 1]);
    const prio = (f) => (lsbOf(f) % 8 === 0 ? 0 : 2) + (fields[f * 4 + 2] % 8 === 0 ? 0 : 1);
    const perId = new Map();
    for (let f = 0; f < F; f++) {
      const k = fields[f * 4];
      if (!perId.has(k)) perId.set(k, []);
      perId.get(k).push(f);
    }
    const lists = [...perId.values()].map((l) => l.sort((a, b) => prio(a) - prio(b) || fields[a * 4 + 2] - fields[b * 4 + 2] || a - b));
    const kept = new Uint32Array(o.maxFields * 4);
    let n = 0;
    for (let r = 0; n < o.maxFields; r++) {
      let any = false;
      for (const l of lists) {
        if (r < l.length && n < o.maxFields) {
          kept.set(fields.subarray(l[r] * 4, l[r] * 4 + 4), n++ * 4);
          any = true;
        }
      }
      if (!any) break;
    }
    fields = kept;
    F = n;
    capped = true;
  }
  return { fields, F, capped };
}

/** Raw field value at grid point i (two's complement when signed). */
export function fieldValue(words, W, i, pos, signed) {
  let raw = 0;
  const base = i * W;
  for (let b = 0; b < pos.length; b++) {
    const p = pos[b];
    raw = raw * 2 + ((words[base + (p >> 5)] >>> (p & 31)) & 1);
  }
  if (signed && raw >= 2 ** (pos.length - 1)) raw -= 2 ** pos.length;
  return raw;
}

export function fieldSeries(snap, fields, f, out = new Float64Array(snap.N)) {
  const id = snap.ids[fields[f * 4]];
  const pos = positionsMsbFirst(fields[f * 4 + 1], fields[f * 4 + 2], (fields[f * 4 + 3] & 1) === 1, id.width);
  const signed = (fields[f * 4 + 3] & 2) === 2;
  for (let i = 0; i < snap.N; i++) out[i] = fieldValue(id.words, id.W, i, pos, signed);
  return out;
}

/** Same scoring as the shader, in float64: best |Pearson r| over the lags per field.
 * Returns Float32Array(F*2): [r, lagIndex]. */
export function scoreCpu(snap, fields, F) {
  const { N, L, feats, fvar, derivK, weights } = snap;
  const out = new Float32Array(F * 2);
  const x = new Float64Array(N);
  for (let f = 0; f < F; f++) {
    fieldSeries(snap, fields, f, x);
    let s = 0;
    for (let i = 0; i < N; i++) s += x[i];
    const m = s / N;
    let vx = 0;
    for (let i = 0; i < N; i++) {
      x[i] -= m;
      vx += x[i] * x[i];
    }
    const [v1, v2] = derivVariances(x, derivK);
    let best = 0;
    let bestL = 0;
    if (vx > 0) {
      for (let l = 0; l < L; l++) {
        if (!(fvar[l] > 0)) continue;
        const r = [0, 0, 0];
        const vf = [vx, v1, v2];
        for (let c = 0; c < 3; c++) {
          const vy = fvar[c * L + l];
          if (!(vy > 0) || !(vf[c] > 0)) continue;
          const off = (c * L + l) * N;
          let d = 0;
          for (let i = 0; i < N; i++) d += x[i] * feats[off + i];
          r[c] = d / Math.sqrt(vf[c] * vy);
        }
        const sc = combineScore(r[0], r[1], r[2], weights);
        if (Math.abs(sc) > Math.abs(best) + 1e-9) {
          best = sc;
          bestL = l;
        }
      }
    }
    out[f * 2] = best;
    out[f * 2 + 1] = bestL;
  }
  return out;
}

function ranks(v) {
  const idx = Array.from(v, (_, i) => i).sort((a, b) => v[a] - v[b]);
  const r = new Float64Array(v.length);
  for (let i = 0; i < idx.length;) {
    let j = i;
    while (j + 1 < idx.length && v[idx[j + 1]] === v[idx[i]]) j++;
    const avg = (i + j) / 2 + 1;
    for (let k = i; k <= j; k++) r[idx[k]] = avg;
    i = j + 1;
  }
  return r;
}

function pearson(x, y) {
  const n = x.length;
  let mx = 0;
  let my = 0;
  for (let i = 0; i < n; i++) {
    mx += x[i];
    my += y[i];
  }
  mx /= n;
  my /= n;
  let sxy = 0;
  let sxx = 0;
  let syy = 0;
  for (let i = 0; i < n; i++) {
    const a = x[i] - mx;
    const b = y[i] - my;
    sxy += a * b;
    sxx += a * a;
    syy += b * b;
  }
  return sxx > 0 && syy > 0 ? sxy / Math.sqrt(sxx * syy) : 0;
}

/** Byte-boundary completions of a field: `msb` extends the MSB end to bit 7 of its byte (Motorola:
 * start bit), `lsb` the LSB end to bit 0 of its byte; null when already there or over 32 bits. */
function completions(id, startBit, length, bigEndian) {
  const pos = positionsMsbFirst(startBit, length, bigEndian, id.width);
  if (!pos) return {};
  const clean = (g) => g && positionsMsbFirst(g.startBit, g.length, bigEndian, id.width)?.every((p) => !bitSet(id.counter, p)) ? g : null;
  const msb = pos[0];
  const lsb = pos[pos.length - 1];
  const up = 7 - (msb % 8);
  const down = lsb % 8;
  return {
    msb: clean(up && length + up <= 32 ? { startBit: bigEndian ? msb | 7 : startBit, length: length + up } : null),
    lsb: clean(down && length + down <= 32 ? { startBit: bigEndian ? startBit : lsb - down, length: length + down } : null),
  };
}

function exactCandidate(snap, id, idIndex, startBit, length, bigEndian, signed, lagHint) {
  const pos = positionsMsbFirst(startBit, length, bigEndian, id.width);
  if (!pos) return null;
  const { N, L, yc64, vary, lags, feats, fvar, derivK, weights } = snap;
  const x = new Float64Array(N);
  for (let i = 0; i < N; i++) x[i] = fieldValue(id.words, id.W, i, pos, signed);
  let mx = 0;
  for (let i = 0; i < N; i++) mx += x[i];
  mx /= N;
  let vx = 0;
  for (let i = 0; i < N; i++) vx += (x[i] - mx) ** 2;
  if (!(vx > 0)) return null;
  const xc = x.map((v) => v - mx);
  const [v1, v2] = derivVariances(xc, derivK);
  const vf = [vx, v1, v2];
  let best = 0;
  let bestR = [0, 0, 0];
  let bestL = lagHint;
  for (let l = 0; l < L; l++) {
    if (!(vary[l] > 0)) continue;
    const r = [0, 0, 0];
    for (let c = 0; c < 3; c++) {
      const vy = fvar[c * L + l];
      if (!(vy > 0) || !(vf[c] > 0)) continue;
      let d = 0;
      const off = (c * L + l) * N;
      for (let i = 0; i < N; i++) d += xc[i] * feats[off + i];
      r[c] = d / Math.sqrt(vf[c] * vy);
    }
    const sc = combineScore(r[0], r[1], r[2], weights);
    if (Math.abs(sc) > Math.abs(best) + 1e-12) {
      best = sc;
      bestR = r;
      bestL = l;
    }
  }
  const y = yc64.subarray(bestL * N, (bestL + 1) * N);
  // ref (centred) = a * x + b: physical = factor * raw + offset, back on the reference scale
  let sxy = 0;
  for (let i = 0; i < N; i++) sxy += (x[i] - mx) * y[i];
  const factor = sxy / vx;
  const refMean = snap.refMeans[bestL];
  const offset = refMean - factor * mx;
  const spearman = pearson(ranks(x), ranks(y));
  const nbits = new Set(pos);
  return {
    id: id.label,
    key: id.key,
    idIndex,
    start_bit: startBit,
    length,
    byte_order: bigEndian ? 'big_endian' : 'little_endian',
    is_signed: signed,
    bits: nbits,
    r: bestR[0],
    r2: bestR[0] * bestR[0],
    d1r: bestR[1], // correlation of the moves (d/dt) at the chosen lag
    d2r: bestR[2], // of the starts and stops (d2/dt2)
    score: best, // combined (see DEFAULTS.featWeights)
    spearman,
    lag_s: lags[bestL],
    lagIndex: bestL,
    factor,
    offset,
    positions: pos,
  };
}

const isAligned = (c) => (c.length % 8 === 0 && (c.byte_order === 'big_endian' ? c.start_bit % 8 === 7 : c.start_bit % 8 === 0) ? 1 : 0);

/**
 * Exact float64 re-check of the scorer's best `recheck` fields: lag, R², Spearman and a
 * least-squares scale/offset (physical = factor * raw + offset). Fields are widened to byte
 * boundaries where that changes nothing, then overlapping fields of one ID collapse to the best.
 */
export function recheck(snap, fields, F, scores, opts = {}) {
  const o = { ...DEFAULTS, ...opts };
  const order = Array.from({ length: F }, (_, i) => i)
    .filter((f) => Number.isFinite(scores[f * 2]))
    .sort((a, b) => Math.abs(scores[b * 2]) - Math.abs(scores[a * 2]));
  const seen = new Set();
  const cands = [];
  for (const f of order) {
    if (cands.length >= o.recheck) break;
    const k = fields[f * 4];
    const id = snap.ids[k];
    const big = (fields[f * 4 + 3] & 1) === 1;
    const signed = (fields[f * 4 + 3] & 2) === 2;
    const tag = `${k}:${fields[f * 4 + 1]}:${fields[f * 4 + 2]}:${big}:${signed}`;
    if (seen.has(tag)) continue;
    seen.add(tag);
    let c = exactCandidate(snap, id, k, fields[f * 4 + 1], fields[f * 4 + 2], big, signed, scores[f * 2 + 1]);
    if (!c) continue;
    // complete towards whole bytes, the likely DBC geometry: MSB-side bits only when they decode to
    // the same values (sign extension / always 0), LSB-side bits only when they improve the fit
    // (more resolution of the same value; a counter or flag below adds noise and is left out)
    for (const side of ['msb', 'lsb']) {
      const a = completions(id, c.start_bit, c.length, big)[side];
      const w = a && exactCandidate(snap, id, k, a.startBit, a.length, big, signed, c.lagIndex);
      if (w && (side === 'msb' ? Math.abs(w.r2 - c.r2) < 1e-9 : w.r2 > c.r2 + 1e-9)) c = w;
    }
    if (c.score * c.score >= o.minR2) cands.push(c);
  }
  const key = (c) => Math.round(c.score * c.score * 1000);
  cands.sort((a, b) =>
    key(b) - key(a)
    || isAligned(b) - isAligned(a)
    || Math.abs(b.spearman) - Math.abs(a.spearman)
    || (a.is_signed - b.is_signed));
  const kept = [];
  for (const c of cands) {
    if (kept.some((k) => k.key === c.key && [...c.bits].some((b) => k.bits.has(b)))) continue;
    kept.push(c);
    if (kept.length >= o.top) break;
  }
  return kept.map(({ bits, ...c }) => c);
}

/** Physical value of a candidate on a raw payload (the latest frame), or NaN. */
export function decodeCandidate(c, payload) {
  const W = Math.ceil(payload.length / 4);
  const words = new Uint32Array(W);
  for (let b = 0; b < payload.length; b++) words[b >> 2] |= payload[b] << ((b & 3) * 8);
  if (c.positions.some((p) => p >= payload.length * 8)) return NaN;
  return c.factor * fieldValue(words, W, 0, c.positions, c.is_signed) + c.offset;
}

/** One ranking pass with the CPU scorer (Node tests, fallback). */
export function rankCpu(buf, opts = {}) {
  const t0 = performanceNow();
  const snap = buildSnapshot(buf, opts);
  if (snap.error) return { error: snap.error };
  const { fields, F, capped } = enumerateFields(snap, opts);
  const scores = scoreCpu(snap, fields, F);
  const ranked = recheck(snap, fields, F, scores, opts);
  return { ranked, fields: F, capped, ids: snap.ids.length, grid: snap.N, backend: 'cpu', ms: performanceNow() - t0 };
}

function performanceNow() {
  return typeof performance !== 'undefined' ? performance.now() : Date.now();
}
