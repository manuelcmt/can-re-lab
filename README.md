# CAN Lab — edge-to-browser CAN reverse-engineering suite

```
candleLight / gs_usb adapter ──USB bulk──▶ browser (WebUSB driver) ──┬─▶ can_captur_core (Wasm) ─▶ UI
                                                                    └─▶ web/bridge.js ──ws://127.0.0.1:8765/ws──▶ can_mcp_server ──MCP──▶ LLM assistant
```

| Path | What |
|---|---|
| `crates/can_captur_core` | Engine shared by Wasm and native: `gs_host_frame` parsing (20/24-byte, HW timestamp wrap), per-ID metrics, 64-bit `BitStateMatrix` + classification, baseline/action diffing, DBC parse/decode/export. |
| `crates/can_mcp_server` | MCP server (stdio and Streamable HTTP at `/mcp`), WebSocket frame bridge at `/ws`, `/api/status`, `/api/dbc` download, optional simulated vehicle. |
| `web/bridge.js` | Forwards the WebUSB driver's raw bulk-IN transfers to the server. |
| `scripts/` | End-to-end checks (`e2e_sim.py`, `ws_bridge_test.py`). |

## Run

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

## Tools

| Tool | Purpose |
|---|---|
| `get_bus_summary(limit?, include_muted?)` | IDs, Hz, Δt, payload, entropy label, bus load, frame source |
| `get_bit_heatmap(can_id, history?)` | 8×8 class grid, per-bit change stats, baseline-noise flags, history, decoded values |
| `capture_baseline(duration_sec)` | Idle capture; every toggling bit becomes background noise |
| `capture_action_diff(action_name, duration_sec?=4, limit?=8)` | Ranked non-noise bit changes with before/after and signal candidates |
| `register_dbc_signal(can_id, name, start_bit, length, factor, offset, byte_order?, is_signed?, unit?, min?, max?, comment?, replace?, message_name?)` | Validated commit into the in-memory DBC |
| `decode_signals(can_id?)` | Physical values from the latest frames |
| `import_dbc(dbc_text)` / `export_dbc()` | DBC in/out |

Bits use DBC Intel numbering: `bit = byte * 8 + bit_in_byte` (LSB = 0). While a capture runs, connected bridges receive `{"type":"capture","phase":"baseline|action","state":"started|finished",...}` so the UI can show the prompt and a countdown.

## Bridge protocol (`/ws`)

1. Text hello (optional, first): `{"type":"hello","hw_timestamp":true,"bitrate":500000,"mode":"listen_only","device":"CANable 2.0"}` → `{"type":"ready"}`.
2. Binary messages: one or more concatenated `gs_host_frame`s, 24 bytes each with `hw_timestamp`, otherwise 20 (the server timestamps on arrival).

## Wasm build

```bash
wasm-pack build crates/can_captur_core --target web --out-dir ../../web/pkg -- --features wasm
```

Exposes `CanCore` (`push_gs_usb_frame`, `summary_json`, `heatmap_json`, `open_window`, `close_window_as_baseline`, `close_window_as_action`, `register_dbc_signal`, `import_dbc`, `export_dbc`, `set_muted`, `reset`).

## Test

```bash
cargo test
cargo run -p can_mcp_server -- --simulate & python3 scripts/e2e_sim.py
cargo run -p can_mcp_server & python3 scripts/ws_bridge_test.py   # needs `pip install websockets`
```

License: MIT
