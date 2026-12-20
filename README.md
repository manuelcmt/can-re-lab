# CAN Lab — CAN reverse engineering in the browser

```
candleLight / gs_usb adapter ──USB bulk──▶ browser (WebUSB driver)
   └─▶ lab engine: can_captur_core (Wasm, Web Worker) ── traffic views, recordings, field search, scales, verification, DBC
   └─▶ embedded assistant: a language model on the user's GPU (WebLLM, WebGPU) ── calls the engine's tools
   └─▶ (optional) web/bridge.js ──ws://127.0.0.1:8765/ws──▶ can_mcp_server ──MCP──▶ an external assistant
```

Everything happens in the page: the bus is analysed by the Rust core compiled to WebAssembly, vehicle profiles
(DBC + details + provenance + gauges) and recordings live in the browser (IndexedDB), and the assistant is a
small language model running on the user's GPU. The server is optional: only to let an external assistant (MCP)
work on the same bus.

| Path | What |
|---|---|
| `crates/can_captur_core` | The engine, native and Wasm: `gs_host_frame` parsing, per-ID metrics, 64-bit `BitStateMatrix` + classification, baseline/action diffing, DBC parse/decode/export. `re/`: recordings with a reference series, survey, correlation, bit search, scale fit, scale interpretations, verification (reference and landmarks), DBC checking, OBD2/ISO-TP. `lab.rs`: all of it behind one JSON tool interface (`Lab::call`); `wasm.rs`: `LabCore` for the browser. |
| `web/lab.html` | The lab: vehicle profile bar, adapter (WebUSB or the simulator), **Traffic** (ID table + heatmap + history), **Signals** (identified signals, verification, provenance), **Gauges** (saved per vehicle), **Find a signal…** (the wizard: follow wheel / pedal / slider, live ranking, scale cards), the **Assistant** panel. Settings: bit rate, listen-only, recordings, optional server mirror, log. |
| `web/engine.js`, `web/engine-worker.js` | The lab engine in a Web Worker (`LabCore`, from `web/pkg`, built by `scripts/build_wasm.sh`). |
| `web/store.js` | IndexedDB: vehicle profiles (`Profiles`: create empty / copy / from .dbc / from an exported profile, activate, save, provenance, gauges, export) and recordings. |
| `web/wizard.js` | "Find a signal" in the browser: record → correlate → bitsearch → propose_scales → the user's choice → register → verify → provenance. |
| `web/assistant.js`, `web/llm-worker.js` | The embedded assistant: Qwen3 (4B by default; 8B / 1.7B) through WebLLM on WebGPU, Qwen `<tool_call>` convention, tools = the engine (condensed for a small context) + UI actions (start the wizard, show an ID, save a gauge); comments on wizard runs. Numbers always come from the engine. |
| `web/vendor/` | **Not committed.** WebLLM (`scripts/fetch_vendor.sh`). The model weights are downloaded by the page on first use (Hugging Face) and cached by the browser. |
| `web/follow-ref.js`, `steps-ref.js`, `guided-ref.js` | Reference input: follow a virtual wheel / pedal (landmark holds), steps, guided pattern. |
| `web/live-rank-*.js` | Live ranking during a run: rolling buffer, field enumeration, behaviour matching (values, d/dt, d²/dt²), WebGPU or JS scorer in a worker. |
| `web/workspace.js` | The views: profiles, ID table, heatmap with signal overlays, identified signals, saved gauges, find-a-signal dialog. |
| `crates/can_mcp_server`, `web/bridge.js` | Optional: MCP server (stdio / Streamable HTTP `/mcp`) with its own engine, fed by the page over `/ws` ("Mirror to server"). |
| `web/car-sim.html`, `web/sim-vehicle.js` | Bench car simulator (second adapter) and the in-page simulated car. |
| `web/gsusb-web/` | **Not committed.** The gsusb-web WebUSB driver (`sdk/web` of gs_usb_user, GPL-2.0-only; this repo only uses its public API). |

## Quick start

Requirements:
- **Rust via rustup**, with the wasm target, plus wasm-pack. Install them with
  `rustup target add wasm32-unknown-unknown` and `cargo install wasm-pack`.
- **Node.js** with npm, used only to fetch WebLLM.
- **Python 3**, used only for the dev server.
- **A Chromium browser** (Chrome or Edge) for WebUSB and WebGPU.

