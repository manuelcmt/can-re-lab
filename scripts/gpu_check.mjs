#!/usr/bin/env node
// Opens web/test/live-rank-gpu.html in headless Edge (WebGPU on SwiftShader) and prints its result:
// the shader against the float64 CPU scorer, plus timings. Needs the web server on :8000.
//   node scripts/gpu_check.mjs [--page http://127.0.0.1:8000/test/live-rank-gpu.html] [--browser microsoft-edge]
import { spawn } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const arg = (k, d) => { const i = process.argv.indexOf(k); return i > 0 ? process.argv[i + 1] : d; };
const page = arg('--page', 'http://127.0.0.1:8000/test/live-rank-gpu.html');
const port = 9300 + Math.floor(Math.random() * 500);
const prof = mkdtempSync(join(tmpdir(), 'gpucheck-'));
const proc = spawn(arg('--browser', 'microsoft-edge'), ['--headless=new', `--user-data-dir=${prof}`, `--remote-debugging-port=${port}`,
  '--enable-unsafe-webgpu', '--enable-features=Vulkan', '--use-angle=vulkan', '--no-first-run', 'about:blank'], { stdio: 'ignore' });
const cleanup = () => { proc.kill(); try { rmSync(prof, { recursive: true, force: true }); } catch { /* */ } };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

let targets;
for (let i = 0; i < 60 && !targets; i++) {
  try { targets = await (await fetch(`http://127.0.0.1:${port}/json`)).json(); } catch { await sleep(250); }
}
const ws = new WebSocket(targets.find((t) => t.type === 'page').webSocketDebuggerUrl);
await new Promise((r) => { ws.onopen = r; });
let seq = 0;
const pending = new Map();
ws.onmessage = (m) => { const d = JSON.parse(m.data); pending.get(d.id)?.(d); };
const cdp = (method, params = {}) => new Promise((r) => { const id = ++seq; pending.set(id, r); ws.send(JSON.stringify({ id, method, params })); });
await cdp('Runtime.enable');
const errs = [];
ws.addEventListener('message', (m) => {
  const d = JSON.parse(m.data);
  if (d.method === 'Runtime.consoleAPICalled' && ['error', 'warning'].includes(d.params.type)) errs.push(d.params.args.map((a) => a.value ?? a.description).join(' '));
  if (d.method === 'Runtime.exceptionThrown') errs.push(d.params.exceptionDetails.exception?.description ?? d.params.exceptionDetails.text);
});
process.on('exit', () => { if (errs.length) console.log('page errors:\n  ' + errs.slice(0, 10).join('\n  ')); });
await cdp('Page.navigate', { url: page });
for (let i = 0; i < 120; i++) {
  const r = await cdp('Runtime.evaluate', { expression: 'document.title', returnByValue: true });
  const t = r.result?.result?.value ?? '';
  if (t.startsWith('RESULT ')) {
    const log = await cdp('Runtime.evaluate', { expression: "document.getElementById('out')?.textContent ?? ''", returnByValue: true });
    console.log(log.result.result.value);
    const res = JSON.parse(t.slice(7));
    cleanup();
    process.exit(res.ok ? 0 : 1);
  }
  await sleep(500);
}
const log = await cdp('Runtime.evaluate', { expression: "document.getElementById('out')?.textContent ?? ''", returnByValue: true });
console.log(log.result?.result?.value ?? '');
console.log('FAIL: no result in 60 s');
cleanup();
process.exit(1);
