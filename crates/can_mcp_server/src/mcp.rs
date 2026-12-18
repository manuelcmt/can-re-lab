//! JSON-RPC 2.0 / MCP dispatch shared by the stdio and Streamable HTTP transports.

use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::state::AppState;
use crate::tools::{self, ToolOutput};

pub const SUPPORTED_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

const METHODOLOGY: &str = include_str!("../resources/methodology.md");

const INSTRUCTIONS: &str = "CAN bus reverse-engineering assistant. Frames arrive live from a candleLight/gs_usb adapter via the browser. \
Read the resource canlab://docs/methodology before a reverse-engineering session. \
Discrete signals (switches, pedals, doors) - Live Reverse Engineering Wizard: (1) ask the user to leave the vehicle idle and untouched, call capture_baseline(5); \
(2) tell the user exactly which physical action to perform and to keep doing it for the capture window, then call capture_action_diff(action_name); \
(3) inspect the highest-scoring changed IDs (use get_bit_heatmap if unclear), propose a signal name, bit range, factor/offset and type, and confirm with the user; \
(4) call register_dbc_signal; repeat for other actions; (5) export_dbc or tell the user to download /api/dbc. \
Continuous signals (speed, rpm, steering, SoC) need a reference: start_recording (reference=sweep for a slider in the lab page, holds for tagged steady values, or none + obd2_read for an OBD2 reference, then reference_from_obd2), stop_recording, then survey_bus -> correlate_signal -> bitsearch_signal -> fit_signal (register=true) -> verify_signal (PASS/UNCONFIRMED; UNCONFIRMED is a stop). \
Existing logs: import_trace. Known cars: lookup_vehicle_dbc then check_dbc before trusting a DBC. obd2_read transmits: show its plan first and only send after an explicit yes. \
Bits are numbered DBC Intel style (bit = byte*8 + bit_in_byte). Keep the adapter in listen-only mode on live vehicles.";

fn ok(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn err(id: &Value, code: i64, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

/// Handles one JSON-RPC message. Returns `None` for notifications and responses.
pub async fn handle(state: &Arc<AppState>, msg: Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        // A response from the client (we never send requests) or garbage.
        return id
            .filter(|_| msg.get("result").is_none() && msg.get("error").is_none())
            .map(|id| err(&id, -32600, "invalid request"));
    };
    let id = id?; // notification (initialized, cancelled, ...)
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    Some(match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("");
            let version = SUPPORTED_VERSIONS
                .iter()
                .find(|v| **v == requested)
                .unwrap_or(&SUPPORTED_VERSIONS[0]);
            ok(
                &id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}, "resources": {"listChanged": false}},
                    "serverInfo": {"name": "can-lab-mcp", "title": "CAN Lab", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": INSTRUCTIONS,
                }),
            )
        }
        "ping" => ok(&id, json!({})),
        "tools/list" => ok(&id, json!({"tools": tools::definitions()})),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(err(&id, -32602, "missing tool name"));
            };
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match tools::call(state, name, &args).await {
                None => err(&id, -32602, format!("unknown tool '{name}'")),
                Some(Ok(ToolOutput::Json(v))) => ok(
                    &id,
                    json!({
                        "content": [{"type": "text", "text": v.to_string()}],
                        "structuredContent": v,
                        "isError": false
                    }),
                ),
                Some(Ok(ToolOutput::Text(t))) => ok(
                    &id,
                    json!({"content": [{"type": "text", "text": t}], "isError": false}),
                ),
                Some(Err(e)) => ok(
                    &id,
                    json!({"content": [{"type": "text", "text": e}], "isError": true}),
                ),
            }
        }
        "resources/list" => ok(
            &id,
            json!({"resources": [{
                "uri": "canlab://docs/methodology",
                "name": "methodology",
                "title": "CAN reverse-engineering methodology",
                "description": "Signal types, safety, references, the survey -> correlate -> bitsearch -> fit -> verify pipeline and conventions (adapted from CSS Electronics, MIT).",
                "mimeType": "text/markdown"
            }]}),
        ),
        "resources/read" => match params.get("uri").and_then(Value::as_str) {
            Some("canlab://docs/methodology") => ok(
                &id,
                json!({"contents": [{"uri": "canlab://docs/methodology", "mimeType": "text/markdown", "text": METHODOLOGY}]}),
            ),
            other => err(
                &id,
                -32002,
                format!("resource not found: {}", other.unwrap_or("")),
            ),
        },
        "resources/templates/list" => ok(&id, json!({"resourceTemplates": []})),
        "prompts/list" => ok(&id, json!({"prompts": []})),
        _ => err(&id, -32601, format!("method not found: {method}")),
    })
}

pub async fn handle_raw(state: &Arc<AppState>, text: &str) -> Option<Value> {
    match serde_json::from_str::<Value>(text) {
        Err(e) => Some(err(&Value::Null, -32700, format!("parse error: {e}"))),
        Ok(Value::Array(batch)) => {
            let mut out = vec![];
            for m in batch {
                if let Some(r) = handle(state, m).await {
                    out.push(r);
                }
            }
            (!out.is_empty()).then_some(Value::Array(out))
        }
        Ok(m) => handle(state, m).await,
    }
}

/// Newline-delimited JSON-RPC over stdin/stdout. Requests run concurrently so a long capture
/// does not block pings or summaries.
pub async fn serve_stdio(state: Arc<AppState>) {
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut out = tokio::io::stdout();
        while let Some(v) = rx.recv().await {
            let mut line = v.to_string();
            line.push('\n');
            if out.write_all(line.as_bytes()).await.is_err() || out.flush().await.is_err() {
                break;
            }
        }
    });
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut tasks = tokio::task::JoinSet::new();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let (state, tx) = (state.clone(), tx.clone());
        tasks.spawn(async move {
            if let Some(resp) = handle_raw(&state, &line).await {
                let _ = tx.send(resp);
            }
        });
    }
    while tasks.join_next().await.is_some() {}
    drop(tx);
    let _ = writer.await;
}