```bash
git clone https://github.com/manuelcmt/can-re-lab && cd can-re-lab
scripts/build_wasm.sh        # the engine -> web/pkg
scripts/fetch_vendor.sh      # WebLLM -> web/vendor
cp -r /path/to/gs_usb_user/sdk/web web/gsusb-web   # the WebUSB driver + adapter simulator (see below)
scripts/serve.py             # web/ on http://127.0.0.1:8000 with no-cache headers
```

Open http://127.0.0.1:8000/lab.html. WebUSB and WebGPU only work on `localhost` or over https.

**The WebUSB driver is not in this repository.** `web/gsusb-web/` is the `sdk/web` folder of gs_usb_user, under
GPL-2.0-only, and that project is not published yet. The page imports it at start-up for both the real adapter and
the simulator, so the lab does not load without it.

`scripts/serve.py` sends `Cache-Control: no-cache`, so the browser always picks up a rebuilt engine or edited
modules. With another static server, press Ctrl+Shift+R after an update.

## Using the lab

1. **Vehicle profile.** Choose **New…** in the profile bar. A profile can start empty, as a copy of another profile,
   from a `.dbc` file (for example `bench.dbc`) or from an exported profile (`.canlab.json`).
   - **Details** edits the vehicle details or deletes the profile.
   - **Export .dbc** and **Export profile** download the profile.
2. **Adapter.** **Connect** opens a candleLight / gs_usb adapter through WebUSB; **Simulate** runs a simulated car
   instead. Set the bit rate and listen-only mode under *Settings* first.
3. **Traffic.** The ID table shows every ID's rate, DLC, payload and changing bits. Select an ID to see its 8×8 bit
   heatmap, with bits classed as counter/checksum, continuous, event or static, and the decoded profile signals laid
   over it.
4. **Find a signal…** This starts the wizard: pick the control (steering, accelerator or brake) and a signal name, then
   follow the virtual wheel or pedal on the real control. Hold each position until the next one shows, or press
   Space once you are there.
   - The live ranking shows the best-matching fields while you move.
   - Afterwards the engine runs correlate, then bitsearch, then propose_scales, and shows scale cards.
   - **Use this** registers the signal in the profile. The engine then verifies it against the run's landmarks
     (PASS or UNCONFIRMED) and stores its provenance: recording, method, verification result and seen range.
5. **Signals.** This view lists the identified signals with live values, verification and provenance. **Gauge** pins
   a signal and **Remove** deletes it from the profile.
6. **Gauges.** Saved per vehicle. The styles are dial, bar, trend and number. The scale comes from the range seen
   while finding the signal and while driving.
7. **Recordings.** The list under *Settings* keeps every wizard run. You can export a run as `.canrec`, import one
   or delete it. Analysing a recording again does not need the car.

## The assistant

