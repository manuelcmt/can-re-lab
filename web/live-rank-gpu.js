// WebGPU scorer for the live sweep ranking: one thread per candidate field walks the time grid
// once, extracts the field from the sample-and-held payload words (shifts and masks, Intel or
// Motorola), and keeps the cross sums against every lagged reference, so the best |Pearson r| over
// all lags comes out in one pass. float32 only (WGSL has no f64): values are normalised by 2^length
// and shifted by their first sample before summing, which is enough to rank; the top fields are
// re-checked exactly in float64 by live-rank-core.js `recheck`.
// Output per field: vec2(r, lag index), the same layout as live-rank-core.js `scoreCpu`.

export const MAX_LAGS = 64;
const WG = 64;

const SHADER = /* wgsl */ `
struct Params { n: u32, lags: u32, fields: u32, pad: u32 }
@group(0) @binding(0) var<uniform> P: Params;
@group(0) @binding(1) var<storage, read> words: array<u32>;
@group(0) @binding(2) var<storage, read> idInfo: array<vec2<u32>>;   // (word base, words per row)
@group(0) @binding(3) var<storage, read> fields: array<vec4<u32>>;   // (id, start bit, length, flags)
@group(0) @binding(4) var<storage, read> yc: array<f32>;             // lags * n, centred reference
@group(0) @binding(5) var<storage, read> vary: array<f32>;           // per lag: sum yc^2
@group(0) @binding(6) var<storage, read_write> out: array<vec2<f32>>;

fn bit_at(base: u32, p: u32) -> u32 {
  return (words[base + (p >> 5u)] >> (p & 31u)) & 1u;
}

@compute @workgroup_size(${WG})
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
  let f = gid.x;
  if (f >= P.fields) { return; }
  let fd = fields[f];
  let info = idInfo[fd.x];
  let start = fd.y;
  let len = fd.z;
  let big = (fd.w & 1u) == 1u;
  let is_signed = (fd.w & 2u) == 2u;
  let scale = 1.0 / exp2(f32(len));

  var sxy: array<f32, ${MAX_LAGS}>;
  for (var l = 0u; l < P.lags; l++) { sxy[l] = 0.0; }
  var sx = 0.0;
  var sxx = 0.0;
  var x0 = 0.0;
  for (var i = 0u; i < P.n; i++) {
    let base = info.x + i * info.y;
    var raw = 0u;
    var p = start;
    for (var b = 0u; b < len; b++) {
      // MSB first: Intel walks down from start+len-1, Motorola walks the sawtooth from start
      let q = select(start + len - 1u - b, p, big);
      raw = (raw << 1u) | bit_at(base, q);
      if (big) { p = select(p - 1u, p + 15u, (p & 7u) == 0u); }
    }
    var v = f32(raw);
    if (is_signed) {
      if (len >= 32u) { v = f32(bitcast<i32>(raw)); }
      else if (((raw >> (len - 1u)) & 1u) == 1u) { v = v - exp2(f32(len)); }
    }
    var x = v * scale;
    if (i == 0u) { x0 = x; }
    x = x - x0;
    sx += x;
    sxx += x * x;
    for (var l = 0u; l < P.lags; l++) { sxy[l] += x * yc[l * P.n + i]; }
  }
  let n = f32(P.n);
  let vx = sxx - sx * sx / n;
  var best = 0.0;
  var bestL = 0u;
  if (vx > 0.0) {
    for (var l = 0u; l < P.lags; l++) {
      let vy = vary[l];
      if (vy <= 0.0) { continue; }
      let r = sxy[l] / sqrt(vx * vy);
      if (abs(r) > abs(best) + 1e-6) { best = r; bestL = l; }
    }
  }
  out[f] = vec2<f32>(best, f32(bestL));
}
`;

