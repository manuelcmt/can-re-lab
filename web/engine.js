// Main-thread handle on the lab engine (engine-worker.js): call(tool, args) -> Promise.
// The tools are those of crates/can_captur_core/src/lab.rs.

export class LabEngine {
  constructor() {
    this.worker = new Worker(new URL('./engine-worker.js', import.meta.url), { type: 'module' });
    this.seq = 0;
    this.pending = new Map();
    this.tools = [];
    this.ready = new Promise((resolve, reject) => {
      this.worker.onmessage = ({ data: m }) => {
        if (m.type === 'ready') { this.tools = m.tools; resolve(); }
        else if (m.type === 'fatal') reject(new Error(`engine: ${m.error}`));
        else if (m.type === 'result') {
          const p = this.pending.get(m.seq);
          this.pending.delete(m.seq);
          if (m.error !== undefined) p?.reject(new Error(m.error));
          else p?.resolve(m.value);
        }
      };
    });
  }

  #rpc(msg, transfer) {
    const seq = ++this.seq;
    return new Promise((resolve, reject) => {
      this.pending.set(seq, { resolve, reject });
      this.worker.postMessage({ ...msg, seq }, transfer ?? []);
    });
  }

  call(tool, args = {}) { return this.#rpc({ type: 'call', tool, args }); }

  /** Frames batch (copied arrays; the caller keeps its own). */
  push(batch) {
    this.worker.postMessage({ type: 'frames', ...batch }, [batch.t.buffer, batch.id.buffer, batch.ch.buffer, batch.len.buffer, batch.data.buffer]);
  }

  recordingBytes(name) { return this.#rpc({ type: 'rec_bytes', name }); }
  loadRecording(bytes) { return this.#rpc({ type: 'load_rec', bytes }); }
}
