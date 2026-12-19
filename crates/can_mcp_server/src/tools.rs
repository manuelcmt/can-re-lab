//! MCP tool definitions and handlers.

use std::sync::Arc;
use std::time::Duration;

use can_captur_core::dbc::{default_message_name, DbcDatabase, DbcSignal};
use can_captur_core::{format_can_id, format_key, parse_can_id, parse_key, ByteOrder};
use serde_json::{json, Value};

use crate::state::AppState;

pub enum ToolOutput {
    Json(Value),
    Text(String),
}

pub type ToolResult = Result<ToolOutput, String>;

const MAX_CAPTURE_SEC: f64 = 60.0;

pub fn definitions() -> Value {
    let mut all = match base_definitions() {
        Value::Array(a) => a,
        _ => vec![],
    };
    all.extend(crate::re_tools::definitions());
    Value::Array(all)
}

fn base_definitions() -> Value {
    let can_id = json!({"type": "string", "description": "CAN identifier in hex, e.g. \"0x1A0\" (11-bit) or \"0x18FEF100\" (29-bit); suffix @N for adapter channel N."});
    json!([
        {
            "name": "get_bus_summary",
            "title": "Bus summary",
            "description": "Active CAN IDs with frequency (Hz), mean period (ms), latest payload and an entropy label per ID (STATIC, COUNTER_OR_CRC, CONTINUOUS_SIGNAL, EVENT_TRIGGER). dynamic_bits = [counter_or_crc, continuous_signal, event_trigger] bit counts. Also reports the frame source and bus load.",
            "inputSchema": {"type": "object", "properties": {
                "limit": {"type": "integer", "minimum": 1, "maximum": 500, "default": 60, "description": "Maximum IDs returned."},
                "include_muted": {"type": "boolean", "default": false}
            }},
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "get_bit_heatmap",
            "title": "64-bit heatmap",
            "description": "64-bit state matrix for one ID: an 8x8 grid of class codes (rows = bytes 0..7, columns = bit7..bit0), per-bit change counts/toggle ratio/time since last change for bits that ever changed, whether a bit is baseline noise, recent payload history and decoded DBC values. Bit numbering is DBC Intel: bit = byte*8 + bit_in_byte.",
            "inputSchema": {"type": "object", "required": ["can_id"], "properties": {
                "can_id": can_id,
                "history": {"type": "integer", "minimum": 0, "maximum": 32, "default": 8}
            }},
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "capture_baseline",
            "title": "Capture idle baseline",
            "description": "Records bus traffic for duration_sec while the vehicle is idle and nobody touches controls. Every bit that toggles during this window is marked as background noise (counters, checksums, sensor jitter) and ignored by capture_action_diff. Blocks for the duration. Run it again whenever the vehicle state changes (e.g. engine started).",
            "inputSchema": {"type": "object", "required": ["duration_sec"], "properties": {
                "duration_sec": {"type": "number", "minimum": 1, "maximum": MAX_CAPTURE_SEC, "description": "Seconds to record, 5 is typical."}
            }}
        },
        {
            "name": "capture_action_diff",
            "title": "Capture action and diff",
            "description": "Records traffic for duration_sec while the user performs a physical action (tell the user exactly what to do BEFORE calling this; connected UIs also show a live prompt), then diffs it against the baseline. Returns only IDs/bytes/bits that changed and are not baseline noise, ranked by score (higher = more likely caused by the action), with before/after values and contiguous-bit signal candidates (Intel start_bit/length). Also lists IDs whose rate changed or that went silent.",
            "inputSchema": {"type": "object", "required": ["action_name"], "properties": {
                "action_name": {"type": "string", "description": "Short snake_case label, e.g. \"brake_pedal\"."},
                "duration_sec": {"type": "number", "minimum": 1, "maximum": MAX_CAPTURE_SEC, "default": 4},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 8, "description": "Maximum changed IDs returned."}
            }}
        },
        {
            "name": "register_dbc_signal",
            "title": "Register DBC signal",
            "description": "Validates and commits a signal into the in-memory DBC schema: physical = raw * factor + offset. Rejects invalid names, bit ranges outside the 64-bit payload and overlaps with existing signals. Returns the decoded value from the latest frame and warnings (e.g. bits that never changed).",
            "inputSchema": {"type": "object", "required": ["can_id", "name", "start_bit", "length", "factor", "offset"], "properties": {
                "can_id": can_id,
                "name": {"type": "string", "description": "DBC identifier, e.g. BrakePedalPressed."},
                "start_bit": {"type": "integer", "minimum": 0, "maximum": 63, "description": "LSB for little_endian, MSB (DBC numbering) for big_endian."},
                "length": {"type": "integer", "minimum": 1, "maximum": 64},
                "factor": {"type": "number"},
                "offset": {"type": "number"},
                "byte_order": {"type": "string", "enum": ["little_endian", "big_endian"], "default": "little_endian"},
                "is_signed": {"type": "boolean", "default": false},
                "unit": {"type": "string", "default": ""},
                "min": {"type": "number", "description": "Defaults to the range implied by length/factor/offset."},
                "max": {"type": "number"},
                "comment": {"type": "string", "description": "How the signal was identified, e.g. the action name."},
                "replace": {"type": "boolean", "default": false, "description": "Overwrite an existing signal with the same name."},
                "message_name": {"type": "string", "description": "Optional DBC message name for this ID (default MSG_<id>)."}
            }}
        },
        {
            "name": "decode_signals",
            "title": "Decode signals",
            "description": "Physical values of all DBC signals (registered or imported) from the latest frame of each ID, or of one ID.",
            "inputSchema": {"type": "object", "properties": {"can_id": can_id}},
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "import_dbc",
            "title": "Import DBC",
            "description": "Parses DBC text (BO_/SG_/CM_ SG_) or a candidate downloaded with lookup_vehicle_dbc and merges it into the schema; same-named signals are replaced.",
            "inputSchema": {"type": "object", "properties": {"dbc_text": {"type": "string"}, "candidate": {"type": "string"}}}
        },
        {
            "name": "export_dbc",
            "title": "Export DBC",
            "description": "Returns the current schema as .dbc text. The user can also download it from GET /api/dbc.",
            "inputSchema": {"type": "object", "properties": {}},
            "annotations": {"readOnlyHint": true}
        }
    ])
}

