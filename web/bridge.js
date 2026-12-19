// CAN Lab bridge: streams frames from the gsusb-web WebUSB driver to can_mcp_server over
// ws://127.0.0.1:8765/ws, and relays server events (capture prompts, DBC updates) back to the page.
//
//   import { GsUsbDevice } from './gsusb-web/gsusb.js';
//   import { CanLabBridge } from './bridge.js';
//
//   const dev = await GsUsbDevice.request();
//   const ch = dev.channels[0];
//   await ch.setBitrate(500000);
//   await ch.start({ listenOnly: true });
//   const bridge = new CanLabBridge({ bitrate: 500000, mode: 'listen_only', onEvent: console.log });
//   bridge.attach(ch, { device: dev.usb.productName });   // after start(): reads ch.hwTs
//   await bridge.connect();
//
// attach() registers a driver detector, so the app can keep using recv() and its own detectors.
// The bridge also executes server `transmit` requests (OBD2/UDS reads, only in normal mode),
// sends reference samples (sendReference) on the bus clock, and reports the controller state.
// Frames are re-encoded as gs_host_frames (always with a timestamp: the adapter's when HW
// timestamps are on, otherwise the browser's) and coalesced every `flushMs`.
// The driver is duck-typed (any channel with addDetector/removeDetector), so this file has no
// import dependency on it.

const HDR = 12;
const EFF_FLAG = 0x80000000;
const FRAME_FD = 0x01;
const FRAME_BRS = 0x02;
const FRAME_ESI = 0x04;
const WIRE_FD = 1 << 1;
const WIRE_BRS = 1 << 2;
const WIRE_ESI = 1 << 3;
const ECHO_ID_RX = 0xffffffff;
const FD_LENS = [0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 16, 20, 24, 32, 48, 64];

/** Encodes a gsusb-web Frame as a gs_host_frame with a trailing 32-bit timestamp. */
export function encodeHostFrame(frame, timestampUs, channel = 0) {
  const fd = (frame.flags & FRAME_FD) !== 0;
  const dataArea = fd ? 64 : 8;
  const buf = new Uint8Array(HDR + dataArea + 4);
  const dv = new DataView(buf.buffer);
  const len = Math.min(frame.data.length, dataArea);
  dv.setUint32(0, ECHO_ID_RX, true);
  dv.setUint32(4, frame.canId >>> 0, true);
  buf[8] = fd ? FD_LENS.findIndex((l) => l >= len) : len;
  buf[9] = channel;
  buf[10] = (fd ? WIRE_FD : 0) | (frame.flags & FRAME_BRS ? WIRE_BRS : 0) | (frame.flags & FRAME_ESI ? WIRE_ESI : 0);
  buf.set(frame.data.subarray(0, len), HDR);
  dv.setUint32(HDR + dataArea, timestampUs >>> 0, true);
  return buf;
}

export class CanLabBridge {
  constructor({
    url = 'ws://127.0.0.1:8765/ws',
    bitrate = 500000,
    mode = 'listen_only',
    device = '',
    flushMs = 10,
    maxBufferedBytes = 4 << 20,
    onEvent = () => {},
    onStatus = () => {},
    onBusState = () => {},
    busStateMs = 1000,
  } = {}) {
    Object.assign(this, { url, bitrate, mode, device, flushMs, maxBufferedBytes, onEvent, onStatus, onBusState, busStateMs });
    this.busOffsetUs = null; // min(browser clock - adapter clock), to stamp references on the bus clock
    this.stateTimer = null;
    this.timestampSource = 'browser';
    this.chunks = [];
    this.pending = 0;
    this.sent = 0;
    this.dropped = 0;
    this.ws = null;
    this.timer = null;
    this.closed = false;
    this.retryMs = 500;
    this.attached = null;
    this.t0 = performance.now();
  }