The **Assistant** panel runs a language model on your own GPU: Qwen3 through
[WebLLM](https://github.com/mlc-ai/web-llm) on WebGPU. Nothing is sent to a server. The only network traffic is the
one-time download of the model weights from Hugging Face; the browser caches them.

- **What it does.** It answers questions about the bus, an ID or a signal. It does this by calling the engine's tools
  (bus overview, inspect an ID, survey, correlate, bitsearch, propose_scales, verify), so every number in its answers
  comes from the engine. It can also start the wizard, show an ID and pin a gauge, and it comments on each wizard run.
  Untick *comment on "Find a signal" runs* to turn the comments off.
- **Models.**

  | Model | Free GPU memory | Notes |
  |---|---|---|
  | Qwen3 4B | 3.5–4.5 GB | Default and recommended. |
  | Qwen3 8B | 6–7 GB | Best explanations, slower. |
  | Qwen3 1.7B | 2–2.7 GB | Usable, but gets details wrong more often. |
  | Qwen3 0.6B | 1.5–2 GB | Guidance only. |

  The first **Load** downloads about 2–5 GB. Later loads come from the browser cache. The page remembers the chosen
  model and loads it automatically next time.
- **Fitting the GPU.**
  - The page uses the 16-bit build (`q4f16`) when the GPU offers `shader-f16`, and the 32-bit build (`q4f32`)
    otherwise. The 32-bit build runs with a smaller context: 4096 tokens instead of 8192.
  - When the GPU runs out of memory, the page steps down to the next smaller model and says so in the panel.
  - Other GPU-heavy tabs (video, games, other models) use the same memory: close them to get the 4B model.
  - The page refuses the CPU emulator (SwiftShader), which would take minutes per answer.
- **Linux.** If `chrome://gpu` or `edge://gpu` does not show "WebGPU: Hardware accelerated", start the browser with
  `--enable-features=Vulkan --use-angle=vulkan`. Without these flags it can fall back to SwiftShader.

## Data

Everything is stored in the browser's IndexedDB, in the database `can-lab`:
- `profiles`: the DBC, vehicle details, signal provenance and gauges;
- `recordings`: CANREC1 bytes;
- `settings`: the active profile, among others.

Clearing the site data deletes all of it, so export your profiles (`.canlab.json`) and important recordings
(`.canrec`). Profiles kept by the optional server (`profiles/` and `recordings/` next to it) are separate. To bring
the server's signals into the browser, create a new profile from its `.dbc`.

## Browser engine tools

`Lab::call(tool, json_args)` in `crates/can_captur_core/src/lab.rs` (`LabCore.call` in the worker) is the single
interface that the page, the wizard and the assistant use:

| Group | Tools |
|---|---|
| Live bus | `bus_summary`, `heatmap`, `values`, `mute`, `reset` |
| Profile DBC | `load_dbc`, `export_dbc`, `layout`, `register_signal`, `remove_signal`, `rename_message` |
| Recordings | `start_recording`, `stop_recording`, `add_reference`, `list_recordings`, `delete_recording`, `window_open`, `window_close` |
| Analysis | `survey`, `correlate`, `bitsearch`, `fit`, `propose_scales`, `verify`, `check_dbc` |

`tool_definitions()` returns the JSON schemas of the analysis tools that the assistant can see. They mirror the MCP
tools below, which the optional server exposes with their original names.

## Tests

```bash
node scripts/lab_e2e.mjs [--shots dir]       # the whole flow in headless Edge, no server: profile, wizard, verify, gauge, reload
node scripts/assistant_e2e.mjs --cache <browser-profile-dir> [--model Qwen3-4B-q4f16_1-MLC] [--shots dir]   # the assistant on the real GPU
node scripts/gpu_check.mjs                   # live-ranking shader vs CPU scorer, on the real GPU
cargo test --lib --tests                     # engine + server unit and integration tests
(cd web && node --test test/live-rank.test.mjs)
```

The browser tests drive headless Edge (`--browser` for another Chromium) and need `scripts/serve.py` running, plus `web/pkg`, `web/vendor` and `web/gsusb-web`. Use a separate
`--cache` directory for `assistant_e2e.mjs` so the model is downloaded only once.

## The optional MCP server

```bash
cargo run --release -p can_mcp_server                 # real adapter via the browser bridge
cargo run --release -p can_mcp_server -- --simulate   # simulated 500 kbps car, drive it with POST /sim {"brake":true}
cargo run --release -p can_mcp_server -- --stdio      # also speak MCP on stdin/stdout
```

Options: `--listen 127.0.0.1:8765`, `--bitrate 500000`, `--allow-origin https://lab.example` (loopback origins are always allowed; others get 403 on `/ws` and `/mcp`).

### MCP host config (stdio)

```json
{ "mcpServers": { "can-lab": { "command": "/path/to/can_mcp_server", "args": ["--stdio"] } } }
```

An assistant embedded in the web UI can use Streamable HTTP instead: `POST http://127.0.0.1:8765/mcp` (JSON responses, no SSE).

## MCP server tools

| Tool | Purpose |
|---|---|
| `get_bus_summary(limit?, include_muted?)` | IDs, Hz, Δt, payload, entropy label, bus load, frame source |
| `get_bit_heatmap(can_id, history?)` | 8×8 class grid, per-bit change stats, baseline-noise flags, history, decoded values |
| `capture_baseline(duration_sec)` | Idle capture; every toggling bit becomes background noise |
| `capture_action_diff(action_name, duration_sec?=4, limit?=8)` | Ranked non-noise bit changes with before/after and signal candidates |
| `register_dbc_signal(can_id, name, start_bit, length, factor, offset, byte_order?, is_signed?, unit?, min?, max?, comment?, replace?, message_name?)` | Validated commit into the in-memory DBC |
| `decode_signals(can_id?)` | Physical values from the latest frames |
| `import_dbc(dbc_text \| candidate)` / `export_dbc()` | DBC in/out |

Reference-based reverse engineering (continuous signals; methodology in the MCP resource `canlab://docs/methodology`):

| Tool | Purpose |
|---|---|
| `start_recording(name, reference?, prompt?, unit?, min?, max?, states?)` / `stop_recording(name)` / `list_recordings()` / `delete_recording(name)` | Record all frames (full payload, per channel) plus a time-aligned reference; `reference` = `sweep` / `holds` / `events` shows the matching input in the lab page |
| `add_reference(kind, value?)` | Reference sample "now" (e.g. a value the user dictates); the page and `POST /api/reference` do the same |
| `obd2_read(pids?, vin?, uds?, duration_sec?, confirm_transmit)` | Read-only OBD2 (01/09) and UDS 22 requests through the adapter (normal mode, ISO-TP flow control); without `confirm_transmit` it only returns the plan |
| `reference_from_obd2(recording, pid)` / `reference_from_signal(recording, signal)` | Machine reference from OBD2 answers or a known DBC signal in the recording |
| `import_trace(name, path\|text, sidecar_path?\|sidecar_text?)` | webCAN/CANsub CSV or candump log, optional `epoch;kind;label;value` reference sidecar |
| `survey_bus(recording, baseline_recording?)` | Byte map (static / counter / checksum-like / signal), changing bits, delta vs baseline |
| `correlate_signal(recording, type?, exclude_ids?, max_lag_s?, ref_window_s?)` | Rank (ID, byte, width, order, sign) by lag-searched Spearman + R², or (ID, bit) by event lift |
| `bitsearch_signal(recording, can_id, lag_s?, min_len?, max_len?)` | Exhaustive start bit × length × order × sign with plausibility and parsimony |
| `fit_signal(recording, can_id, start_bit, length, ..., register?)` | Theil-Sen scale/offset, bias-gated OEM rounding, rest = 0 anchor, optional registration |
| `verify_signal(recording, signal)` | PASS / UNCONFIRMED (steady vs moving, wraps, slope/bias; holds; events) |
| `check_dbc(recording, dbc_text? \| candidate?, expect?)` | Does a ready-made DBC fit this bus (IDs, lengths, counters) and which signals are confirmed |
| `propose_scales(recording, can_id, start_bit, length, byte_order?, is_signed?, quantity?, unit?, name?, show?)` | Typical OEM factor/offset options with what every landmark would read, ranked for the quantity; `show` lets the user pick in the page |
| `get_user_picks(clear?)` | Fields the user marked with "This one" in the live ranking, each with a ready-made `confirm_chain` (stop_recording → bitsearch → fit/register → verify) |
| `lookup_vehicle_dbc(query, year?, download?)` | CSS Electronics vehicle DBC database (800+ cars; needs internet; files keep their own licenses) |

IDs accept a channel suffix (`0x1A0@1`); the same ID on two channels is two different messages.
The live heatmap covers the first 8 bytes of CAN-FD frames; recordings and the `re` analysis use up to 64 bytes, DBC registration/decoding stays within 8 bytes.

Bits use DBC Intel numbering: `bit = byte * 8 + bit_in_byte` (LSB = 0). While a capture runs, connected bridges receive `{"type":"capture","phase":"baseline|action","state":"started|finished",...}` so the UI can show the prompt and a countdown.

## Mirroring the bus to the server

The lab does not need the server. To let an external assistant work on the same bus, start `can_mcp_server`, open
*Settings → MCP server (optional)* in the lab and press **Mirror to server**. The page then streams frames and
references over `/ws`.

The bridge in your own app:

```js
import { GsUsbDevice } from './gsusb-web/gsusb.js';
import { CanLabBridge } from './bridge.js';

const dev = await GsUsbDevice.request();          // in a click handler
const ch = dev.channels[0];
await ch.setBitrate(500000);
await ch.start({ listenOnly: true });
const bridge = new CanLabBridge({ bitrate: 500000, mode: 'listen_only', onEvent: (e) => console.log(e) });
bridge.attach(ch, { device: dev.usb.productName });   // after start(), so it sees ch.hwTs
await bridge.connect();
```

The bridge uses the adapter's hardware timestamps when the channel has them, otherwise the browser clock at reception. CAN-FD frames with more than 8 data bytes are counted (`fd_frames_skipped`) but not analysed.

## Live ranking (sweep)

While a `start_recording(reference="sweep")` runs, the lab page keeps the last 30 s of frames and slider values and,
every ~250 ms, scores **every field of every ID** against the slider: start bit × length 4..24 × Intel/Motorola ×
signed/unsigned, best |Pearson r| over 31 lags in ±3 s, on a 20 Hz grid. Fields whose first or last bit never
changed are skipped (they score like a shorter field), which keeps the search exhaustive over distinct series.

- **GPU:** one WebGPU compute thread per field walks the grid once (shifts and masks out of packed `u32` payload words)
  and keeps the cross sums for all lags. float32, values normalised by 2^length and shifted by their first sample.
- **Fallback:** the same scoring in JavaScript (float64) where WebGPU is missing, with a smaller field budget
  (20k vs 400k; when capped, every ID keeps a fair share, byte-aligned fields first).
- **Exact re-check:** the best 50 fields are recomputed in float64 (lag, R², Spearman, least-squares scale/offset),
  widened to byte boundaries where that changes nothing, and overlapping fields of one ID collapse to the best.
- **Gauges:** the top 4 decode the latest frame of their ID at display rate with the provisional scale, next to the
  slider value. **This one** sends the field (`{"type":"pick",...}` on `/ws`) to the server, where the assistant
  reads it with `get_user_picks` and confirms it with bitsearch/fit/verify on the recording.
- **Simulator:** tick "slider drives throttle" to try it without a car (the throttle, then rpm and speed follow).

**Landmark steps** (`start_recording(reference="steps", visual, min, max, steps?)`, the mode for a real car): one
instruction at a time ("turn right to the lock", "a quarter turn left: spokes vertical", "release completely"); the user
presses Space (or ✓) when the control is there and holds it still for 2 s, then the next step shows. The confirmations
time-align the reference to what the user actually did: the server receives each hold as continuous values and the
unobserved move in between as a gap (`"value": null`), so correlate/bitsearch see no reaction-time drift; steps with a
value a person can actually read (`known: true`: centre 0, quarter/half turns, a readout) also become anchors, so
`fit_signal(..., ref_window_s=1.5)` calibrates on them and limits like "lock" stay ordinal. The recording stops by itself
after the last step. The live ranking meanwhile uses back-filled ramps for the moves.

**Follow mode** (`start_recording(reference="follow", visual="steering", steps=[...])`, the real-car mode): the user
centres the wheels and presses Ready, then follows a virtual steering wheel through the script; each position is held
4 s and only the settled part (after 1.5 s) is measured, as a landmark step, with gaps for the moves.

**Behaviour matching** (live ranking): every field is correlated with the reference's values, its moves (k-step first
difference, d/dt over 0.25 s) and their starts/stops (second difference). The differences are linear filters D, so
`sum (Dx)(Dy) = sum x (D^T Dy)`: the GPU correlates every field with 3 features x 31 lags in one matrix pass. Score
`sign(r) * sqrt(0.5 r0^2 + 0.35 r1^2 + 0.15 r2^2)` (a derivative term counts only when it agrees in sign). A field
that only shares the trend (a warming coolant temperature) no longer competes with one that moves when the control
moves. The table shows the combined score, R² and "moves r". `node scripts/gpu_check.mjs` checks the shader against
the CPU scorer.

