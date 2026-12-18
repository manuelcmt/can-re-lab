// npm test (in web/) -- reference-based RE through the real gsusb-web driver + SimUsbDevice:
// bit-rate detection, OBD2 reads executed by the bridge (normal mode, ISO-TP flow control),
// OBD2 reference -> proprietary speed, and slider references sent with bridge.sendReference.
// Needs a running server without --simulate (cargo run -p can_mcp_server).
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import path from 'node:path';
import { pathToFileURL, fileURLToPath } from 'node:url';

import { CanLabBridge } from '../bridge.js';
import { detectBitrate } from '../bus-tools.js';
import { SIM_VIN, simVehicle, startSimVehicle } from '../sim-vehicle.js';

const here = path.dirname(fileURLToPath(import.meta.url));
const driverDir = process.env.GSUSB_WEB_DIR ?? path.join(here, '..', 'gsusb-web');
const { Frame, GsUsbDevice } = await import(pathToFileURL(path.join(driverDir, 'gsusb.js')).href);
const { SimUsbDevice } = await import(pathToFileURL(path.join(driverDir, 'simulator.js')).href);

const base = process.env.CAN_LAB_URL ?? 'http://127.0.0.1:8765';
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let rpcId = 100;

async function call(name, args = {}) {
  const res = await fetch(`${base}/mcp`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ jsonrpc: '2.0', id: ++rpcId, method: 'tools/call', params: { name, arguments: args } }),
  });
  return (await res.json()).result;
}
async function tool(name, args) {
  const r = await call(name, args);
  assert.equal(r.isError, false, r.content[0].text);
  return r.structuredContent;
}

let sim, dev, ch, bridge, stopVehicle;
const busStates = [];

before(async () => {
  await fetch(`${base}/api/reset`, { method: 'POST' });
  sim = new SimUsbDevice();
  stopVehicle = startSimVehicle(sim, Frame, { bitrate: 250000 });
  dev = await GsUsbDevice.open(sim);
  ch = dev.channels[0];
});

after(async () => {
  stopVehicle?.();
  bridge?.close();
  await dev?.close();
});

test('passive bit-rate detection finds the bus rate', async () => {
  const r = await detectBitrate(ch, { dwellMs: 150 });
  assert.equal(r.bitrate, 250000, JSON.stringify(r.results));
  assert.ok(r.results[0].errors > 0 && r.results[0].frames === 0, 'the wrong rate only sees error frames');
  assert.equal(ch.started, false);
});

test('OBD2 through the bridge: plan, refusal in listen-only, reads in normal mode', async () => {
  await ch.setBitrate(250000);
  await ch.start({ listenOnly: false });
  bridge = new CanLabBridge({ url: base.replace(/^http/, 'ws') + '/ws', bitrate: 250000, mode: 'listen_only', busStateMs: 200, onBusState: (s) => busStates.push(s) });
  bridge.attach(ch, { device: sim.productName });
  await bridge.connect();
  await sleep(300);
  const plan = await tool('obd2_read', { pids: ['0x0D'] });
  assert.equal(plan.sent, false);
  const refused = await call('obd2_read', { pids: ['0x0D'], confirm_transmit: true });
  assert.equal(refused.isError, true);
  assert.match(refused.content[0].text, /normal mode/);

  // reconnect announcing normal mode (the page does this when listen-only is unticked)
  bridge.close();
  bridge = new CanLabBridge({ url: base.replace(/^http/, 'ws') + '/ws', bitrate: 250000, mode: 'normal', busStateMs: 200, onBusState: (s) => busStates.push(s) });
  bridge.attach(ch, { device: sim.productName });
  await bridge.connect();
  await sleep(300);
  const r = await tool('obd2_read', { vin: true, uds: [{ tx_id: '0x7E0', did: '0xF190' }], pids: ['0x0C'], confirm_transmit: true });
  assert.equal(r.answers['09 02'].last.text, SIM_VIN, JSON.stringify(r));
  assert.ok(r.answers['22 F190'] && r.answers['01 0C'], JSON.stringify(r));
  assert.deepEqual(r.no_answer, []);
  assert.ok(busStates.some((s) => s.state === 'ERROR_ACTIVE'));
  const summary = await tool('get_bus_summary');
  assert.equal(summary.source.bus_state.state, 'ERROR_ACTIVE');
});

test('OBD2 speed reference identifies the proprietary speed field', async () => {
  await tool('start_recording', { name: 'web-drive' });
  const drive = (async () => {
    for (const [thr, brake, ms] of [[80, false, 3500], [20, false, 2500], [100, false, 3000], [0, true, 3000]]) {
      simVehicle.throttle = thr;
      simVehicle.brake = brake;
      await sleep(ms);
    }
    simVehicle.brake = false;
  })();
  const r = await tool('obd2_read', { pids: ['0x0D'], duration_sec: 12, interval_ms: 100, confirm_transmit: true });
  await drive;
  assert.ok(r.answers['01 0D'].count > 20);
  await tool('stop_recording', { name: 'web-drive' });
  await tool('reference_from_obd2', { recording: 'web-drive', pid: '0x0D' });
  const c = await tool('correlate_signal', { recording: 'web-drive' });
  const top = c.ranked[0];
  assert.deepEqual([top.id, top.byte, top.width_bytes, top.byte_order], ['0x1F5', 0, 2, 'little_endian'], JSON.stringify(c.ranked.slice(0, 3)));
  const b = await tool('bitsearch_signal', { recording: 'web-drive', can_id: '0x1F5', lag_s: top.lag_s });
  assert.equal(b.winner.start_bit, 0, b.decision);
  const f = await tool('fit_signal', { recording: 'web-drive', can_id: '0x1F5', start_bit: 0, length: 16, lag_s: b.winner.lag_s, register: true, name: 'VehicleSpeed', unit: 'km/h' });
  assert.equal(f.scale, 0.01, JSON.stringify(f));
  const v = await tool('verify_signal', { recording: 'web-drive', signal: 'VehicleSpeed' });
  assert.equal(v.verdict, 'PASS', JSON.stringify(v));
});

test('slider references from the page are stamped on the adapter clock', async () => {
  const events = [];
  bridge.onEvent = (e) => events.push(e);
  await tool('start_recording', { name: 'web-sweep', reference: 'sweep', unit: '%', min: 0, max: 100 });
  await sleep(100);
  assert.ok(events.some((e) => e.type === 'reference_ui' && e.mode === 'sweep'));
  for (let i = 0; i < 80; i++) {
    const thr = [0, 40, 90, 20][Math.floor(i / 20)];
    simVehicle.throttle = thr;
    bridge.sendReference('value', thr);
    await sleep(50);
  }
  simVehicle.throttle = 0;
  const info = await tool('stop_recording', { name: 'web-sweep' });
  assert.ok(info.reference_values >= 70, JSON.stringify(info));
  const c = await tool('correlate_signal', { recording: 'web-sweep', exclude_ids: ['0x0C9', '0x1F5'] });
  assert.deepEqual([c.ranked[0].id, c.ranked[0].byte], ['0x204', 1], JSON.stringify(c.ranked.slice(0, 3)));
  assert.ok(Math.abs(c.ranked[0].lag_s) <= 0.2, `lag ${c.ranked[0].lag_s}`);
});