  /** Streams every frame received on a started gsusb-web channel. Returns a detach function. */
  attach(channel, { device } = {}) {
    this.detach();
    if (device) this.device = device;
    const hwTs = Boolean(channel.hwTs);
    this.timestampSource = hwTs ? 'adapter' : 'browser';
    this.busOffsetUs = null;
    const detector = {
      matches: () => true,
      onDetect: (frame) => {
        if (hwTs) {
          const d = this.#browserTs() - frame.timestampUs;
          if (this.busOffsetUs === null || d < this.busOffsetUs) this.busOffsetUs = d;
        }
        this.pushFrame(frame, hwTs ? frame.timestampUs : this.#browserTs(), channel.index ?? 0);
      },
    };
    channel.addDetector(detector);
    this.attached = { channel, detector };
    this.#hello();
    if (typeof channel.getState === 'function' && (channel.feature ?? 0) & (1 << 13)) {
      this.stateTimer = setInterval(async () => {
        try {
          const st = await channel.getState();
          const msg = { type: 'bus_state', state: st.name, rxerr: st.rxerr, txerr: st.txerr };
          this.onBusState(msg);
          if (this.ws?.readyState === WebSocket.OPEN) this.ws.send(JSON.stringify(msg));
        } catch {
          /* channel stopped or device gone */
        }
      }, this.busStateMs);
    }
    return () => this.detach();
  }

  /** Sends a reference sample (kind: 'value' | 'anchor' | 'event') stamped now on the bus clock. */
  sendReference(kind, value, label) {
    return this.sendReferenceAt(kind, value, performance.now(), label);
  }

  /** Same, stamped at an earlier page time `atMs` (performance.now() units), e.g. a movement the
   * user only confirmed afterwards. The server keeps reference samples sorted by time. */
  sendReferenceAt(kind, value, atMs, label) {
    if (this.ws?.readyState !== WebSocket.OPEN) return false;
    const at = Math.round((atMs - this.t0) * 1000) >>> 0;
    const tBus = this.timestampSource === 'adapter' && this.busOffsetUs !== null ? at - this.busOffsetUs : at;
    this.ws.send(JSON.stringify({ type: 'reference', kind, value, label, t_bus_us: tBus >>> 0 }));
    return true;
  }

  /** Sends a field the user picked in the live ranking ("This one") to the server, which queues it
   * for the assistant (MCP get_user_picks). `pick`: {recording, can_id, start_bit, length,
   * byte_order, is_signed, lag_s, factor, offset, r2, spearman, unit?, name?, backend?}. */
  sendPick(pick) {
    if (this.ws?.readyState !== WebSocket.OPEN) return false;
    this.ws.send(JSON.stringify({ ...pick, type: 'pick' }));
    return true;
  }

  /** Tells the server a guided reference pattern finished: it stops that recording. */
  sendGuidedDone(recording) {
    if (this.ws?.readyState !== WebSocket.OPEN) return false;
    this.ws.send(JSON.stringify({ type: 'guided_done', recording }));
    return true;
  }

  detach() {
    clearInterval(this.stateTimer);
    this.stateTimer = null;
    if (!this.attached) return;
    this.attached.channel.removeDetector(this.attached.detector);
    this.attached = null;
    this.flush();
  }

  connect() {
    this.closed = false;
    return new Promise((resolve) => {
      const ws = new WebSocket(this.url);
      ws.binaryType = 'arraybuffer';
      ws.onopen = () => {
        this.retryMs = 500;
        this.#hello();
        this.onStatus('connected');
        resolve();
      };
      ws.onmessage = (m) => {
        if (typeof m.data !== 'string') return;
        let ev;
        try {
          ev = JSON.parse(m.data);
        } catch {
          return;
        }
        if (ev.type === 'transmit') this.#transmit(ev.frames ?? []);
        this.onEvent(ev);
      };
      ws.onerror = () => {};
      ws.onclose = () => {
        this.onStatus('disconnected');
        if (this.ws === ws) this.ws = null;
        if (!this.closed) setTimeout(() => this.connect(), (this.retryMs = Math.min(this.retryMs * 2, 8000)));
        resolve();
      };
      this.ws = ws;
    });
  }

  /** Queues one decoded driver Frame. */
  pushFrame(frame, timestampUs = this.#browserTs(), channel = 0) {
    this.#queue(encodeHostFrame(frame, timestampUs, channel));
  }

  /** Queues raw gs_host_frame bytes that already carry a 32-bit timestamp (e.g. bulk-IN transfers
   * from a driver started with HW timestamps). */
  pushRaw(data) {
    const bytes = data instanceof ArrayBuffer ? new Uint8Array(data) : new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    this.#queue(bytes.slice());
  }

  flush() {
    clearTimeout(this.timer);
    this.timer = null;
    if (!this.pending) return;
    const ws = this.ws;
    const frames = this.chunks.length;
    if (!ws || ws.readyState !== WebSocket.OPEN || ws.bufferedAmount > this.maxBufferedBytes) {
      this.dropped += frames;
    } else {
      const out = new Uint8Array(this.pending);
      let o = 0;
      for (const c of this.chunks) {
        out.set(c, o);
        o += c.byteLength;
      }
      ws.send(out);
      this.sent += frames;
    }
    this.chunks = [];
    this.pending = 0;
  }

  close() {
    this.closed = true;
    this.detach();
    this.ws?.close();
  }

  #queue(bytes) {
    this.chunks.push(bytes);
    this.pending += bytes.byteLength;
    if (this.pending >= 16384) this.flush();
    else if (!this.timer) this.timer = setTimeout(() => this.flush(), this.flushMs);
  }

  async #transmit(frames) {
    const reply = (error) => this.ws?.readyState === WebSocket.OPEN &&
      this.ws.send(JSON.stringify({ type: 'transmit_result', ok: !error, error }));
    if (!this.attached) return reply('no adapter channel attached');
    if (this.mode !== 'normal') return reply(`adapter is in ${this.mode} mode; transmitting needs normal mode`);
    try {
      for (const f of frames) {
        const id = parseInt(String(f.id).replace(/^0x/i, ''), 16);
        const data = Uint8Array.from((f.data ?? '').match(/../g) ?? [], (h) => parseInt(h, 16));
        // duck-typed gsusb-web Frame
        await this.attached.channel.send({
          canId: (f.ext ? (id & 0x1fffffff) | EFF_FLAG : id & 0x7ff) >>> 0,
          data, flags: 0, isFd: false, isBrs: false, isEsi: false,
        });
      }
      reply(null);
    } catch (e) {
      reply(String(e?.message ?? e));
    }
  }

  #browserTs() {
    return Math.round((performance.now() - this.t0) * 1000) >>> 0;
  }

  #hello() {
    if (this.ws?.readyState !== WebSocket.OPEN) return;
    this.ws.send(JSON.stringify({
      type: 'hello',
      hw_timestamp: true,
      timestamp_source: this.timestampSource,
      bitrate: this.bitrate,
      mode: this.mode,
      device: this.device,
    }));
  }
}

export { EFF_FLAG };
