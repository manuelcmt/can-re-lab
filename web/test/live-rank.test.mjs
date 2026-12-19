// node --test test/live-rank.test.mjs -- live sweep ranking, CPU scorer (no server needed).
// Synthetic bus: test/synthetic-bus.js.
import assert from 'node:assert/strict';
import { test } from 'node:test';

import { synthetic } from './synthetic-bus.js';
import {
  RollingBuffer, buildSnapshot, decodeCandidate, enumerateFields, positionsMsbFirst, rankCpu, scoreCpu,
} from '../live-rank-core.js';

test('positions follow DBC conventions', () => {
  assert.deepEqual(positionsMsbFirst(16, 16, false, 8), Array.from({ length: 16 }, (_, i) => 31 - i));
  // Motorola start 7, length 16: MSB bit 7 .. bit 0, then bit 15 .. bit 8
  assert.deepEqual(positionsMsbFirst(7, 16, true, 8), [7, 6, 5, 4, 3, 2, 1, 0, 15, 14, 13, 12, 11, 10, 9, 8]);
  assert.equal(positionsMsbFirst(60, 8, false, 8), null);
});

test('CPU ranking finds speed with its lag and scale', () => {
  const r = rankCpu(synthetic());
  assert.ok(!r.error, r.error);
  const c = r.ranked[0];
  assert.equal(c.id, '0x1F5', JSON.stringify(r.ranked.slice(0, 3), null, 1));
  assert.deepEqual([c.start_bit, c.length, c.byte_order, c.is_signed], [16, 16, 'little_endian', false]);
  assert.ok(c.r2 > 0.98 && c.spearman > 0.98, JSON.stringify(c));
  assert.ok(Math.abs(c.lag_s - 0.4) <= 0.2, `lag ${c.lag_s}`);
  assert.ok(Math.abs(c.factor - 0.01) < 0.0005, `factor ${c.factor}`);
  const raw = 12345;
  const v = decodeCandidate(c, Uint8Array.of(0, 0x20, raw & 0xff, raw >> 8, 0, 0, 0, 0));
  assert.ok(Math.abs(v - 123.45) < 1.5, `decoded ${v}`);
  // no other field of 0x1F5 overlapping the winner
  assert.ok(!r.ranked.slice(1).some((x) => x.id === '0x1F5' && x.start_bit >= 16 && x.start_bit < 32));
});

test('field enumeration keeps only fields whose end bits change, Motorola included', () => {
  const buf = synthetic();
  const snap = buildSnapshot(buf);
  const { fields, F } = enumerateFields(snap);
  const all = [];
  for (let f = 0; f < F; f++) all.push([snap.ids[fields[f * 4]].label, fields[f * 4 + 1], fields[f * 4 + 2], fields[f * 4 + 3]]);
  assert.ok(all.some(([id, s, l, fl]) => id === '0x2E4' && s === 15 && fl & 1), 'big-endian field over bytes 1..2');
  assert.ok(!all.some(([id]) => id === '0x3D1'), 'the 1-bit door field is below min length');
  const scores = scoreCpu(snap, fields, F);
  assert.equal(scores.length, F * 2);
});

test('no ranking before the slider moved', () => {
  const buf = new RollingBuffer();
  for (let i = 0; i < 1000; i++) {
    buf.pushFrame(i * 0.01, 0x100, 0, Uint8Array.of(i & 0xff, 0));
    if (i % 5 === 0) buf.pushReference(i * 0.01, 10);
  }
  assert.match(rankCpu(buf).error, /not moved/);
});

