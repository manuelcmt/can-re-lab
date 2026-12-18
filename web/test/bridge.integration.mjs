// npm test (in web/)  -- real gsusb-web driver + SimUsbDevice -> CanLabBridge -> can_mcp_server.
// Needs a running server (cargo run -p can_mcp_server) and the driver in web/gsusb-web/
// (override with GSUSB_WEB_DIR). CAN_LAB_URL defaults to http://127.0.0.1:8765.
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import path from 'node:path';
import { pathToFileURL, fileURLToPath } from 'node:url';

import { CanLabBridge } from '../bridge.js';
import { simVehicle, startSimVehicle } from '../sim-vehicle.js';

const here = path.dirname(fileURLToPath(import.meta.url));
const driverDir = process.env.GSUSB_WEB_DIR ?? path.join(here, '..', 'gsusb-web');
const { Frame, GsUsbDevice } = await import(pathToFileURL(path.join(driverDir, 'gsusb.js')).href);
const { SimUsbDevice } = await import(pathToFileURL(path.join(driverDir, 'simulator.js')).href);

const base = process.env.CAN_LAB_URL ?? 'http://127.0.0.1:8765';
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let rpcId = 0;

async function tool(name, args = {}) {
  const res = await fetch(`${base}/mcp`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ jsonrpc: '2.0', id: ++rpcId, method: 'tools/call', params: { name, arguments: args } }),
  });
  const { result } = await res.json();
  assert.equal(result.isError, false, result.content[0].text);
  return result.structuredContent ?? result.content[0].text;
}

let dev, bridge, stopVehicle;
const events = [];

before(async () => {
  await fetch(`${base}/api/reset`, { method: 'POST' });
  const sim = new SimUsbDevice();
  dev = await GsUsbDevice.open(sim);
  const ch = dev.channels[0];
  await ch.setBitrate(500000);
  await ch.start({ listenOnly: true });
  bridge = new CanLabBridge({ url: base.replace(/^http/, 'ws') + '/ws', onEvent: (e) => events.push(e) });
  bridge.attach(ch, { device: sim.productName });
  await bridge.connect();
  stopVehicle = startSimVehicle(sim, Frame);
  await sleep(1000);
});

after(async () => {
  stopVehicle?.();
  bridge?.close();
  await dev?.close();
});

test('driver frames reach the MCP summary with adapter timestamps', async () => {
  const s = await tool('get_bus_summary');
  const ids = Object.fromEntries(s.ids.map((i) => [i.id, i]));
  assert.equal(s.source.mode, 'listen_only');
  assert.match(s.source.device, /simulator/);
  assert.ok(s.source.hw_timestamp);
  assert.ok(ids['0x0C9'] && Math.abs(ids['0x0C9'].hz - 100) < 15, JSON.stringify(ids['0x0C9']));
  assert.ok(ids['0x1A0'] && ids['0x204'] && ids['0x2E4'] && ids['0x3D1']);
  assert.equal(bridge.dropped, 0);
});

test('wizard isolates the brake bit from driver traffic', async () => {
  await tool('capture_baseline', { duration_sec: 2 });
  const pending = tool('capture_action_diff', { action_name: 'brake_pedal', duration_sec: 2 });
  await sleep(400);
  simVehicle.brake = true;
  const d = await pending;
  simVehicle.brake = false;
  const top = d.changed_ids[0];
  assert.equal(top.id, '0x1A0');
  assert.deepEqual(top.candidates[0], { start_bit: 12, length: 1, kind: 'boolean', raw_before: 0, raw_after: 1, raw_min: 0, raw_max: 1 });
  assert.ok(events.some((e) => e.type === 'capture' && e.phase === 'action' && e.state === 'started' && e.label === 'brake_pedal'));
  const r = await tool('register_dbc_signal', { can_id: '0x1A0', name: 'BrakePedalPressed', start_bit: 12, length: 1, factor: 1, offset: 0 });
  assert.deepEqual(r.warnings, []);
  const dbc = await (await fetch(`${base}/api/dbc`)).text();
  assert.match(dbc, /SG_ BrakePedalPressed : 12\|1@1\+ \(1,0\) \[0\|1\]/);
});