**Landmark verification** (`verify_signal(..., landmarks=true)`): for follow/steps recordings with approximate
positions. Each landmark is read where the field settled during its hold (a late arrival only shortens the settled
part; a landmark that never settles is left out and reported). PASS needs: the same limit decoding the same every time
(2% of span), rest positions within ±10% (centring by eye), the script's order (Spearman >= 0.9), the script's side of
the rest state (one exception allowed). An anchor check that fails on such a recording points here.

**Recordings are saved** in `recordings/` (`--data-dir`, `--no-persist` to keep them in memory only), one `.canrec`
file each, written when a recording stops or changes and loaded at startup; `delete_recording` removes the file.

**Scale interpretations** (`propose_scales(recording, can_id, start_bit, length, ..., quantity?, show?)`): in a real car
only the rest states are exactly known, so instead of one fitted number (0.0833, offset -0.33) the assistant proposes
the typical OEM factors, the offset from the rest landmark, and what each landmark of the steps run would read (e.g.
"right lock +450 deg" at ×1 vs "+45 deg" at ×0.1), ranked by plausibility for the quantity (steering-wheel vs road-wheel
angle, pedal %, speed, rpm, brake pressure) and closeness to the fit. `show=true` puts them in the lab page as cards; the
user's **Use this** comes back in `get_user_picks` (kind `scale`) with a ready `register_dbc_signal` call.

