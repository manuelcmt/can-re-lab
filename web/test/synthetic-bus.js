// Synthetic bus shared by the Node test (CPU scorer) and live-rank-gpu.html (shader vs CPU).
// Mirrors can_captur_core::re::correlate::tests::synthetic: speed u16 LE 0.01 km/h in bytes 2..3 of
// 0x1F5 with a counter in byte 0, a noisy 0x0C9, a door bit in 0x3D1, a big-endian int16 in 0x2E4,
// and a human-ish reference: `lag` s late, rounded to 1 km/h, one wrong input.
import { RollingBuffer } from '../live-rank-core.js';

export function synthetic({ lag = 0.4, seconds = 30, bigEndianSteering = true } = {}) {
  const buf = new RollingBuffer({ windowS: 30 });
  let seed = 7;
  const rnd = () => {
    seed ^= seed << 13; seed ^= seed >>> 17; seed ^= seed << 5;
    return seed >>> 0;
  };
  const steps = seconds * 100;
  for (let i = 0; i < steps; i++) {
    const ts = i * 0.01;
    const speed = 60 + 50 * Math.sin(ts * 0.4) + 10 * Math.cos(ts * 1.3);
    const raw = Math.floor(speed / 0.01);
    buf.pushFrame(ts, 0x1f5, 0, Uint8Array.of(i & 0xf, 0x20, raw & 0xff, raw >> 8, 0, 0, 0, 0));
    if (i % 2 === 0) buf.pushFrame(ts + 1e-6, 0x0c9, 0, Uint8Array.of(rnd() & 0xff, 3));
    if (i % 10 === 0) buf.pushFrame(ts + 2e-6, 0x3d1, 0, Uint8Array.of(0, (Math.floor(i / 500) % 2), 0, 0));
    if (bigEndianSteering && i % 2 === 0) {
      // an unrelated slow big-endian int16 (steering-like), to exercise Motorola fields
      const st = Math.round(300 * Math.sin(ts * 0.5)) & 0xffff;
      buf.pushFrame(ts + 3e-6, 0x2e4, 0, Uint8Array.of(0, st >> 8, st & 0xff, 0, 0, 0, 0, 0));
    }
    if (i % 5 === 0) buf.pushReference(ts + lag, i === 1500 ? 0 : Math.round(speed));
  }
  buf.prune();
  return buf;
}
