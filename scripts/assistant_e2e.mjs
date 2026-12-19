#!/usr/bin/env node
// The embedded assistant, end to end in headless Edge on the local GPU (no server): loads the
// model (WebLLM; the first run downloads it into --cache, a browser profile kept between runs),
// asks about the simulated bus (the model must call its tools), then asks it to find the steering
// angle: it must start the wizard; the simulated driver follows the wheel; the assistant comments
// on the scale options; the leading card is chosen; the assistant comments on the result.
//   node scripts/assistant_e2e.mjs --cache /path/to/browser-profile [--model Qwen3-4B-q4f16_1-MLC] [--shots dir]
import { spawn } from 'node:child_process';
import { mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const arg = (k, d) => { const i = process.argv.indexOf(k); return i > 0 ? process.argv[i + 1] : d; };
const page = arg('--page', 'http://127.0.0.1:8000/lab.html');
const cache = arg('--cache', null);
const model = arg('--model', 'Qwen3-4B-q4f16_1-MLC');
const shots = arg('--shots', null);
if (!cache) { console.error('--cache <dir> is required (the browser profile that keeps the downloaded model)'); process.exit(2); }
mkdirSync(cache, { recursive: true });

const port = 9300 + Math.floor(Math.random() * 500);
const proc = spawn(arg('--browser', 'microsoft-edge'), ['--headless=new', `--user-data-dir=${cache}`, `--remote-debugging-port=${port}`,
  '--enable-unsafe-webgpu', '--enable-features=Vulkan', '--use-angle=vulkan', '--no-first-run', '--window-size=1500,1100', 'about:blank'], { stdio: 'ignore' });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const cleanup = () => proc.kill();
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
  if (d.method === 'Runtime.consoleAPICalled' && ['error', 'warning'].includes(d.params.type)) console.log(`  console.${d.params.type}: ${d.params.args.map((a) => a.value ?? a.description ?? JSON.stringify(a.preview ?? a)).join(' ').slice(0, 800)}`);
  if (d.method === 'Runtime.exceptionThrown') errors.push(d.params.exceptionDetails.exception?.description ?? d.params.exceptionDetails.text);
};
const cdp = (method, params = {}) => new Promise((r) => { const id = ++seq; pending.set(id, r); ws.send(JSON.stringify({ id, method, params })); });
const js = async (expr) => {
  const r = await cdp('Runtime.evaluate', { expression: expr, awaitPromise: true, returnByValue: true });
  if (r.result?.exceptionDetails) throw new Error(r.result.exceptionDetails.exception?.description ?? 'evaluate failed');
  return r.result?.result?.value;
};
const until = async (expr, ms, what, every) => {
  const t0 = Date.now();
  for (;;) {
    const v = await js(expr).catch(() => null);
    if (v) return v;
    if (Date.now() - t0 > ms) fail(`timeout waiting for ${what}`);
    if (every) await every();
    await sleep(500);
  }
};
let shotN = 0;
const shot = async (name) => {
  if (!shots) return;
  mkdirSync(shots, { recursive: true });
  const r = await cdp('Page.captureScreenshot', { format: 'png' });
  const f = join(shots, `${String(++shotN).padStart(2, '0')}-${name}.png`);
  writeFileSync(f, Buffer.from(r.result.data, 'base64'));
  console.log(`screenshot ${f}`);
};
const chat = () => js(`[...document.querySelectorAll('#chat .msg')].map((m) => m.className.replace('msg ', '') + ': ' + (m.classList.contains('tool') ? m.querySelector('summary').textContent : m.textContent)).join('\\n')`);
let shown = 0;
const printChat = async () => {
  const lines = (await chat()).split('\n');
  for (const l of lines.slice(shown)) console.log(`  | ${l.slice(0, 600)}`);
  shown = lines.length;
};
const idle = `!document.getElementById('assistant').hasAttribute('data-busy')`;

await cdp('Runtime.enable');
await cdp('Network.enable');
await cdp('Network.setCacheDisabled', { cacheDisabled: true }); // fresh page code; the model stays in Cache Storage
await cdp('Emulation.setDeviceMetricsOverride', { width: 1500, height: 1100, deviceScaleFactor: 1, mobile: false });
await cdp('Page.navigate', { url: page });
await until(`document.getElementById('log')?.textContent.includes('lab engine ready')`, 20000, 'the lab engine');
console.log(`GPU: ${await js(`(async () => { const a = await navigator.gpu?.requestAdapter(); return a ? JSON.stringify(a.info ?? {}) : 'none'; })()`)}`);
await js(`window.labSimFollow = true; document.getElementById('liveUse').value = 'cpu'; document.getElementById('liveUse').dispatchEvent(new Event('change'))`);
await js(`document.getElementById('simulate').click()`);
await js(`document.getElementById('profileNew').click()`);
await js(`(() => { document.getElementById('pfName').value = 'Assistant test car'; document.getElementById('pfFrom').value = 'empty'; document.querySelector('#profileForm button[value=ok]').click(); })()`);
await until(`document.querySelectorAll('#idTable tbody tr').length >= 5`, 15000, 'the bus');