**Guided reference** (`start_recording(reference="guided", visual="steering"|"pedal"|"bar", min, max, pattern?)`): instead of
a slider, the page animates the target (a steering wheel or a bar) through a pattern of ramps and holds, with the next move
and a scrolling timeline; the user follows it on the real control and the plan itself is the reference (the lag search
absorbs the reaction time). The recording stops by itself 3 s after the pattern ends. Find with a guided run, calibrate
the scale with a `holds` recording (exact known values).

Field completion: the live re-check and `bitsearch_signal` both complete the winner to whole bytes where the data allows
it (MSB-side bits that only repeat the sign bit or stay 0, LSB-side bits that improve the fit), so e.g. a ±45° steering
angle in an int16 is reported as 0|16 signed, not the 10 bits the data happened to use. Rolling counters are never part
of a live candidate.

Check WebGPU support in the browser at `edge://gpu` / `chrome://gpu` ("WebGPU: Hardware accelerated"). The page
shows which scorer runs; `web/test/live-rank-gpu.html` compares the shader with the CPU scorer and times both.

## Bridge protocol (`/ws`)

Text messages from the page besides the hello: `reference` (slider/tag/event/step samples; `"value": null` = gap), `bus_state`, `transmit_result`, `pick` (live ranking "This one"), `guided_done` (a guided/steps run ended: the server stops its recording).

