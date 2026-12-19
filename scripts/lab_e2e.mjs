#!/usr/bin/env node
// End-to-end check of the lab, entirely in the browser (headless Edge, no server): the page's
// simulated vehicle feeds the bus; a vehicle profile is created in the UI; the ID table and the
// heatmap fill; "Find a signal…" runs the steering wizard with the simulated driver following the
// virtual wheel; the leading scale card is chosen; the signal lands in the profile verified; a
// gauge is saved; after a reload the profile, its signal and the recording are still there.
// Screenshots go to --shots (a directory).
//   node scripts/lab_e2e.mjs --page http://127.0.0.1:8000/lab.html --shots /tmp/shots
import { spawn } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const arg = (k, d) => { const i = process.argv.indexOf(k); return i > 0 ? process.argv[i + 1] : d; };
const page = arg('--page', 'http://127.0.0.1:8000/lab.html');
const shots = arg('--shots', null);

const port = 9300 + Math.floor(Math.random() * 500);
const prof = mkdtempSync(join(tmpdir(), 'labe2e-'));
const proc = spawn(arg('--browser', 'microsoft-edge'), ['--headless=new', `--user-data-dir=${prof}`, `--remote-debugging-port=${port}`,
  '--enable-unsafe-webgpu', '--no-first-run', '--window-size=1500,1100', 'about:blank'], { stdio: 'ignore' });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const cleanup = () => { proc.kill(); try { rmSync(prof, { recursive: true, force: true }); } catch { /* */ } };
const fail = (m) => { console.log(`FAIL: ${m}`); cleanup(); process.exit(1); };

let targets;
for (let i = 0; i < 60 && !targets; i++) {
  try { targets = await (await fetch(`http://127.0.0.1:${port}/json`)).json(); } catch { await sleep(250); }
}
const ws = new WebSocket(targets.find((t) => t.type === 'page').webSocketDebuggerUrl);
await new Promise((r) => { ws.onopen = r; });
let seq = 0;
const pending = new Map();
const errors = [];
ws.onmessage = (m) => {
  const d = JSON.parse(m.data);
  pending.get(d.id)?.(d);
  if (d.method === 'Runtime.exceptionThrown') errors.push(d.params.exceptionDetails.exception?.description ?? d.params.exceptionDetails.text);
  if (d.method === 'Runtime.consoleAPICalled' && d.params.type === 'error') errors.push(d.params.args.map((a) => a.value ?? a.description).join(' '));
};
const cdp = (method, params = {}) => new Promise((r) => { const id = ++seq; pending.set(id, r); ws.send(JSON.stringify({ id, method, params })); });
const js = async (expr) => {
  const r = await cdp('Runtime.evaluate', { expression: expr, awaitPromise: true, returnByValue: true });
  if (r.result?.exceptionDetails) throw new Error(r.result.exceptionDetails.exception?.description ?? 'evaluate failed');
  return r.result?.result?.value;
};
const until = async (expr, ms, what) => {
  const t0 = Date.now();
  for (;;) {
    const v = await js(expr).catch(() => null);
    if (v) return v;
    if (Date.now() - t0 > ms) fail(`timeout waiting for ${what}`);
    await sleep(300);
  }
};
let shotN = 0;
const shot = async (name) => {
  if (!shots) return;
  mkdirSync(shots, { recursive: true });
  const r = await cdp('Page.captureScreenshot', { format: 'png', captureBeyondViewport: false });
  const f = join(shots, `${String(++shotN).padStart(2, '0')}-${name}.png`);
  writeFileSync(f, Buffer.from(r.result.data, 'base64'));
  console.log(`screenshot ${f}`);
};

await cdp('Runtime.enable');
await cdp('Emulation.setDeviceMetricsOverride', { width: 1500, height: 1100, deviceScaleFactor: 1, mobile: false });
await cdp('Page.navigate', { url: page });
await until(`document.getElementById('log')?.textContent.includes('lab engine ready')`, 20000, 'the lab engine');
await js(`window.labSimFollow = true; document.getElementById('liveUse').value = 'cpu'; document.getElementById('liveUse').dispatchEvent(new Event('change'))`);
await js(`document.getElementById('simulate').click()`);

// a vehicle profile, created in the UI
await js(`document.getElementById('profileNew').click()`);
await js(`(() => { const s = (id, v) => { document.getElementById(id).value = v; };
  s('pfName', 'Sim car'); s('pfMake', 'Lab'); s('pfModel', 'simulator'); s('pfYear', '2026'); s('pfFrom', 'empty');
  document.querySelector('#profileForm button[value=ok]').click(); })()`);
await until(`document.getElementById('profileSel').selectedOptions[0]?.textContent.startsWith('Sim car')`, 8000, 'the new profile');
console.log(`profile: ${await js(`document.getElementById('profileSel').selectedOptions[0].textContent`)} · ${await js(`document.getElementById('profileInfo').textContent`)}`);