test('completion to whole bytes: sign extension yes, a counter byte below no', () => {
  const buf = new RollingBuffer();
  for (let i = 0; i < 3000; i++) {
    const ts = i * 0.01;
    const deg = 45 * Math.sin(ts * 0.5);
    const st = Math.round(deg * 10) & 0xffff;
    buf.pushFrame(ts, 0x2e4, 0, Uint8Array.of(st & 0xff, st >> 8, 0, 0, 0, 0, 0, 0x5a));
    const thr = 50 + 45 * Math.sin(ts * 0.31);
    if (i % 3 === 0) buf.pushFrame(ts + 1e-6, 0x204, 0, Uint8Array.of((i / 3) & 0xff, Math.round(thr * 2.5), 0, 0, 0, 0, 0, 0));
    if (i % 5 === 0) buf.pushReference(ts + 0.5, deg); // steering, followed 0.5 s late
  }
  buf.prune();
  const c = rankCpu(buf).ranked[0];
  assert.deepEqual([c.id, c.start_bit, c.length, c.is_signed], ['0x2E4', 0, 16, true], JSON.stringify(c));
  assert.ok(Math.abs(c.factor - 0.1) < 0.002 && Math.abs(c.lag_s - 0.5) <= 0.2, JSON.stringify(c));

  const b2 = new RollingBuffer();
  for (let i = 0; i < 3000; i++) {
    const ts = i * 0.01;
    const thr = 50 + 45 * Math.sin(ts * 0.31) + 5 * Math.sin(ts * 1.7);
    if (i % 3 === 0) b2.pushFrame(ts, 0x204, 0, Uint8Array.of((i / 3) & 0xff, Math.round(thr * 2.5), 0, 0, 0, 0, 0, 0));
    if (i % 5 === 0) b2.pushReference(ts, thr);
  }
  b2.prune();
  const t = rankCpu(b2).ranked[0];
  assert.deepEqual([t.id, t.start_bit, t.length], ['0x204', 8, 8], JSON.stringify(t));
});

test('counter bits never enter a field', () => {
  const buf = synthetic(); // 0x1F5 byte 0 low nibble is a counter
  const snap = buildSnapshot(buf);
  const id = snap.ids.find((x) => x.label === '0x1F5');
  assert.equal(id.counter[0] & 0xff, 0x0f);
  const { fields, F } = enumerateFields(snap);
  for (let f = 0; f < F; f++) {
    if (snap.ids[fields[f * 4]] !== id) continue;
    const pos = positionsMsbFirst(fields[f * 4 + 1], fields[f * 4 + 2], (fields[f * 4 + 3] & 1) === 1, 8);
    assert.ok(pos.every((p) => p > 3), `field ${fields[f * 4 + 1]}|${fields[f * 4 + 2]} contains counter bits`);
  }
});

test('behaviour matching: moves (d/dt) beat a drift that only shares the trend', () => {
  // a follow pattern: the plan has approximate values ("a little left"); the real control reaches
  // other values, 0.8 s later. A decoy (a temperature) rises steadily: same trend, no moves.
  const truth = [0, 5, -3, 10, 6, 18, 12, 25, 20, 32, 28, 40];
  const plan = [0, 8, -6, 7, 9, 14, 15, 30, 16, 36, 22, 45];
  const seg = 2.5;
  const at = (vals, t) => {
    const k = Math.min(vals.length - 1, Math.floor(t / seg));
    const f = Math.min(1, (t - k * seg) / 0.8);
    return k === 0 ? vals[0] : vals[k - 1] + (vals[k] - vals[k - 1]) * (0.5 - 0.5 * Math.cos(Math.PI * f));
  };
  const run = () => {
    const buf = new RollingBuffer();
    for (let i = 0; i < 3000; i++) {
      const ts = i * 0.01;
      const st = Math.round(at(truth, Math.max(0, ts - 0.8)) * 10) & 0xffff;
      buf.pushFrame(ts, 0x2e4, 0, Uint8Array.of(st & 0xff, st >> 8, 0, 0, 0, 0, 0, 0));
      buf.pushFrame(ts, 0x300, 0, Uint8Array.of(40 + Math.floor(ts * 1.4), 0, 0, 0)); // coolant: +1 every 0.7 s
      if (i % 5 === 0) buf.pushReference(ts, at(plan, ts));
    }
    return buf;
  };
  const bestPerId = (buf, featWeights) => {
    const snap = buildSnapshot(buf, featWeights ? { featWeights } : {});
    const { fields, F } = enumerateFields(snap);
    const sc = scoreCpu(snap, fields, F);
    const best = {};
    for (let f = 0; f < F; f++) {
      const id = snap.ids[fields[f * 4]].label;
      if (Math.abs(sc[f * 2]) > Math.abs(best[id] ?? 0)) best[id] = sc[f * 2];
    }
    return best;
  };
  const buf = run();
  const r = rankCpu(buf);
  assert.ok(!r.error, r.error);
  const st = r.ranked[0];
  assert.equal(st.id, '0x2E4');
  assert.ok(st.d1r > 0.8, `steering moves r ${st.d1r}`);
  assert.ok(Math.abs(st.lag_s + 0.8) <= 0.2, `lag ${st.lag_s}`);
  const moves = bestPerId(buf);
  const values = bestPerId(buf, [1, 0, 0]);
  const margin = (b) => Math.abs(b['0x2E4']) - Math.abs(b['0x300']);
  console.log(`values only: steering ${values['0x2E4'].toFixed(3)} vs drift ${values['0x300'].toFixed(3)}; with moves: ${moves['0x2E4'].toFixed(3)} vs ${moves['0x300'].toFixed(3)}`);
  assert.ok(margin(values) < 0.12, 'the drift is a close competitor on values alone');
  assert.ok(margin(moves) > 0.2, 'the moves separate them');
});