1. Text hello (optional, first): `{"type":"hello","hw_timestamp":true,"timestamp_source":"adapter","bitrate":500000,"mode":"listen_only","device":"CANable 2.0"}` → `{"type":"ready"}`.
2. Binary messages: one or more concatenated `gs_host_frame`s: classic 20 bytes / CAN-FD 76 bytes, plus 4 with `hw_timestamp` (without it the server timestamps on arrival).

## Credits

The reference-based workflow (survey → correlate → bitsearch → fit → verify, check_dbc, the vehicle DBC lookup and the methodology notes) is ported from and adapted to this edge/browser architecture from CSS Electronics' [CAN bus reverse engineering skills](https://github.com/CSS-Electronics/can-bus-reverse-engineering-skills) (MIT License) and their article [CAN bus reverse engineering with AI](https://www.csselectronics.com/pages/can-bus-reverse-engineering-ai-llm-claude). Not ported: the dashboard-video OCR reference (heavy Python OCR models) and the PNG plots (the tools return data instead).

The embedded assistant runs on [WebLLM](https://github.com/mlc-ai/web-llm) (Apache-2.0; fetched, not committed) with the [Qwen3](https://huggingface.co/Qwen) models (Apache-2.0; downloaded by the browser).

## Wasm build

```bash
scripts/build_wasm.sh   # = wasm-pack build crates/can_captur_core --target web --release --out-dir ../../web/pkg -- --features wasm
```

Exposes `LabCore` (the lab: `push_batch`, `call(tool, json)`, `tool_definitions`, `recording_bytes`,
`load_recording`; tools in `crates/can_captur_core/src/lab.rs`) and the older `CanCore`. The system Rust of some
distributions has no `wasm32` standard library: the script uses the rustup toolchain in `~/.cargo/bin`.

## Server tests

```bash
cargo test --lib --tests
cargo run -p can_mcp_server -- --simulate & python3 scripts/e2e_sim.py
cargo run -p can_mcp_server & python3 scripts/ws_bridge_test.py   # needs `pip install websockets`
cargo run -p can_mcp_server & (cd web && npm test)                 # real driver + its simulator, Node 22+
cargo run -p can_mcp_server -- --simulate & python3 scripts/e2e_re.py [--online]   # reference-based pipeline (--online: vehicle DBC lookup)
(cd web && node --test test/live-rank.test.mjs)                       # live ranking, CPU scorer
# shader vs CPU scorer + timing: serve web/ and open /test/live-rank-gpu.html
cargo run --release -p can_mcp_server -- --listen 127.0.0.1:8766 & python3 -m http.server 8000 --bind 127.0.0.1 -d web &
node scripts/live_rank_e2e.mjs --server http://127.0.0.1:8766 [--scorer cpu] [--mode sweep|guided|steps]   # headless Chromium: gauges, "This one", confirm chain
```

The integration tests and `live_rank_e2e.mjs` start recordings and inject simulator traffic: run them against a fresh
server of their own, not the bench server with a real adapter (`live_rank_e2e.mjs` refuses a server that is in use).

License: MIT
