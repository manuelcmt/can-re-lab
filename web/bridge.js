// CAN Lab bridge: forwards raw gs_usb bulk-IN transfers from the WebUSB driver to can_mcp_server.
//
//   import { CanLabBridge } from './bridge.js';
//   const bridge = new CanLabBridge({ hwTimestamp: true, bitrate: 500000, mode: 'listen_only', device: dev.productName,
//                                     onEvent: (ev) => console.log(ev) });   // capture prompts, DBC updates
//   bridge.connect();
//   // inside the driver's read loop:
//   const r = await dev.transferIn(endpointIn, 24 * 32);
//   if (r.status === 'ok') bridge.push(r.data);
//
// Pushes are coalesced and flushed every `flushMs` so ~2000+ frames/s cost a few dozen WS messages/s.

export class CanLabBridge {
  constructor({
    url = 'ws://127.0.0.1:8765/ws',
    hwTimestamp = true,
    bitrate = 500000,
    mode = 'listen_only',
    device = '',
    flushMs = 10,
    maxBufferedBytes = 4 << 20,
    onEvent = () => {},
    onStatus = () => {},
  } = {}) {
    Object.assign(this, { url, hwTimestamp, bitrate, mode, device, flushMs, maxBufferedBytes, onEvent, onStatus });
    this.frameSize = hwTimestamp ? 24 : 20;
    this.chunks = [];
    this.pending = 0;
    this.dropped = 0;
    this.ws = null;
    this.timer = null;
    this.closed = false;
    this.retryMs = 500;
  }

  connect() {
    this.closed = false;
    return new Promise((resolve) => {
      const ws = new WebSocket(this.url);
      ws.binaryType = 'arraybuffer';
      ws.onopen = () => {
        this.retryMs = 500;
        ws.send(JSON.stringify({
          type: 'hello', hw_timestamp: this.hwTimestamp, bitrate: this.bitrate, mode: this.mode, device: this.device,
        }));
        this.onStatus('connected');
        resolve();
      };
      ws.onmessage = (m) => {
        if (typeof m.data === 'string') {
          try { this.onEvent(JSON.parse(m.data)); } catch { /* ignore */ }
        }
      };
      ws.onclose = () => {
        this.onStatus('disconnected');
        if (!this.closed) setTimeout(() => this.connect(), (this.retryMs = Math.min(this.retryMs * 2, 8000)));
      };
      this.ws = ws;
    });
  }

  /** Queues one bulk-IN transfer (one or more gs_host_frames). Accepts ArrayBuffer, DataView or TypedArray. */
  push(data) {
    const bytes = data instanceof ArrayBuffer
      ? new Uint8Array(data)
      : new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    const whole = bytes.byteLength - (bytes.byteLength % this.frameSize);
    if (whole === 0) return;
    this.chunks.push(bytes.slice(0, whole));
    this.pending += whole;
    if (this.pending >= 16384) this.flush();
    else if (!this.timer) this.timer = setTimeout(() => this.flush(), this.flushMs);
  }

  flush() {
    clearTimeout(this.timer);
    this.timer = null;
    if (!this.pending) return;
    const ws = this.ws;
    if (!ws || ws.readyState !== WebSocket.OPEN || ws.bufferedAmount > this.maxBufferedBytes) {
      this.dropped += this.pending / this.frameSize;
    } else {
      const out = new Uint8Array(this.pending);
      let o = 0;
      for (const c of this.chunks) { out.set(c, o); o += c.byteLength; }
      ws.send(out);
    }
    this.chunks = [];
    this.pending = 0;
  }

  close() {
    this.closed = true;
    this.flush();
    this.ws?.close();
  }
}