test('a reference with gaps (follow holds) is scored on the holds only, full width', () => {
  // the person follows a plan; only the settled part of each hold is a reference sample, the moves
  // are gaps. The plan's values are approximate ("a little left": -12, done at -24).
  const truth = [0, 45, 0, -24, 45, -45, 9, 0, 30, -10];
  const plan = [0, 45, 0, -12, 45, -45, 15, 0, 20, -12];
  const buf = new RollingBuffer();
  const seg = 3.5;
  for (let i = 0; i < 3500; i++) {
    const ts = i * 0.01;
    const k = Math.floor(ts / seg);
    const into = ts - k * seg;
    const prev = truth[Math.max(0, k - 1)];
    const deg = into < 1.2 ? prev + (truth[k] - prev) * (0.5 - 0.5 * Math.cos(Math.PI * into / 1.2)) : truth[k];
    const st = Math.round(deg * 10) & 0xffff;
    buf.pushFrame(ts, 0x2e4, 0, Uint8Array.of(st & 0xff, st >> 8, (i & 15) | 0x40, 0, 0, 0, 0, 0));
    if (i % 5 === 0) buf.pushReference(ts, into >= 1.8 ? plan[k] : null);
  }
  const r = rankCpu(buf);
  assert.ok(!r.error, r.error);
  const c = r.ranked[0];
  assert.deepEqual([c.id, c.start_bit, c.length, c.is_signed], ['0x2E4', 0, 16, true], JSON.stringify(r.ranked.slice(0, 3).map(({ positions, ...x }) => x)));
  assert.ok(Math.abs(c.lag_s) <= 0.2, `lag ${c.lag_s}`);
  assert.ok(c.r2 > 0.85, `r2 ${c.r2}`);
});

test('a slow flag nibble below a field is not taken as its low bits', () => {
  const truth = [0, 45, 0, -24, 45, -45, 9, 0, 30, -10];
  const plan = [0, 45, 0, -12, 45, -45, 15, 0, 20, -12];
  const buf = new RollingBuffer();
  const seg = 3.5;
  for (let i = 0; i < 3500; i++) {
    const ts = i * 0.01;
    const k = Math.floor(ts / seg);
    const into = ts - k * seg;
    const prev = truth[Math.max(0, k - 1)];
    const deg = into < 1.2 ? prev + (truth[k] - prev) * (0.5 - 0.5 * Math.cos(Math.PI * into / 1.2)) : truth[k];
    const flags = [3, 9, 5, 12, 6][Math.floor(ts / 2.3) % 5]; // a status nibble on its own schedule
    const raw = ((Math.round(deg * 2) << 4) | flags) & 0xffff;
    buf.pushFrame(ts, 0x2e4, 0, Uint8Array.of(raw & 0xff, raw >> 8, 0, 0, 0, 0, 0, 0));
    if (i % 5 === 0) buf.pushReference(ts, into >= 1.8 ? plan[k] : null);
  }
  const r = rankCpu(buf);
  assert.ok(!r.error, r.error);
  const c = r.ranked[0];
  assert.deepEqual([c.id, c.start_bit, c.length, c.is_signed], ['0x2E4', 4, 12, true], JSON.stringify(r.ranked.slice(0, 3).map(({ positions, ...x }) => x)));
});
