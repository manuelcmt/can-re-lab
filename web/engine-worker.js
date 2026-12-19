// The lab engine in a Web Worker: the Rust core (wasm, LabCore) receives the bus and runs every
// analysis tool off the main thread. Protocol:
//   {type:'frames', t (s, page clock), id, ch, len, data (64 B/frame)}   no reply
//   {type:'call', seq, tool, args}            -> {type:'result', seq, value | error}
//   {type:'rec_bytes', seq, name}             -> {type:'result', seq, value: Uint8Array}
//   {type:'load_rec', seq, bytes}             -> {type:'result', seq, value: info}
import init, { LabCore } from './pkg/can_captur_core.js';

const ready = init().then(() => new LabCore());
const queue = [];
let core = null;

ready.then((c) => {
  core = c;
  for (const m of queue.splice(0)) handle(m);
  postMessage({ type: 'ready', tools: JSON.parse(LabCore.tool_definitions()) });
}).catch((e) => postMessage({ type: 'fatal', error: String(e?.message ?? e) }));

function handle(m) {
  if (m.type === 'frames') {
    const t = new Float64Array(m.t.length);
    for (let i = 0; i < t.length; i++) t[i] = m.t[i] * 1e6;
    core.push_batch(t, m.id, m.ch, m.len, m.data);
    return;
  }
  let value;
  try {
    if (m.type === 'call') value = JSON.parse(core.call(m.tool, JSON.stringify(m.args ?? {})));
    else if (m.type === 'rec_bytes') value = core.recording_bytes(m.name);
    else if (m.type === 'load_rec') value = JSON.parse(core.load_recording(m.bytes));
    postMessage({ type: 'result', seq: m.seq, value });
  } catch (e) {
    postMessage({ type: 'result', seq: m.seq, error: String(e?.message ?? e) });
  }
}

onmessage = ({ data: m }) => {
  if (!core) queue.push(m);
  else handle(m);
};