// traffic: the ID table and the heatmap
await until(`document.querySelectorAll('#idTable tbody tr').length >= 5`, 15000, 'the ID table');
await js(`[...document.querySelectorAll('#idTable tbody tr')].find((r) => r.cells[0].textContent === '0x2E4').click()`);
await until(`document.getElementById('detailHead').textContent.startsWith('0x2E4') && document.querySelectorAll('#heat td.bit').length === 64`, 8000, 'the heatmap');
console.log(`IDs: ${await js(`[...document.querySelectorAll('#idTable tbody tr')].map((r) => r.cells[0].textContent + ' ' + r.cells[2].textContent + 'Hz ' + r.cells[5].textContent.trim()).join(' | ')`)}`);
console.log(`bus: ${await js(`document.getElementById('busStats').textContent`)}`);
await shot('traffic');

// "Find a signal in this ID…": steering; the simulated driver follows the virtual wheel
await js(`document.getElementById('findHere').click()`);
await js(`(() => { document.getElementById('wizControl').value = 'steering'; document.getElementById('wizName').value = 'SteeringAngle';
  document.querySelector('#wizForm button[value=ok]').click(); })()`);
await until(`document.getElementById('wizStatus').className === 'wiz-recording'`, 8000, 'the wizard to start recording');
await until(`!!document.querySelector('#refGuided .follow-head')`, 8000, 'the follow wheel');
await sleep(15000);
await shot('wizard-follow');
await until(`['wiz-choose', 'wiz-failed'].includes(document.getElementById('wizStatus').className)`, 150000, 'the analysis');
const st = await js(`document.getElementById('wizStatus').textContent`);
console.log(`wizard: ${st}`);
if (!st.startsWith('Found 0x2E4 0|16')) fail(`expected 0x2E4 0|16: ${st}`);
console.log(`cards: ${await js(`[...document.querySelectorAll('#scaleCards .scale-card .head')].map((h) => h.textContent).join(' | ')`)}`);
await js(`document.getElementById('scalePanel').scrollIntoView()`);
await shot('scale-cards');
await js(`document.querySelector('#scaleCards .scale-card button').click()`); // the leading reading
await until(`['wiz-done', 'wiz-failed'].includes(document.getElementById('wizStatus').className)`, 30000, 'the registration');
const done = await js(`document.getElementById('wizStatus').textContent`);
console.log(`wizard: ${done}`);
if (!/SteeringAngle added .* PASS/.test(done)) fail(done);
await js(`window.scrollTo(0, 0)`);
await until(`[...document.querySelectorAll('#detailSignals li')].some((l) => l.textContent.includes('SteeringAngle') && l.textContent.includes('PASS'))`, 8000, 'the signal in the detail pane');
console.log(`detail: ${await js(`document.getElementById('detailSignals').textContent`)}`);
await shot('signal-added');

// identified signals, then a saved gauge
await js(`document.querySelector('[data-view=signals]').click()`);
await until(`[...document.querySelectorAll('#signalTable tbody tr')].some((r) => r.textContent.includes('SteeringAngle') && r.textContent.includes('PASS'))`, 5000, 'the signals view');
console.log(`signals: ${await js(`[...document.querySelectorAll('#signalTable tbody tr')].map((r) => [...r.cells].slice(0, 6).map((c) => c.textContent.trim()).join(' · ')).join(' | ')`)}`);
await shot('signals');
await js(`[...document.querySelectorAll('#signalTable tbody tr')].find((r) => r.textContent.includes('SteeringAngle')).querySelector('button').click()`);
await until(`!!document.querySelector('[data-gauge="0x2E4/SteeringAngle"] .gval') && document.querySelector('[data-gauge="0x2E4/SteeringAngle"] .gval').textContent !== '–'`, 5000, 'the gauge');
console.log(`gauge: ${await js(`document.querySelector('[data-gauge="0x2E4/SteeringAngle"]').textContent`)}`);
await shot('gauges');

// everything stays in the browser: reload, and the profile, signal, gauge and recording are back
await cdp('Page.reload');
await until(`document.getElementById('log')?.textContent.includes('lab engine ready')`, 20000, 'the lab engine after reload');
const after = await js(`document.getElementById('log').textContent`);
console.log(`after reload: ${after.trim().split('\n').pop()}`);
if (!/1 recordings restored; vehicle profile: Sim car/.test(after)) fail('profile or recording not restored');
await js(`document.querySelector('[data-view=signals]').click()`);
await until(`[...document.querySelectorAll('#signalTable tbody tr')].some((r) => r.textContent.includes('SteeringAngle') && r.textContent.includes('PASS'))`, 8000, 'the signal after reload');
await js(`document.querySelector('[data-view=gauges]').click()`);
await until(`!!document.querySelector('[data-gauge="0x2E4/SteeringAngle"]')`, 5000, 'the gauge after reload');
const bridge = await js(`document.getElementById('bridgeStatus').textContent`);
if (bridge !== 'off') fail(`the page talked to a server: bridge ${bridge}`);
if (errors.length) fail(`page errors: ${errors.join(' | ')}`);
console.log('PASS');
cleanup();
process.exit(0);
