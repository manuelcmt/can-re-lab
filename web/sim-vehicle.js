// A small simulated car for gsusb-web's SimUsbDevice, so the reverse-engineering wizard can be
// exercised without hardware. Pass the driver's Frame class in (keeps this file driver-agnostic).
//
//   const stop = startSimVehicle(sim, Frame);
//   simVehicle.brake = true;   // pedal pressed
//
// IDs: 0x0C9 rpm (+counter/checksum) 100 Hz, 0x1A0 brake switch bit 12 + pressure byte 2 50 Hz,
// 0x204 throttle byte 1 (0.4 %/bit) 33 Hz, 0x2E4 steering int16 0.1 deg 50 Hz, 0x3D1 blinkers 10 Hz.

export const simVehicle = { brake: false, throttle: 0, steering: 0, leftBlinker: false, rightBlinker: false };

export function startSimVehicle(sim, Frame, { channel = 0, tickMs = 10 } = {}) {
  const counters = {};
  const next = {};
  let rpm = 800;
  const xor = (d) => {
    d[7] = d.slice(0, 7).reduce((a, b) => a ^ b, 0x5a);
    return d;
  };
  const msgs = [
    [0x0c9, 10, (c) => {
      const raw = Math.round((rpm + Math.random() * 8 - 4) * 4);
      return xor([c & 0x0f, raw & 0xff, raw >> 8, 0, 0x5c, 0, 0, 0]);
    }],
    [0x1a0, 20, (c) => {
      const d = [0, 0, 0, 0, 0, 0, c & 0x0f, 0];
      if (simVehicle.brake) {
        d[1] |= 0x10;
        d[2] = 120 + Math.floor(Math.random() * 4);
      }
      return xor(d);
    }],
    [0x204, 30, (c) => [c & 0xff, Math.round(Math.min(100, Math.max(0, simVehicle.throttle)) * 2.5), 0, 0, 0, 0, 0, 0]],
    [0x2e4, 20, () => {
      const raw = Math.round(simVehicle.steering * 10) & 0xffff;
      return xor([raw & 0xff, raw >> 8, 0, 0, 0, 0, 0, 0]);
    }],
    [0x3d1, 100, () => {
      const on = Math.floor(Date.now() / 333) % 2 === 0;
      return [(simVehicle.leftBlinker && on ? 1 : 0) | (simVehicle.rightBlinker && on ? 2 : 0), 0, 0, 0, 0, 0, 0, 0];
    }],
  ];
  const timer = setInterval(() => {
    const now = performance.now();
    rpm += (800 + simVehicle.throttle * 45 - rpm) * 0.05;
    for (const [id, period, build] of msgs) {
      if ((next[id] ?? 0) > now) continue;
      next[id] = now + period;
      counters[id] = ((counters[id] ?? 0) + 1) & 0xff;
      sim.inject(Frame.standard(id, build(counters[id])), channel);
    }
  }, tickMs);
  return () => clearInterval(timer);
}
