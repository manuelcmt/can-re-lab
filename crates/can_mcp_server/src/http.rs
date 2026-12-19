//! HTTP surface: `/ws` frame bridge, `/mcp` Streamable HTTP MCP endpoint, `/api/*` helpers.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tower_http::cors::{AllowOrigin, CorsLayer};

use crate::state::AppState;
use crate::{mcp, sim};

pub fn router(state: Arc<AppState>, simulate: bool) -> Router {
    let cors_state = state.clone();
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(move |o: &HeaderValue, _| {
            cors_state.origin_allowed(o.to_str().ok())
        }))
        .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
        .allow_headers([
            header::CONTENT_TYPE,
            header::ACCEPT,
            "mcp-protocol-version".parse().unwrap(),
            "mcp-session-id".parse().unwrap(),
        ]);
    let mut r = Router::new()
        .route("/ws", get(ws_upgrade))
        .route(
            "/mcp",
            post(mcp_post)
                .get(|| async { StatusCode::METHOD_NOT_ALLOWED })
                .delete(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        )
        .route("/api/status", get(status))
        .route("/api/dbc", get(download_dbc))
        .route("/api/reset", post(reset))
        .route("/api/reference", post(post_reference))
        .route("/api/recordings", get(list_recordings));
    if simulate {
        r = r.route("/sim", post(sim::control).get(sim::get_state));
    }
    r.layer(middleware::from_fn_with_state(state.clone(), check_origin))
        .layer(cors)
        .with_state(state)
}

async fn check_origin(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok());
    if req.method() != Method::OPTIONS && !state.origin_allowed(origin) {
        return (
            StatusCode::FORBIDDEN,
            "origin not allowed; start the server with --allow-origin <origin>",
        )
            .into_response();
    }
    next.run(req).await
}

async fn mcp_post(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let ct_ok = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    if !ct_ok {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type must be application/json",
        )
            .into_response();
    }
    let text = String::from_utf8_lossy(&body);
    match mcp::handle_raw(&state, &text).await {
        Some(v) => Json(v).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn status(State(state): State<Arc<AppState>>) -> Json<Value> {
    let source = state.source().clone();
    let e = state.engine();
    Json(json!({
        "source": source,
        "total_frames": e.total_frames(),
        "baseline_captured": e.baseline().is_some(),
        "actions": e.actions.iter().map(|a| &a.action).collect::<Vec<_>>(),
        "dbc_signals": e.dbc.signal_count(),
    }))
}

async fn download_dbc(State(state): State<Arc<AppState>>) -> Response {
    let text = state.engine().dbc.to_dbc_string();
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"can_lab.dbc\"",
            ),
        ],
        text,
    )
        .into_response()
}

/// `POST /api/reference {"kind":"value|anchor|event","value":12.5,"label":"..","t_bus_us":..}`.
/// Without `t_bus_us` the sample is timestamped now (host clock mapped onto the bus clock).
async fn post_reference(State(state): State<Arc<AppState>>, Json(v): Json<Value>) -> Response {
    match add_reference(&state, &v) {
        Ok(n) => Json(json!({"recordings": n})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e).into_response(),
    }
}

pub fn add_reference(state: &AppState, v: &Value) -> Result<usize, String> {
    use can_captur_core::re::{RefKind, RefSample};
    let kind = v
        .get("kind")
        .and_then(Value::as_str)
        .and_then(RefKind::parse)
        .ok_or("kind must be value, anchor or event")?;
    let value = v.get("value").and_then(Value::as_f64).unwrap_or(f64::NAN);
    // kind=value with value null is a gap marker: the reference is unknown from here on
    let gap = kind == RefKind::Value && v.get("value").is_some_and(Value::is_null);
    if kind != RefKind::Event && !value.is_finite() && !gap {
        return Err("value must be a number (or null for a gap in a continuous reference)".into());
    }
    let host = state.host_ts_us();
    let mut e = state.engine();
    let t_us = match v.get("t_bus_us").and_then(Value::as_u64) {
        Some(t) if t <= u32::MAX as u64 => e.extend_bus_ts32(t as u32),
        Some(t) => t,
        None => e.bus_time_for_host(host),
    };
    let n = e.add_reference(RefSample {
        t_us,
        kind,
        value,
        label: v.get("label").and_then(Value::as_str).map(str::to_string),
    });
    if n == 0 {
        return Err("no recording is running; start one with start_recording".into());
    }
    Ok(n)
}

async fn list_recordings(State(state): State<Arc<AppState>>) -> Json<Value> {
    let e = state.engine();
    Json(json!({"active": e.active_recordings(), "recordings": e.recordings()}))
}

async fn reset(State(state): State<Arc<AppState>>) -> StatusCode {
    state.engine().reset();
    state.picks().clear();
    StatusCode::NO_CONTENT
}