pub async fn call(state: &Arc<AppState>, name: &str, args: &Value) -> Option<ToolResult> {
    Some(match name {
        "get_bus_summary" => get_bus_summary(state, args),
        "get_bit_heatmap" => get_bit_heatmap(state, args),
        "capture_baseline" => capture_baseline(state, args).await,
        "capture_action_diff" => capture_action_diff(state, args).await,
        "register_dbc_signal" => register_dbc_signal(state, args),
        "decode_signals" => decode_signals(state, args),
        "import_dbc" => import_dbc(state, args),
        "export_dbc" => Ok(ToolOutput::Text(state.engine().dbc.to_dbc_string())),
        _ => return crate::re_tools::call(state, name, args).await,
    })
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string argument '{key}'"))
}

fn arg_f64(args: &Value, key: &str) -> Result<f64, String> {
    args.get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| format!("missing numeric argument '{key}'"))
}

fn opt_u64(args: &Value, key: &str, default: u64) -> u64 {
    args.get(key).and_then(Value::as_u64).unwrap_or(default)
}

fn arg_id(args: &Value) -> Result<(u32, bool), String> {
    let s = arg_str(args, "can_id")?;
    parse_can_id(s)
        .ok_or_else(|| format!("invalid can_id '{s}': expected hex like 0x1A0 or 0x18FEF100"))
}

