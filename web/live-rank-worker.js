// Module worker for the live sweep ranking: keeps the rolling frame buffer and the slider samples,
// and while a sweep runs scores every field of every ID about every 250 ms on the GPU (WebGPU) or,
// where that is missing, on the CPU. The page never blocks on the scoring.
//
// in:  {type:'frames', t: Float64Array, id: Uint32Array, ch: Uint8Array, len: Uint8Array, data: Uint8Array(n*64)}
//      {type:'ref', t, v}            slider sample (seconds on the page clock)
//      {type:'start', opts?}         sweep started: clears the reference, starts ranking
//      {type:'stop'}                 sweep ended
//      {type:'backend', use}         'auto' | 'gpu' | 'cpu'
//      {type:'compare'}              one GPU-vs-CPU agreement check on the current snapshot
// out: {type:'backend', backend, info, error?}
//      {type:'rank', ranked, backend, ms, fields, ids, grid, capped, error?}
//      {type:'compare', ...}

import { DEFAULTS, RollingBuffer, buildSnapshot, enumerateFields, recheck, scoreCpu } from './live-rank-core.js';
import { GpuScorer } from './live-rank-gpu.js';

const buf = new RollingBuffer();
let opts = { ...DEFAULTS };
let running = false;
let timer = null;
let gpu = null;
let gpuError = null;
let use = 'auto';
const TICK_MS = 250;

const gpuReady = (async () => {
  try {
    gpu = await GpuScorer.create();
  } catch (e) {
    gpuError = String(e?.message ?? e);
  }
  announce();
})();

function backend() {
  if (use === 'cpu') return 'cpu';
  return gpu && !gpu.lost ? 'gpu' : 'cpu';
}

function announce() {
  postMessage({ type: 'backend', backend: backend(), info: backend() === 'gpu' ? gpu.info : 'JavaScript (float64)', error: gpuError });
}

async function score(snap, fields, F, which) {
  if (which === 'gpu') return gpu.score(snap, fields, F);
  return scoreCpu(snap, fields, F);
}

async function tick() {
  timer = null;
  if (!running) return;
  const t0 = performance.now();
  let msg;
  try {
    buf.prune();
    const snap = buildSnapshot(buf, opts);
    if (snap.error) {
      msg = { type: 'rank', error: snap.error, ranked: [] };
    } else {
      const which = backend();
      const { fields, F, capped } = enumerateFields(snap, { ...opts, maxFields: which === 'gpu' ? opts.maxFieldsGpu : opts.maxFields });
      const tScore = performance.now();
      let scores;
      try {
        scores = await score(snap, fields, F, which);
      } catch (e) {
        gpuError = String(e?.message ?? e);
        gpu = null;
        announce();
        scores = scoreCpu(snap, fields, F);
      }
      const scoreMs = performance.now() - tScore;
      const ranked = recheck(snap, fields, F, scores, opts);
      msg = {
        type: 'rank', ranked, backend: which, fields: F, ids: snap.ids.length, grid: snap.N, capped,
        scoreMs, ms: performance.now() - t0,
      };
    }
  } catch (e) {
    msg = { type: 'rank', error: String(e?.message ?? e), ranked: [] };
  }
  if (!running) return;
  postMessage(msg);
  // the CPU path can take longer than a tick on a busy bus: never queue up
  const spent = performance.now() - t0;
  timer = setTimeout(tick, Math.max(TICK_MS - spent, spent * 0.5, 20));
}

async function compare() {
  await gpuReady;
  buf.prune();
  const snap = buildSnapshot(buf, opts);
  if (snap.error) return { type: 'compare', error: snap.error };
  if (!gpu) return { type: 'compare', error: gpuError ?? 'no GPU' };
  const { fields, F } = enumerateFields(snap, { ...opts, maxFields: opts.maxFieldsGpu });
  let t = performance.now();
  const g = await gpu.score(snap, fields, F);
  const gpuMs = performance.now() - t;
  t = performance.now();
  const c = scoreCpu(snap, fields, F);
  const cpuMs = performance.now() - t;
  let maxDiff = 0;
  let lagMismatch = 0;
  for (let f = 0; f < F; f++) {
    maxDiff = Math.max(maxDiff, Math.abs(Math.abs(g[f * 2]) - Math.abs(c[f * 2])));
    if (g[f * 2 + 1] !== c[f * 2 + 1] && Math.abs(c[f * 2]) > 0.5) lagMismatch++;
  }
  const top = (s) => recheck(snap, fields, F, s, opts).map((x) => `${x.id}:${x.start_bit}|${x.length}${x.byte_order[0]}${x.is_signed ? 's' : 'u'}`);
  const gt = top(g);
  const ct = top(c);
  return { type: 'compare', fields: F, ids: snap.ids.length, grid: snap.N, lags: snap.L, gpuMs, cpuMs, maxAbsRDiff: maxDiff, lagMismatch, gpuTop: gt, cpuTop: ct, sameTop: gt.join() === ct.join(), info: gpu.info };
}

onmessage = async ({ data: m }) => {
  switch (m.type) {
    case 'frames':
      for (let i = 0; i < m.t.length; i++) buf.pushFrame(m.t[i], m.id[i], m.ch[i], m.data.slice(i * 64, i * 64 + m.len[i]));
      break;
    case 'ref':
      buf.pushReference(m.t, m.v);
      break;
    case 'start':
      opts = { ...DEFAULTS, ...(m.opts ?? {}) };
      buf.windowS = opts.windowS;
      buf.clearReference();
      running = true;
      await gpuReady;
      if (!timer && running) timer = setTimeout(tick, TICK_MS);
      break;
    case 'stop':
      running = false;
      clearTimeout(timer);
      timer = null;
      break;
    case 'backend':
      use = m.use;
      await gpuReady;
      announce();
      break;
    case 'compare':
      postMessage(await compare());
      break;
    case 'clear':
      buf.clear();
      break;
  }
};