async fn ws_upgrade(State(state): State<Arc<AppState>>, ws: WebSocketUpgrade) -> Response {
    ws.max_message_size(1 << 20)
        .on_upgrade(move |socket| bridge(state, socket))
}

/// Bridge protocol:
/// - text `{"type":"hello","hw_timestamp":bool,"timestamp_source":"adapter|browser","bitrate":u32,"mode":"listen_only","device":"..."}`
///   (optional, send first)
/// - binary: one or more concatenated `gs_host_frame`s (classic 20/24 bytes, CAN-FD 76/80 bytes;
///   the larger sizes when hw_timestamp is set)
/// - text `{"type":"reference","kind":"value|anchor|event","value":..,"t_bus_us":..}` (reference input)
/// - text `{"type":"bus_state","state":"ERROR_ACTIVE","rxerr":0,"txerr":0}`
/// - text `{"type":"guided_done","recording":..}` (guided pattern finished: the server stops it)
/// - text `{"type":"pick","recording":..,"can_id":"0x1F5","start_bit":16,"length":16,"byte_order":..,
///   "is_signed":..,"lag_s":..,"factor":..,"offset":..,"r2":..}` (the user's "This one" in the live
///   ranking; queued for the assistant's get_user_picks)
/// - server → client text events: `{"type":"capture",...}`, `{"type":"dbc",...}`,
///   `{"type":"reference_ui",...}`, `{"type":"transmit","frames":[...]}` (bridge in normal mode only)
async fn bridge(state: Arc<AppState>, mut socket: WebSocket) {
    state.source().bridge_clients += 1;
    eprintln!("[can-mcp] bridge client connected");
    let mut events = state.events.subscribe();
    let mut hw_timestamp = false;
    loop {
        tokio::select! {
            msg = socket.recv() => {
                let Some(Ok(msg)) = msg else { break };
                match msg {
                    Message::Binary(buf) => {
                        let ts = state.host_ts_us();
                        let (_, consumed) = state.engine().push_gs_usb_buffer(&buf, hw_timestamp, ts);
                        if consumed != buf.len() {
                            let msg = format!("{} trailing bytes of a {}-byte message did not form a whole gs_host_frame; check the hello hw_timestamp flag", buf.len() - consumed, buf.len());
                            let _ = socket.send(Message::Text(json!({"type": "error", "message": msg}).to_string().into())).await;
                        }
                    }
                    Message::Text(t) => {
                        let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
                        match v.get("type").and_then(Value::as_str) {
                            Some("reference") => {
                                if let Err(e) = add_reference(&state, &v) {
                                    let _ = socket.send(Message::Text(json!({"type": "error", "message": e}).to_string().into())).await;
                                }
                                continue;
                            }
                            Some("bus_state") => {
                                state.source().bus_state = Some(v.clone());
                                continue;
                            }
                            Some("guided_done") => {
                                // the lab page's guided pattern ended: stop its recording so the
                                // frozen last target never pairs with later movement
                                if let Some(name) = v.get("recording").and_then(Value::as_str) {
                                    if state.engine().active_recordings().iter().any(|n| n == name) {
                                        let _ = crate::re_tools::call(&state, "stop_recording", &json!({"name": name})).await;
                                        state.emit(json!({"type": "recording", "state": "stopped", "recording": name, "reason": "guided pattern done"}));
                                    }
                                }
                                continue;
                            }
                            Some("pick") => {
                                if let Err(e) = crate::re_tools::add_pick(&state, &v) {
                                    let _ = socket.send(Message::Text(json!({"type": "error", "message": e}).to_string().into())).await;
                                }
                                continue;
                            }
                            Some("transmit_result") => {
                                state.source().last_transmit_error = v.get("error").and_then(Value::as_str).map(str::to_string);
                                continue;
                            }
                            _ => {}
                        }
                        if v.get("type").and_then(Value::as_str) == Some("hello") {
                            hw_timestamp = v.get("hw_timestamp").and_then(Value::as_bool).unwrap_or(false);
                            let bitrate = v.get("bitrate").and_then(Value::as_u64).map(|b| b as u32);
                            if bitrate.is_some() {
                                state.engine().set_bitrate(bitrate);
                            }
                            {
                                let mut src = state.source();
                                src.hw_timestamp = hw_timestamp;
                                src.mode = v.get("mode").and_then(Value::as_str).map(str::to_string);
                                src.device = v.get("device").and_then(Value::as_str).map(str::to_string);
                                src.timestamp_source = v.get("timestamp_source").and_then(Value::as_str).map(str::to_string);
                            }
                            let _ = socket.send(Message::Text(json!({"type": "ready"}).to_string().into())).await;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            ev = events.recv() => {
                if let Ok(ev) = ev {
                    if socket.send(Message::Text(ev.into())).await.is_err() { break; }
                }
            }
        }
    }
    let mut src = state.source();
    src.bridge_clients = src.bridge_clients.saturating_sub(1);
    eprintln!("[can-mcp] bridge client disconnected");
}