fn get_bus_summary(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let limit = opt_u64(args, "limit", 60).clamp(1, 500) as usize;
    let include_muted = args
        .get("include_muted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let summary = state.engine().summary(limit, include_muted);
    let mut v = serde_json::to_value(summary).map_err(|e| e.to_string())?;
    v["source"] = serde_json::to_value(state.source().clone()).map_err(|e| e.to_string())?;
    if v["total_frames"] == 0 {
        v["hint"] = json!("No frames received yet. Connect the adapter in the web UI (WebUSB) so the bridge streams to /ws, or start the server with --simulate.");
    }
    Ok(ToolOutput::Json(v))
}

fn get_bit_heatmap(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let s = arg_str(args, "can_id")?;
    let key = parse_key(s).ok_or_else(|| format!("invalid can_id '{s}'"))?;
    let history = opt_u64(args, "history", 8).min(32) as usize;
    let h = state
        .engine()
        .heatmap(key, history)
        .ok_or_else(|| format!("{} has not been seen on the bus", format_key(key)))?;
    Ok(ToolOutput::Json(
        serde_json::to_value(h).map_err(|e| e.to_string())?,
    ))
}

fn duration(args: &Value, default: f64) -> Result<f64, String> {
    let d = args
        .get("duration_sec")
        .and_then(Value::as_f64)
        .unwrap_or(default);
    if !(1.0..=MAX_CAPTURE_SEC).contains(&d) {
        return Err(format!(
            "duration_sec must be between 1 and {MAX_CAPTURE_SEC}"
        ));
    }
    Ok(d)
}

/// Records a window of `secs`, emitting start/end events to connected UIs.
async fn record(
    state: &Arc<AppState>,
    phase: &str,
    label: &str,
    secs: f64,
) -> Result<can_captur_core::engine::Window, String> {
    let _guard = state
        .capture_lock
        .try_lock()
        .map_err(|_| "another capture is already running; wait for it to finish".to_string())?;
    let id = state.engine().open_window();
    let rec = format!("{phase}:{label}");
    {
        let mut e = state.engine();
        e.delete_recording(&rec);
        let _ = e.start_recording(&rec);
    }
    state.emit(json!({"type": "capture", "phase": phase, "state": "started", "label": label, "duration_ms": (secs * 1000.0) as u64}));
    tokio::time::sleep(Duration::from_secs_f64(secs)).await;
    let w = state
        .engine()
        .close_window(id)
        .ok_or("capture window lost (engine was reset)")?;
    let stopped = state.engine().stop_recording(&rec);
    if let Ok(t) = stopped {
        state.persist(&t);
    }
    state.emit(json!({"type": "capture", "phase": phase, "state": "finished", "label": label, "frames": w.frames}));
    if w.frames == 0 {
        return Err("no CAN frames were received during the capture. Check that the adapter is connected in the web UI, the bitrate matches the vehicle (500 kbps for most OBD-II buses) and the ignition is on.".into());
    }
    Ok(w)
}

async fn capture_baseline(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let secs = duration(args, 5.0)?;
    let w = record(state, "baseline", "baseline", secs).await?;
    let report = state.engine().set_baseline(&w, secs);
    let mut v = serde_json::to_value(report).map_err(|e| e.to_string())?;
    v["next_step"] = json!("Ask the user to perform one physical action, then call capture_action_diff with a matching action_name.");
    Ok(ToolOutput::Json(v))
}

async fn capture_action_diff(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let action = arg_str(args, "action_name")?.trim().to_string();
    if action.is_empty() {
        return Err("action_name must not be empty".into());
    }
    if state.engine().baseline().is_none() {
        return Err(
            "no baseline captured; call capture_baseline first with the vehicle idle".into(),
        );
    }
    let secs = duration(args, 4.0)?;
    let limit = opt_u64(args, "limit", 8).clamp(1, 50) as usize;
    let w = record(state, "action", &action, secs).await?;
    let diff = state.engine().diff_action(&action, &w, secs, limit)?;
    let mut v = serde_json::to_value(&diff).map_err(|e| e.to_string())?;
    if diff.changed_ids.is_empty() {
        v["hint"] = json!("Nothing changed beyond baseline noise. Make sure the action happened during the capture window, try a longer duration, or the signal may live on another bus.");
    }
    Ok(ToolOutput::Json(v))
}

pub(crate) fn register_dbc_signal(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let (id, ext) = arg_id(args)?;
    let name = arg_str(args, "name")?;
    let start_bit = args
        .get("start_bit")
        .and_then(Value::as_u64)
        .filter(|v| *v <= 63)
        .ok_or("start_bit must be an integer 0..=63")? as u8;
    let length = args
        .get("length")
        .and_then(Value::as_u64)
        .filter(|v| (1..=64).contains(v))
        .ok_or("length must be an integer 1..=64")? as u8;
    let mut sig = DbcSignal::new(
        name,
        start_bit,
        length,
        arg_f64(args, "factor")?,
        arg_f64(args, "offset")?,
    );
    sig.byte_order = match args
        .get("byte_order")
        .and_then(Value::as_str)
        .unwrap_or("little_endian")
    {
        "little_endian" | "intel" => ByteOrder::LittleEndian,
        "big_endian" | "motorola" => ByteOrder::BigEndian,
        o => {
            return Err(format!(
                "byte_order must be little_endian or big_endian, got '{o}'"
            ))
        }
    };
    sig.is_signed = args
        .get("is_signed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    sig.unit = args
        .get("unit")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    sig.comment = args
        .get("comment")
        .and_then(Value::as_str)
        .map(str::to_string);
    sig.set_default_range();
    if let Some(v) = args.get("min").and_then(Value::as_f64) {
        sig.min = v;
    }
    if let Some(v) = args.get("max").and_then(Value::as_f64) {
        sig.max = v;
    }
    let replace = args
        .get("replace")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mask = sig.mask()?;

    let mut engine = state.engine();
    let st = engine.id_state_any_channel(id, ext).cloned();
    let mut warnings = vec![];
    let dlc = match &st {
        Some(s) => {
            let used = 64 - mask.leading_zeros() as u8;
            if used > s.dlc * 8 {
                return Err(format!(
                    "signal uses bits up to {} but {} only carries {} bytes",
                    used - 1,
                    format_can_id(id, ext),
                    s.dlc
                ));
            }
            let static_bits = (0..64)
                .filter(|b| mask >> b & 1 == 1 && s.bits.change_count[*b] == 0)
                .count();
            if static_bits == length as usize {
                warnings.push("none of these bits have changed since capture started; double-check the bit range".to_string());
            } else if static_bits > 0 {
                warnings.push(format!("{static_bits} of {length} bits never changed so far (fine for the MSBs of a value that has not reached its full range)"));
            }
            s.dlc
        }
        None => {
            warnings.push(format!(
                "{} has not been seen on the bus yet",
                format_can_id(id, ext)
            ));
            8
        }
    };
    engine.dbc.add_signal(id, ext, dlc, sig.clone(), replace)?;
    if let Some(m) = args.get("message_name").and_then(Value::as_str) {
        if !can_captur_core::dbc::is_valid_identifier(m) {
            warnings.push(format!("ignored invalid message_name '{m}'"));
        } else if let Some(msg) = engine
            .dbc
            .messages
            .values_mut()
            .find(|msg| msg.id == id && msg.is_extended == ext)
        {
            msg.name = m.to_string();
        }
    }
    let current = st.as_ref().and_then(|s| sig.decode(&s.payload).ok());
    let msg_name = engine
        .dbc
        .message(id, ext)
        .map(|m| m.name.clone())
        .unwrap_or_else(|| default_message_name(id, ext));
    let total = engine.dbc.signal_count();
    drop(engine);
    state.schema_changed();
    state.emit(json!({"type": "dbc", "state": "updated", "signal": name, "can_id": format_can_id(id, ext)}));
    Ok(ToolOutput::Json(json!({
        "registered": name,
        "message": msg_name,
        "can_id": format_can_id(id, ext),
        "bits": sig.bit_positions()?,
        "range": [sig.min, sig.max],
        "current_value": current,
        "unit": sig.unit,
        "warnings": warnings,
        "dbc_signals": total,
    })))
}

fn decode_signals(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let filter = match args.get("can_id") {
        Some(_) => Some(arg_id(args)?),
        None => None,
    };
    let engine = state.engine();
    let mut out = vec![];
    for (id, ext) in engine.dbc.message_keys() {
        if filter.is_some_and(|f| f != (id, ext)) {
            continue;
        }
        let Some(st) = engine.id_state_any_channel(id, ext) else {
            out.push(json!({"can_id": format_can_id(id, ext), "seen": false}));
            continue;
        };
        let frame = can_captur_core::CanFrame {
            timestamp_us: st.last_ts,
            id,
            is_extended: ext,
            dlc: st.dlc,
            payload: st.payload,
            channel: 0,
        };
        let age_ms = engine.now_us().saturating_sub(st.last_ts) as f64 / 1000.0;
        out.push(json!({"can_id": format_can_id(id, ext), "age_ms": age_ms, "signals": engine.dbc.decode(&frame)}));
    }
    if out.is_empty() {
        return Err(match filter {
            Some((id, ext)) => format!("no DBC signals defined for {}", format_can_id(id, ext)),
            None => "the DBC schema is empty; register or import signals first".into(),
        });
    }
    Ok(ToolOutput::Json(json!({"messages": out})))
}

fn import_dbc(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let db = match args.get("candidate").and_then(Value::as_str) {
        Some(c) => state
            .candidates
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(c)
            .cloned()
            .ok_or_else(|| format!("no candidate DBC '{c}'"))?,
        None => DbcDatabase::parse(arg_str(args, "dbc_text")?)?,
    };
    let (msgs, sigs) = (db.messages.len(), db.signal_count());
    let mut engine = state.engine();
    engine.dbc.merge(db);
    let total = engine.dbc.signal_count();
    drop(engine);
    state.schema_changed();
    state.emit(json!({"type": "dbc", "state": "imported"}));
    Ok(ToolOutput::Json(
        json!({"imported_messages": msgs, "imported_signals": sigs, "dbc_signals": total}),
    ))
}
