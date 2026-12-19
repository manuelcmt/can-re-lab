//! HTTP surface: `/ws` frame bridge, `/mcp` Streamable HTTP MCP endpoint, `/api/*` helpers.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, Request, State};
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
        .route("/api/recordings", get(list_recordings))
        .route("/api/bus", get(bus_summary))
        .route("/api/heatmap", get(heatmap))
        .route("/api/layout", get(layout))
        .route("/api/mute", post(mute))
        .route("/api/profiles", get(profiles_list).post(profiles_create))
        .route("/api/profiles/active", post(profiles_activate))
        .route("/api/profiles/details", post(profiles_details))
        .route("/api/profiles/dbc", get(profiles_dbc))
        .route("/api/wizard", get(wizard_state))
        .route("/api/wizard/start", post(wizard_start))
        .route("/api/wizard/cancel", post(wizard_cancel));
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

// --- lab workspace ---

fn bad(e: String) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response()
}

/// `GET /api/bus`: every ID (muted included) with rate, DLC, last payload and bit classes.
async fn bus_summary(State(state): State<Arc<AppState>>) -> Json<Value> {
    let s = state.engine().summary(2000, true);
    Json(serde_json::to_value(s).unwrap_or_default())
}

#[derive(serde::Deserialize)]
struct IdQuery {
    id: String,
    #[serde(default)]
    history: Option<usize>,
}

/// `GET /api/heatmap?id=0x2E4[@1]&history=40`: bit classes and flip counts, recent payloads, decoded signals.
async fn heatmap(State(state): State<Arc<AppState>>, Query(q): Query<IdQuery>) -> Response {
    let Some(key) = parse_key(&q.id) else { return bad(format!("bad id '{}'", q.id)) };
    match state.engine().heatmap(key, q.history.unwrap_or(40).min(400)) {
        Some(h) => Json(serde_json::to_value(h).unwrap_or_default()).into_response(),
        None => bad(format!("{} has not been seen on the bus", q.id)),
    }
}

fn parse_key(s: &str) -> Option<u32> {
    let (id, ch) = s.split_once('@').map_or((s, 0u8), |(a, c)| (a, c.parse().unwrap_or(0)));
    let (id, ext) = can_captur_core::frame::parse_can_id(id)?;
    Some(can_captur_core::frame::key_of(id, ext, ch))
}

/// `GET /api/layout`: the schema's signals per message with their bit positions (Intel numbering),
/// for drawing them over the heatmap, plus the active profile.
async fn layout(State(state): State<Arc<AppState>>) -> Json<Value> {
    let db = state.engine().dbc.clone();
    let mut msgs = vec![];
    for m in db.messages.values() {
        let sigs: Vec<Value> = m
            .signals
            .iter()
            .map(|s| json!({"name": s.name, "bits": s.bit_positions().unwrap_or_default(), "start_bit": s.start_bit, "length": s.length,
                "byte_order": if s.byte_order == can_captur_core::dbc::ByteOrder::BigEndian { "big_endian" } else { "little_endian" },
                "is_signed": s.is_signed, "factor": s.factor, "offset": s.offset, "unit": s.unit, "comment": s.comment}))
            .collect();
        msgs.push(json!({"id": format_can_id_ext(m.id, m.is_extended), "name": m.name, "dlc": m.dlc, "signals": sigs}));
    }
    Json(json!({"messages": msgs, "profile": state.active_profile()}))
}

fn format_can_id_ext(id: u32, ext: bool) -> String {
    if ext { format!("0x{id:08X}") } else { format!("0x{id:03X}") }
}

#[derive(serde::Deserialize)]
struct MuteBody {
    id: String,
    muted: bool,
}

async fn mute(State(state): State<Arc<AppState>>, Json(b): Json<MuteBody>) -> Response {
    let Some(key) = parse_key(&b.id) else { return bad(format!("bad id '{}'", b.id)) };
    state.engine().set_muted(key, b.muted);
    StatusCode::NO_CONTENT.into_response()
}

async fn profiles_list(State(state): State<Arc<AppState>>) -> Response {
    match crate::re_tools::list_profiles(&state) {
        Ok(crate::tools::ToolOutput::Json(v)) => Json(v).into_response(),
        Ok(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Err(e) => bad(e),
    }
}

/// `POST /api/profiles {"name", "make"?, "model"?, "year"?, "notes"?, "dbc_text"?, "from"?}`: create and activate.
async fn profiles_create(State(state): State<Arc<AppState>>, Json(b): Json<Value>) -> Response {
    match crate::re_tools::activate_profile_tool(&state, &json!({"create": b})) {
        Ok(crate::tools::ToolOutput::Json(v)) => Json(v).into_response(),
        Ok(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Err(e) => bad(e),
    }
}

/// `POST /api/profiles/active {"id": "vw-golf" | null}`.
async fn profiles_activate(State(state): State<Arc<AppState>>, Json(b): Json<Value>) -> Response {
    match state.activate_profile(b["id"].as_str()) {
        Ok(v) => Json(v).into_response(),
        Err(e) => bad(e),
    }
}

/// `POST /api/profiles/details {"id", "name"?, "make"?, "model"?, "year"?, "notes"?}`.
async fn profiles_details(State(state): State<Arc<AppState>>, Json(b): Json<Value>) -> Response {
    let store = state.profiles.lock().unwrap_or_else(|p| p.into_inner());
    let Some(store) = store.as_ref() else { return bad("profiles are not enabled".into()) };
    match b["id"].as_str().ok_or_else(|| "id required".to_string()).and_then(|id| store.update_details(id, &b)) {
        Ok(v) => Json(v).into_response(),
        Err(e) => bad(e),
    }
}

/// `GET /api/profiles/dbc?id=vw-golf`: the profile's .dbc as a download.
async fn profiles_dbc(State(state): State<Arc<AppState>>, Query(q): Query<IdQuery>) -> Response {
    let store = state.profiles.lock().unwrap_or_else(|p| p.into_inner());
    let Some(store) = store.as_ref() else { return bad("profiles are not enabled".into()) };
    match store.dbc_text(&q.id) {
        Ok(text) => (
            [(header::CONTENT_TYPE, "application/octet-stream".to_string()),
             (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{}.dbc\"", q.id))],
            text,
        )
            .into_response(),
        Err(e) => bad(e),
    }
}

async fn wizard_state(State(state): State<Arc<AppState>>) -> Json<Value> {
    let w = state.wizard.lock().unwrap_or_else(|p| p.into_inner()).clone();
    Json(json!({"running": w.as_ref().map(|w| json!({"recording": w.recording, "control": w.control, "name": w.name, "located": w.field.is_some()}))}))
}

/// `POST /api/wizard/start {"control": "steering|accelerator|brake|other", "name": "SteeringAngle", "can_id"?, "unit"?, "min"?, "max"?}`.
async fn wizard_start(State(state): State<Arc<AppState>>, Json(b): Json<Value>) -> Response {
    match crate::wizard::start(&state, &b) {
        Ok(v) => Json(v).into_response(),
        Err(e) => bad(e),
    }
}

async fn wizard_cancel(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(crate::wizard::cancel(&state))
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
                                } else if v.get("kind").and_then(Value::as_str) == Some("scale") {
                                    crate::wizard::on_scale_choice(&state, &v);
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
