// A small simulated car for gsusb-web's SimUsbDevice, so the reverse-engineering workflows can be
// exercised without hardware. Pass the driver's Frame class in (keeps this file driver-agnostic).
//
//   const stop = startSimVehicle(sim, Frame, { bitrate: 500000 });
//   simVehicle.brake = true;   // pedal pressed
//
// IDs: 0x0C9 rpm (+counter/checksum) 100 Hz, 0x1A0 brake switch bit 12 + pressure byte 2 50 Hz,
// 0x1F5 vehicle speed u16 LE 0.01 km/h 50 Hz, 0x204 throttle byte 1 (0.4 %/bit) 33 Hz,
// 0x2E4 steering int16 0.1 deg 50 Hz, 0x3D1 blinkers 10 Hz.
// An engine ECU answers OBD2 (0x7DF/0x7E0 -> 0x7E8: 01 0C/0D/05/11, 09 02 VIN, 22 F190 VIN, with
// ISO-TP flow control) when the adapter is in normal mode. If the adapter's bit rate differs from
// `bitrate`, only error frames arrive (like a real bus).

export const simVehicle = { brake: false, throttle: 0, steering: 0, leftBlinker: false, rightBlinker: false, speed: 0, rpm: 800 };
export const SIM_VIN = '1HGCM82633A004352';

export function startSimVehicle(sim, Frame, { channel = 0, tickMs = 10, bitrate = null, ecu = true } = {}) {
  const counters = {};
  const next = {};
  const xor = (d) => {
    d[7] = d.slice(0, 7).reduce((a, b) => a ^ b, 0x5a);
    return d;
  };
  const msgs = [
    [0x0c9, 10, (c) => {
      const raw = Math.round((simVehicle.rpm + Math.random() * 8 - 4) * 4);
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
    [0x1f5, 20, () => {
      const raw = Math.round(simVehicle.speed * 100);
      return [raw & 0xff, raw >> 8, 0, 0x04, 0, 0, 0, 0];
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
  const rateOk = () => !bitrate || sim.channels[channel]?.bittiming?.bitrate === bitrate;
  let lastErr = 0;
  const timer = setInterval(() => {
    const now = performance.now();
    simVehicle.rpm += (800 + simVehicle.throttle * 45 - simVehicle.rpm) * 0.05;
    const accel = (simVehicle.throttle * 1.6 - simVehicle.speed) * 0.008 - (simVehicle.brake ? 0.16 : 0);
    simVehicle.speed = Math.max(0, simVehicle.speed + accel);
    if (!rateOk()) {
      // wrong bit rate: the controller only sees bus errors
      if (now - lastErr > 50) {
        lastErr = now;
        sim.inject(new Frame(0x20000000 | 0x08, [0, 0, 0x08, 0, 0, 0, 0, 0]), channel);
      }
      return;
    }
    for (const [id, period, build] of msgs) {
      if ((next[id] ?? 0) > now) continue;
      next[id] = now + period;
      counters[id] = ((counters[id] ?? 0) + 1) & 0xff;
      sim.inject(Frame.standard(id, build(counters[id])), channel);
    }
  }, tickMs);
  if (ecu) attachEcu(sim, Frame, channel);
  return () => {
    clearInterval(timer);
    sim.onTransmit = null;
  };
}

function attachEcu(sim, Frame, channel) {
  let pending = [];
  const pad = (a) => [...a, ...Array(8 - a.length).fill(0xaa)];
  const send = (bytes) => sim.inject(Frame.standard(0x7e8, pad(bytes)), channel);
  const answer = (p) => {
    if (p.length <= 7) return send([p.length, ...p]);
    send([0x10 | (p.length >> 8), p.length & 0xff, ...p.slice(0, 6)]);
    pending = [];
    for (let i = 6, sn = 1; i < p.length; i += 7, sn++) pending.push([0x20 | (sn % 16), ...p.slice(i, i + 7)]);
  };
  const vin = [...SIM_VIN].map((c) => c.charCodeAt(0));
  sim.onTransmit = (f, ch) => {
    if (ch !== channel || f.isExtended || (f.id !== 0x7df && f.id !== 0x7e0)) return;
    const d = [...f.data];
    if (d[0] >> 4 === 3) {
      pending.forEach((c) => send(c));
      pending = [];
      return;
    }
    const [, svc, a, b] = d;
    setTimeout(() => {
      if (svc === 0x01) {
        const v = {
          0x05: [0x5c],
          0x0c: [((simVehicle.rpm * 4) >> 8) & 0xff, (simVehicle.rpm * 4) & 0xff],
          0x0d: [Math.min(255, Math.round(simVehicle.speed))],
          0x11: [Math.round(simVehicle.throttle * 2.55)],
        }[a];
        if (v) answer([0x41, a, ...v]);
      } else if (svc === 0x09 && a === 0x02) {
        answer([0x49, 0x02, 0x01, ...vin]);
      } else if (svc === 0x22 && a === 0xf1 && b === 0x90) {
        answer([0x62, 0xf1, 0x90, ...vin]);
      } else if (f.id === 0x7e0) {
        answer([0x7f, svc, 0x11]);
      }
    }, 2);
  };
}