// the model
const t0 = Date.now();
await js(`document.getElementById('aiModel').value = ${JSON.stringify(model)}; document.getElementById('aiLoad').click()`);
let lastStatus = '';
await until(`document.getElementById('aiStatus').textContent.startsWith('ready') || document.getElementById('aiStatus').textContent.startsWith('could not')`, 40 * 60000, 'the model', async () => {
  const s = await js(`document.getElementById('aiStatus').textContent`);
  if (s !== lastStatus && (Date.now() % 15000 < 600 || !lastStatus)) { console.log(`  model: ${s.slice(0, 160)}`); }
  lastStatus = s;
});
const status = await js(`document.getElementById('aiStatus').textContent`);
console.log(`model: ${status} (${((Date.now() - t0) / 1000).toFixed(0)} s)`);
if (!status.startsWith('ready')) fail(status);
await printChat();

// 1. explain the bus: it must use its tools
const ask = async (text, ms = 300000) => {
  console.log(`> ${text}`);
  const t = Date.now();
  await js(`document.getElementById('aiInput').value = ${JSON.stringify(text)}; document.getElementById('aiForm').requestSubmit()`);
  await sleep(1500);
  await until(idle, ms, 'the reply');
  await printChat();
  console.log(`  (${((Date.now() - t) / 1000).toFixed(1)} s)`);
};
await ask('What is on the bus right now? Which IDs look like counters and which carry continuous values?');
const used = await js(`[...document.querySelectorAll('#chat .msg.tool summary')].map((s) => s.textContent).join(' ')`);
if (!/bus_overview|inspect_id/.test(used)) fail(`the assistant did not look at the bus (tools: ${used || 'none'})`);
await shot('bus-explained');

// 2. find the steering angle: it must start the wizard
await ask('Help me find the steering angle signal. Name it SteeringAngle and start the guided run now.');
if (!(await js(`document.getElementById('wizStatus').className === 'wiz-recording'`))) {
  await ask('Yes, start it now.');
}
await until(`['wiz-recording', 'wiz-analysing', 'wiz-choose'].includes(document.getElementById('wizStatus').className)`, 10000, 'the assistant to start the wizard');
console.log(`wizard: ${await js(`document.getElementById('wizStatus').textContent`)}`);
await until(`['wiz-choose', 'wiz-failed'].includes(document.getElementById('wizStatus').className)`, 180000, 'the analysis');
console.log(`wizard: ${await js(`document.getElementById('wizStatus').textContent`)}`);
await sleep(1500);
await until(`document.querySelectorAll('#chat .msg.event').length >= 1`, 20000, 'the run event');
await sleep(1000);
await until(idle, 300000, 'the comment on the options');
await printChat();
await shot('options-explained');
await js(`document.querySelector('#scaleCards .scale-card button').click()`);
await until(`['wiz-done', 'wiz-failed'].includes(document.getElementById('wizStatus').className)`, 30000, 'the registration');
console.log(`wizard: ${await js(`document.getElementById('wizStatus').textContent`)}`);
await sleep(1500);
await until(`document.querySelectorAll('#chat .msg.event').length >= 2`, 20000, 'the result event');
await sleep(1000);
await until(idle, 300000, 'the comment on the result');
await printChat();
await shot('result-explained');
const events = await js(`document.querySelectorAll('#chat .msg.event').length`);
if (events < 2) fail(`the assistant did not comment on the wizard (${events} events)`);
const replies = await js(`[...document.querySelectorAll('#chat .msg')].filter((m) => m.previousElementSibling?.classList.contains('event') && m.classList.contains('assistant') && m.textContent.trim().length > 20).length`);
if (replies < 2) fail(`the assistant's comments on the run are missing or empty (${replies})`);
const answered = await js(`[...document.querySelectorAll('#chat .msg.assistant')].filter((m) => m.textContent.trim().length > 40).length`);
if (answered < 4) fail(`too few answers in words (${answered})`);
if (errors.length) fail(`page errors: ${errors.join(' | ')}`);
console.log('PASS');
cleanup();
process.exit(0);