export class GpuScorer {
  static async create() {
    const gpu = globalThis.navigator?.gpu;
    if (!gpu) throw new Error('WebGPU is not available in this browser');
    const adapter = await gpu.requestAdapter({ powerPreference: 'high-performance' });
    if (!adapter) throw new Error('no WebGPU adapter (blocklisted GPU or driver?)');
    const device = await adapter.requestDevice({
      requiredLimits: {
        maxStorageBufferBindingSize: adapter.limits.maxStorageBufferBindingSize,
        maxBufferSize: adapter.limits.maxBufferSize,
      },
    });
    let info = '';
    try {
      const ai = adapter.info ?? (await adapter.requestAdapterInfo?.());
      info = [ai?.vendor, ai?.architecture, ai?.description].filter(Boolean).join(' ');
    } catch { /* optional */ }
    return new GpuScorer(device, info);
  }

  constructor(device, info) {
    this.device = device;
    this.info = info || 'WebGPU';
    this.lost = false;
    this.chain = Promise.resolve();
    device.lost.then(() => { this.lost = true; });
    const module = device.createShaderModule({ code: SHADER });
    this.pipeline = device.createComputePipeline({ layout: 'auto', compute: { module, entryPoint: 'main' } });
    this.bufs = {};
    this.params = device.createBuffer({ size: 16, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST });
  }

  #buf(name, bytes, usage) {
    const size = Math.max(16, Math.ceil(bytes / 16) * 16);
    const b = this.bufs[name];
    if (b && b.size >= size) return b;
    b?.destroy();
    let alloc = 1 << 12;
    while (alloc < size) alloc *= 2;
    this.bufs[name] = this.device.createBuffer({ size: alloc, usage });
    return this.bufs[name];
  }

  #upload(name, data) {
    const b = this.#buf(name, data.byteLength, GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST);
    this.device.queue.writeBuffer(b, 0, data.buffer, data.byteOffset, data.byteLength);
    return b;
  }

  /** Scores `F` fields of a live-rank-core snapshot. Returns Float32Array(F*2) [r, lag index]. */
  score(snap, fields, F) {
    // one dispatch at a time: the read-back buffer is shared
    const run = this.chain.then(() => this.#score(snap, fields, F));
    this.chain = run.catch(() => {});
    return run;
  }

  async #score(snap, fields, F) {
    if (this.lost) throw new Error('WebGPU device lost');
    if (snap.L > MAX_LAGS) throw new Error(`at most ${MAX_LAGS} lags`);
    const dev = this.device;
    let total = 0;
    const info = new Uint32Array(snap.ids.length * 2);
    snap.ids.forEach((id, k) => {
      info[k * 2] = total;
      info[k * 2 + 1] = id.W;
      total += id.words.length;
    });
    const words = new Uint32Array(Math.max(total, 4));
    snap.ids.forEach((id, k) => words.set(id.words, info[k * 2]));

    dev.queue.writeBuffer(this.params, 0, Uint32Array.of(snap.N, snap.L, F, 0));
    const bWords = this.#upload('words', words);
    const bInfo = this.#upload('info', info.length ? info : new Uint32Array(4));
    const bFields = this.#upload('fields', fields.subarray(0, F * 4));
    const bYc = this.#upload('yc', snap.yc);
    const bVary = this.#upload('vary', Float32Array.from(snap.vary));
    const outBytes = F * 8;
    const bOut = this.#buf('out', outBytes, GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_SRC);
    const bRead = this.#buf('read', outBytes, GPUBufferUsage.MAP_READ | GPUBufferUsage.COPY_DST);

    const bind = dev.createBindGroup({
      layout: this.pipeline.getBindGroupLayout(0),
      entries: [this.params, bWords, bInfo, bFields, bYc, bVary, bOut].map((buffer, binding) => ({ binding, resource: { buffer } })),
    });
    const enc = dev.createCommandEncoder();
    const pass = enc.beginComputePass();
    pass.setPipeline(this.pipeline);
    pass.setBindGroup(0, bind);
    pass.dispatchWorkgroups(Math.ceil(F / WG));
    pass.end();
    enc.copyBufferToBuffer(bOut, 0, bRead, 0, outBytes);
    dev.queue.submit([enc.finish()]);
    await bRead.mapAsync(GPUMapMode.READ, 0, outBytes);
    const res = new Float32Array(bRead.getMappedRange(0, outBytes).slice(0));
    bRead.unmap();
    return res;
  }

  destroy() {
    for (const b of Object.values(this.bufs)) b.destroy();
    this.params.destroy();
    this.device.destroy();
  }
}
