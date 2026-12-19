//! Reference-based reverse-engineering tools (recordings, survey, correlate, bitsearch, fit,
//! verify, check_dbc), OBD2/UDS reads and the vehicle DBC database lookup.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use can_captur_core::dbc::DbcDatabase;
use can_captur_core::frame::{hex_bytes, key_parts};
use can_captur_core::re::{self, obd2, FieldSpec, RefKind, Trace};
use can_captur_core::{format_can_id, key_of, parse_key, ByteOrder, CanFrame};
use serde_json::{json, Value};

use crate::state::AppState;
use crate::tools::{ToolOutput, ToolResult};

const VEHICLE_DB: &str = "https://canlogger.csselectronics.com/tools/vehicle-dbc/data/v1";

pub fn definitions() -> Vec<Value> {
    let rec = json!({"type": "string", "description": "Recording name (see list_recordings)."});
    let can_id = json!({"type": "string", "description": "CAN id in hex, e.g. \"0x1F5\", \"0x18FEF100\"; suffix @N for adapter channel N."});
    let lag = json!({"type": "number", "default": 0, "description": "Reference lag in seconds (positive = reference recorded later than the bus, e.g. human reaction); from correlate_signal."});
    let win = json!({"type": "number", "description": "For holds: seconds after each anchor tag that count as the held value (default 2). Omit for sweeps/continuous references."});
    let ids = json!({"type": "array", "items": {"type": "string"}});
    vec![
        json!({"name": "start_recording", "title": "Start recording",
        "description": "Starts recording every frame (full payload, all channels) plus a time-aligned reference into a named recording. reference: 'follow' (preferred in a real car): the user centres the wheels (or releases the pedal) and clicks Ready, then a virtual steering wheel (visual='steering') or bar moves through `steps` and the user follows it; each position is held (hold_s, default 4) and only the settled part of every hold (after settle_s, default 1.5) is used, marked as a landmark step, with gaps during the moves, so neither reaction time nor move speed matters; centre/rest steps are anchors; analyse like steps and pick the scale with propose_scales. 'steps' gives one landmark instruction at a time (e.g. 'turn right to the lock', 'a quarter turn left: spokes vertical'); the user confirms each position (Space / button) and holds it 2 s; the confirmations time-align the reference to what the user actually did, and steps with a readable value (known=true: centre 0, quarter turn 90, a readout) also become anchors for calibration (fit_signal with ref_window_s 1.5). 'guided' animates a target in the lab page (a steering wheel for visual='steering', a bar otherwise) moving through `pattern` and the user follows it on the real control; the plan itself is the reference and the lag search absorbs the reaction time. 'sweep' shows a slider in the lab page (user tracks the real value continuously: identification), 'holds' shows tag buttons for steady known values (calibration / discrete states), 'events' shows an event button (momentary actions), 'none' for OBD2/decoded-signal references or baselines. Tell the user what to do; stop with stop_recording.",
        "inputSchema": {"type": "object", "required": ["name"], "properties": {
            "name": {"type": "string"},
            "reference": {"type": "string", "enum": ["follow", "steps", "guided", "sweep", "holds", "events", "none"], "default": "none"},
            "steps": {"type": "array", "description": "steps / follow: the script, in order, each {\"say\": instruction, \"value\": n, \"known\": bool (a value the user can actually read/feel exactly; limits like 'lock' are known=false and only ordinal), \"hold_s\"?: 2}. Default: a landmark script for the visual over min..max (steering with |min|,max >= 180 uses quarter/half turns).",
                "items": {"type": "object", "required": ["say", "value"], "properties": {"say": {"type": "string"}, "value": {"type": "number"}, "known": {"type": "boolean"}, "hold_s": {"type": "number"}, "ramp_s": {"type": "number", "description": "follow: how long the virtual wheel takes to get there (default 1.5)"}}}},
            "settle_s": {"type": "number", "default": 1.5, "description": "follow: seconds of every hold left out while the user catches up"},
            "visual": {"type": "string", "enum": ["steering", "pedal", "bar"], "description": "guided: what the page animates. Default bar."},
            "pattern": {"type": "array", "description": "guided: targets in order, each {\"value\": n, \"ramp_s\"?: 1.5, \"hold_s\"?: 2}; the first is the start position (held during a 3 s countdown). Default: a staircase over min..max crossing the middle several times.",
                "items": {"type": "object", "required": ["value"], "properties": {"value": {"type": "number"}, "ramp_s": {"type": "number"}, "hold_s": {"type": "number"}}}},
            "prompt": {"type": "string", "description": "Instruction shown to the user, e.g. 'Slowly turn the steering wheel lock to lock and track the angle with the slider'."},
            "unit": {"type": "string"}, "min": {"type": "number"}, "max": {"type": "number"},
            "states": {"type": "array", "items": {"type": "number"}, "description": "Values offered as hold buttons, e.g. [0, 1] or [0, 25, 50, 75, 100]."}
        }}}),
        json!({"name": "stop_recording", "title": "Stop recording", "description": "Stops a recording and returns its summary (frames, IDs, reference samples).",
            "inputSchema": {"type": "object", "required": ["name"], "properties": {"name": {"type": "string"}}}}),
        json!({"name": "list_recordings", "title": "List recordings", "description": "Finished and active recordings with frame/reference counts.",
            "inputSchema": {"type": "object", "properties": {}}, "annotations": {"readOnlyHint": true}}),
        json!({"name": "delete_recording", "title": "Delete recording", "description": "Frees a recording.",
            "inputSchema": {"type": "object", "required": ["name"], "properties": {"name": {"type": "string"}}}}),
        json!({"name": "add_reference", "title": "Add reference sample", "description": "Adds a reference sample NOW to every active recording, e.g. when the user tells you a value ('speed is 50 now'). kind: value (continuous), anchor (steady known value), event (momentary).",
            "inputSchema": {"type": "object", "required": ["kind"], "properties": {"kind": {"type": "string", "enum": ["value", "anchor", "event"]}, "value": {"type": "number"}, "label": {"type": "string"}}}}),
        json!({"name": "reference_from_obd2", "title": "Reference from OBD2", "description": "Turns OBD2 mode 01 answers found in a recording (poll them with obd2_read while recording) into its continuous reference. Built-in PIDs: 04 load, 05 coolant, 0B MAP, 0C rpm, 0D speed, 0F IAT, 10 MAF, 11 throttle, 1F runtime, 2F fuel, 33 baro, 42 voltage, 46 ambient, 49 pedal, 5C oil temp, 5E fuel rate, A6 odometer.",
            "inputSchema": {"type": "object", "required": ["recording", "pid"], "properties": {"recording": rec, "pid": {"type": "string", "description": "e.g. \"0x0D\""}}}}),
        json!({"name": "reference_from_signal", "title": "Reference from DBC signal", "description": "Decodes a DBC signal (registered/imported, e.g. a GPS module or a sister-car DBC) over a recording and uses it as its continuous reference.",
            "inputSchema": {"type": "object", "required": ["recording", "signal"], "properties": {"recording": rec, "signal": {"type": "string"}, "can_id": can_id}}}),
        json!({"name": "import_trace", "title": "Import log", "description": "Imports a webCAN/CANsub CSV or candump log (path on the server machine, or text) as a recording, optionally with a reference sidecar CSV (epoch;kind;label;value). For offline analysis of existing logs.",
            "inputSchema": {"type": "object", "required": ["name"], "properties": {"name": {"type": "string"}, "path": {"type": "string"}, "text": {"type": "string"}, "sidecar_path": {"type": "string"}, "sidecar_text": {"type": "string"}}}}),
        json!({"name": "survey_bus", "title": "Survey recording", "description": "Per ID: rate, jitter, byte map (. static, C counter, X checksum-like, S signal), changing bits; with baseline_recording, what became active (sorted first). Use it to shrink the candidate set.",
            "inputSchema": {"type": "object", "required": ["recording"], "properties": {"recording": rec, "baseline_recording": {"type": "string"}, "limit": {"type": "integer", "default": 40}}}, "annotations": {"readOnlyHint": true}}),
        json!({"name": "correlate_signal", "title": "Correlate with reference", "description": "Ranks candidate fields against the recording's reference. type=continuous: (ID, byte, width, byte order, sign) by lag-searched Spearman, ties broken by R^2 (returns lag_s). type=events: (ID, bit) by change-near-event lift. Counters and exclude_ids are skipped (OBD2 IDs are excluded automatically for OBD2 references).",
            "inputSchema": {"type": "object", "required": ["recording"], "properties": {"recording": rec, "type": {"type": "string", "enum": ["continuous", "events"], "default": "continuous"}, "exclude_ids": ids, "max_lag_s": {"type": "number", "default": 2}, "ref_window_s": win, "limit": {"type": "integer", "default": 12}}}, "annotations": {"readOnlyHint": true}}),
        json!({"name": "bitsearch_signal", "title": "Bit-level search", "description": "Exhaustive start_bit x length x byte order x sign search in one ID against the reference: R^2, plausibility (wraps/jumps), windowed Spearman, parsimony. Returns the winner with a decision line, fitted scale and runner-ups.",
            "inputSchema": {"type": "object", "required": ["recording", "can_id"], "properties": {"recording": rec, "can_id": can_id, "lag_s": lag, "min_len": {"type": "integer", "default": 4}, "max_len": {"type": "integer", "default": 24}, "ref_window_s": win}}, "annotations": {"readOnlyHint": true}}),
        json!({"name": "fit_signal", "title": "Fit scale/offset", "description": "Derives factor/offset for a located field (Theil-Sen), rounds to OEM values only if the decode moves <= 1% of range, tidies decimals, re-fits through the rest state (e.g. speed 0 when parked). register=true commits it to the DBC schema.",
            "inputSchema": {"type": "object", "required": ["recording", "can_id", "start_bit", "length"], "properties": {
                "recording": rec, "can_id": can_id, "start_bit": {"type": "integer"}, "length": {"type": "integer"},
                "byte_order": {"type": "string", "enum": ["little_endian", "big_endian"], "default": "little_endian"},
                "is_signed": {"type": "boolean", "default": false}, "lag_s": lag, "ref_window_s": win,
                "anchor": {"type": "number", "description": "Known physical value of the steady/rest state (default: auto rest = 0)."},
                "no_anchor": {"type": "boolean"}, "no_round": {"type": "boolean"},
                "register": {"type": "boolean", "default": false}, "name": {"type": "string"}, "unit": {"type": "string"}, "replace": {"type": "boolean"}}}}),
        json!({"name": "verify_signal", "title": "Verify signal", "description": "Decodes a DBC signal over a recording and gates it: PASS / UNCONFIRMED (continuous: lag-aligned Spearman, steady vs moving, wraps, slope/bias; holds: per-anchor error; events: changes at events; landmarks=true for a follow/steps recording with approximate positions (a real car): the same limit decodes the same every time, the landmarks are in the script's order and on its side of the rest state, the rest positions decode near their value). UNCONFIRMED is a stop.",
            "inputSchema": {"type": "object", "required": ["recording", "signal"], "properties": {"recording": rec, "signal": {"type": "string"}, "can_id": can_id, "max_lag_s": {"type": "number", "default": 2}, "ref_window_s": win,
                "landmarks": {"type": "boolean", "default": false, "description": "Verify on the landmark steps of a follow/steps recording (approximate positions) instead of the reference values."}}}, "annotations": {"readOnlyHint": true}}),
        json!({"name": "check_dbc", "title": "Check a DBC against the bus", "description": "Checks a ready-made DBC (dbc_text, a downloaded candidate name, or the current schema) against a recording: MATCH / UNCLEAR / NO MATCH (IDs, lengths, counters that count) and per signal confirmed / other_scale / plausible / no_change / contradicted / wrong_length / not_on_bus.",
            "inputSchema": {"type": "object", "required": ["recording"], "properties": {"recording": rec, "dbc_text": {"type": "string"}, "candidate": {"type": "string"}, "expect": ids}}, "annotations": {"readOnlyHint": true}}),
        json!({"name": "obd2_read", "title": "Read OBD2 / UDS", "description": "TRANSMITS read-only diagnostic requests (OBD2 mode 01 PIDs, VIN, UDS 22 DIDs) through the adapter and decodes the answers (ISO-TP multi-frame, flow control handled). Requires the bridge in normal mode. Call WITHOUT confirm_transmit first: nothing is sent and the plan is returned; show it to the user, get an explicit yes (parked, ignition on, other OBD dongles removed, at their own risk), then call again with confirm_transmit=true. With duration_sec it polls repeatedly, e.g. inside a recording to build an OBD2 reference.",
            "inputSchema": {"type": "object", "properties": {
                "pids": {"type": "array", "items": {"type": "string"}, "description": "Mode 01 PIDs, e.g. [\"0x0D\", \"0x0C\"]."},
                "vin": {"type": "boolean", "default": false},
                "uds": {"type": "array", "items": {"type": "object", "properties": {"tx_id": {"type": "string"}, "did": {"type": "string"}}, "required": ["tx_id", "did"]}},
                "duration_sec": {"type": "number", "default": 0, "description": "0 = one round."},
                "interval_ms": {"type": "integer", "default": 200},
                "channel": {"type": "integer", "default": 0},
                "confirm_transmit": {"type": "boolean", "default": false}}}}),
        json!({"name": "propose_scales", "title": "Propose scale interpretations",
        "description": "For a located field: proposes the typical OEM factors (1, 0.5, 0.25, 0.1, 0.0625, 0.05, 0.01, ...) with the offset that puts the rest landmark (wheel centred, pedal released) at its value, and what every landmark of a steps recording (locks, 'a little left', ...) would read with each. Ranked by how plausible those readings are for `quantity` (steering_angle = steering wheel or road wheel, both offered) and how close the factor is to the reference fit. Use it instead of trusting one fitted number when the reference is approximate (a real car has no angle readout). show=true puts the options in the lab page as cards; the user's choice comes back in get_user_picks (kind 'scale').",
        "inputSchema": {"type": "object", "required": ["recording", "can_id", "start_bit", "length"], "properties": {
            "recording": rec, "can_id": can_id, "start_bit": {"type": "integer"}, "length": {"type": "integer"},
            "byte_order": {"type": "string", "enum": ["little_endian", "big_endian"], "default": "little_endian"},
            "is_signed": {"type": "boolean", "default": false},
            "quantity": {"type": "string", "enum": ["steering_angle", "steering_wheel_angle", "road_wheel_angle", "pedal_percent", "vehicle_speed", "engine_rpm", "brake_pressure", "other"]},
            "unit": {"type": "string"}, "name": {"type": "string", "description": "Signal name to register the choice under."},
            "lag_s": lag, "show": {"type": "boolean", "default": false}}}, "annotations": {"readOnlyHint": true}}),
        json!({"name": "list_profiles", "title": "List vehicle profiles",
            "description": "Vehicle profiles of the lab (a DBC plus make/model/year/notes and the provenance of each signal: recording, verification). The active one decodes the bus; register_dbc_signal / import_dbc / fit_signal register write into it. Ask the user which vehicle this is before extending a profile.",
            "inputSchema": {"type": "object", "properties": {}}, "annotations": {"readOnlyHint": true}}),
        json!({"name": "activate_profile", "title": "Activate a vehicle profile",
            "description": "Makes a profile the active one: its DBC replaces the current schema (the previous profile was saved as it changed). Or create one: name (+ make, model, year, notes) and optionally dbc_text or from (copy another profile's DBC).",
            "inputSchema": {"type": "object", "properties": {"id": {"type": "string", "description": "Profile id (list_profiles) to activate."},
                "create": {"type": "object", "properties": {"name": {"type": "string"}, "make": {"type": "string"}, "model": {"type": "string"}, "year": {"type": "string"}, "notes": {"type": "string"}, "dbc_text": {"type": "string"}, "from": {"type": "string"}}, "required": ["name"]}}}}),
        json!({"name": "get_user_picks", "title": "Fields the user picked live",
        "description": "Fields the user marked with \"This one\" in the lab page's live ranking during a sweep (the GPU/JS ranking scores every field of every ID against the slider in real time and shows gauges for the best ones). Each pick carries the recording, can_id, bit geometry, the reference lag and a provisional scale/offset fitted on the last ~30 s, plus ready-made arguments for the confirmation chain: stop_recording (if still running) -> bitsearch_signal on that ID (final geometry) -> fit_signal with register=true (needs a name) -> verify_signal. A pick is a strong lead, not a result: always run the chain.",
        "inputSchema": {"type": "object", "properties": {"clear": {"type": "boolean", "default": false, "description": "Forget the returned picks."}}}}),
        json!({"name": "lookup_vehicle_dbc", "title": "Vehicle DBC lookup", "description": "Searches the CSS Electronics vehicle DBC database (800+ cars): which broadcast CAN DBCs, UDS requests and OBD2 PIDs exist for a make/model/year. download=true fetches the year's DBC files as candidates for check_dbc / import_dbc. A downloaded DBC is a lead, not a result: run check_dbc first. Needs internet access.",
            "inputSchema": {"type": "object", "required": ["query"], "properties": {"query": {"type": "string", "description": "make and model, e.g. \"kia ev6\", or a key like \"kia-ev6\""}, "year": {"type": "integer"}, "download": {"type": "boolean", "default": false}}}}),
    ]
}

pub async fn call(state: &Arc<AppState>, name: &str, args: &Value) -> Option<ToolResult> {
    Some(match name {
        "start_recording" => start_recording(state, args),
        "stop_recording" => stop_recording(state, args),
        "list_recordings" => {
            let e = state.engine();
            let active: Vec<Value> = e
                .active_recordings()
                .iter()
                .filter_map(|n| {
                    e.active_recording_info(n)
                        .and_then(|i| serde_json::to_value(i).ok())
                })
                .collect();
            Ok(ToolOutput::Json(
                json!({"active": active, "recordings": e.recordings()}),
            ))
        }
        "delete_recording" => {
            let n = arg_str(args, "name");
            n.and_then(|n| {
                if state.engine().delete_recording(n) {
                    state.unpersist(n);
                    Ok(ToolOutput::Json(json!({"deleted": n})))
                } else {
                    Err(format!("no recording '{n}'"))
                }
            })
        }
        "add_reference" => crate::http::add_reference(state, args)
            .map(|n| ToolOutput::Json(json!({"recordings": n}))),
        "reference_from_obd2" => reference_from_obd2(state, args),
        "reference_from_signal" => reference_from_signal(state, args),
        "import_trace" => import_trace(state, args).await,
        "survey_bus" => survey_bus(state, args).await,
        "correlate_signal" => correlate_signal(state, args).await,
        "bitsearch_signal" => bitsearch_signal(state, args).await,
        "fit_signal" => fit_signal(state, args).await,
        "verify_signal" => verify_signal(state, args).await,
        "check_dbc" => check_dbc(state, args).await,
        "obd2_read" => obd2_read(state, args).await,
        "lookup_vehicle_dbc" => lookup_vehicle_dbc(state, args).await,
        "get_user_picks" => get_user_picks(state, args),
        "list_profiles" => list_profiles(state),
        "activate_profile" => activate_profile_tool(state, args),
        "propose_scales" => propose_scales(state, args).await,
        _ => return None,
    })
}

// --- vehicle profiles ---

pub fn list_profiles(state: &Arc<AppState>) -> ToolResult {
    let store = state.profiles.lock().unwrap_or_else(|p| p.into_inner());
    let store = store.as_ref().ok_or("profiles are not enabled (server started with --no-persist)")?;
    Ok(ToolOutput::Json(json!({"active": store.active, "profiles": store.list()})))
}

pub fn activate_profile_tool(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let slug = if let Some(c) = args.get("create").filter(|c| c.is_object()) {
        let mut store = state.profiles.lock().unwrap_or_else(|p| p.into_inner());
        let store = store.as_mut().ok_or("profiles are not enabled (server started with --no-persist)")?;
        store.create(c, c["dbc_text"].as_str(), c["from"].as_str())?
    } else {
        arg_str(args, "id")?.to_string()
    };
    let mut v = state.activate_profile(Some(&slug))?;
    v["id"] = json!(slug);
    Ok(ToolOutput::Json(v))
}

// --- scale interpretations ---

async fn propose_scales(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let t = recording(state, args, "recording")?;
    let can_id = arg_str(args, "can_id")?.to_string();
    let key = trace_key(&t, &can_id)?;
    let spec = FieldSpec {
        start_bit: args.get("start_bit").and_then(Value::as_u64).filter(|v| *v < 512).ok_or("start_bit must be 0..511")? as u16,
        length: args.get("length").and_then(Value::as_u64).filter(|v| (1..=64).contains(v)).ok_or("length must be 1..64")? as u8,
        byte_order: byte_order(args)?,
        is_signed: opt_bool(args, "is_signed"),
    };
    let quantity = args.get("quantity").and_then(Value::as_str).filter(|q| *q != "other").map(str::to_string);
    let unit = args.get("unit").and_then(Value::as_str).map(str::to_string);
    let lag = opt_f64(args, "lag_s").unwrap_or(0.0);
    let t2 = t.clone();
    let r = blocking(move || {
        // the reference's own factor, for comparison only (an estimate when the reference is a person)
        let fitted = re::fit::fit_field(&t2, key, &spec, &re::fit::FitOptions { lag_s: lag, no_anchor: true, no_round: true, ..Default::default() })
            .ok()
            .map(|f| f.fitted_scale);
        let mut r = re::scales::propose(&t2, key, &spec, quantity.as_deref(), unit.as_deref(), fitted)?;
        r.id = can_id_label(key);
        Ok(r)
    })
    .await?;
    let mut v = serde_json::to_value(&r).map_err(|e| e.to_string())?;
    if opt_bool(args, "show") {
        state.emit(json!({"type": "scale_options", "recording": r.recording, "can_id": r.id, "field": r.field,
            "start_bit": spec.start_bit, "length": spec.length, "byte_order": spec.order_str(), "is_signed": spec.is_signed,
            "name": args.get("name"), "quantity": r.quantity, "options": r.options, "landmarks": r.landmarks, "warnings": r.warnings}));
        v["shown"] = json!(true);
    }
    Ok(ToolOutput::Json(v))
}

fn can_id_label(key: u32) -> String {
    let (id, ext) = key_parts(key);
    format_can_id(id, ext)
}

// --- live-ranking picks ---

/// Validates and queues a "This one" pick from the lab page; tells the browsers it arrived.
pub fn add_pick(state: &AppState, v: &Value) -> Result<(), String> {
    let can_id = v.get("can_id").and_then(Value::as_str).ok_or("pick needs can_id")?;
    parse_key(can_id).ok_or_else(|| format!("invalid can_id '{can_id}'"))?;
    let start_bit = v
        .get("start_bit")
        .and_then(Value::as_u64)
        .filter(|b| *b < 512)
        .ok_or("start_bit must be 0..511")?;
    let length = v
        .get("length")
        .and_then(Value::as_u64)
        .filter(|l| (1..=64).contains(l))
        .ok_or("length must be 1..64")?;
    byte_order(v)?;
    let kind = v.get("kind").and_then(Value::as_str).unwrap_or("field");
    let mut picks = state.picks();
    // a repeated press on the same field (same recording and geometry; for a scale choice also the
    // same factor and offset) is one pick
    let num = |k: &str| v.get(k).and_then(Value::as_f64).filter(|x| x.is_finite());
    let order = v.get("byte_order").and_then(Value::as_str).unwrap_or("little_endian");
    let signed = v.get("is_signed").and_then(Value::as_bool).unwrap_or(false);
    let same = |p: &Value| {
        p["kind"] == json!(kind)
            && p["recording"] == json!(v.get("recording"))
            && p["can_id"] == json!(can_id)
            && p["start_bit"] == json!(start_bit)
            && p["length"] == json!(length)
            && p["byte_order"] == json!(order)
            && p["is_signed"] == json!(signed)
            && (kind != "scale" || (p["factor"] == json!(num("factor")) && p["offset"] == json!(num("offset"))))
    };
    if picks.iter().any(same) {
        return Ok(());
    }
    let seq = picks.last().and_then(|p| p["seq"].as_u64()).unwrap_or(0) + 1;
    let pick = json!({
        "seq": seq,
        "kind": kind,
        "received_s": round3(state.started.elapsed().as_secs_f64()),
        "recording": v.get("recording").and_then(Value::as_str),
        "can_id": can_id, "start_bit": start_bit, "length": length,
        "byte_order": v.get("byte_order").and_then(Value::as_str).unwrap_or("little_endian"),
        "is_signed": v.get("is_signed").and_then(Value::as_bool).unwrap_or(false),
        "lag_s": num("lag_s").unwrap_or(0.0),
        "factor": num("factor"), "offset": num("offset"),
        "r2": num("r2"), "spearman": num("spearman"),
        "unit": v.get("unit").and_then(Value::as_str),
        "name": v.get("name").and_then(Value::as_str).filter(|n| !n.trim().is_empty()),
        "backend": v.get("backend").and_then(Value::as_str),
    });
    picks.push(pick.clone());
    if picks.len() > 50 {
        picks.remove(0);
    }
    drop(picks);
    let mut ev = pick;
    ev["type"] = json!("pick");
    ev["state"] = json!("received");
    state.emit(ev);
    Ok(())
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn get_user_picks(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let picks: Vec<Value> = if opt_bool(args, "clear") {
        std::mem::take(&mut *state.picks())
    } else {
        state.picks().clone()
    };
    let active = state.engine().active_recordings();
    let out: Vec<Value> = picks
        .into_iter()
        .map(|mut p| {
            let rec = p["recording"].as_str().map(str::to_string);
            let running = rec.as_ref().is_some_and(|r| active.contains(r));
            let lag = p["lag_s"].clone();
            let mut chain = vec![];
            if p["kind"] == "scale" {
                let mut reg = json!({"can_id": p["can_id"], "name": p["name"].as_str().unwrap_or("<name>"), "start_bit": p["start_bit"], "length": p["length"],
                    "byte_order": p["byte_order"], "is_signed": p["is_signed"], "factor": p["factor"], "offset": p["offset"], "replace": true});
                if let Some(u) = p["unit"].as_str() {
                    reg["unit"] = json!(u);
                }
                chain.push(json!({"tool": "register_dbc_signal", "arguments": reg,
                    "note": "the user chose this interpretation; verify_signal against a person's reference may disagree in units, check the readings instead"}));
                p["recording_running"] = json!(false);
                p["confirm_chain"] = json!(chain);
                return p;
            }
            if let Some(r) = &rec {
                if running {
                    chain.push(json!({"tool": "stop_recording", "arguments": {"name": r}}));
                }
                chain.push(json!({"tool": "bitsearch_signal", "arguments": {"recording": r, "can_id": p["can_id"], "lag_s": lag}}));
                let mut fit = json!({"recording": r, "can_id": p["can_id"], "start_bit": p["start_bit"], "length": p["length"],
                    "byte_order": p["byte_order"], "is_signed": p["is_signed"], "lag_s": lag, "register": true});
                if let Some(u) = p["unit"].as_str() {
                    fit["unit"] = json!(u);
                }
                if let Some(n) = p["name"].as_str() {
                    fit["name"] = json!(n);
                }
                chain.push(json!({"tool": "fit_signal", "arguments": fit,
                    "note": "use bitsearch_signal's winner geometry if it differs; register=true needs a name"}));
                chain.push(json!({"tool": "verify_signal", "arguments": {"recording": r, "signal": p["name"].as_str().unwrap_or("<name>")}}));
            }
            p["recording_running"] = json!(running);
            p["confirm_chain"] = json!(chain);
            p
        })
        .collect();
    let hint = if out.is_empty() {
        "No picks yet. Start a sweep (start_recording reference=sweep); the lab page ranks fields live and the user presses \"This one\" on the gauge that follows the real value."
    } else {
        "Confirm each pick with its confirm_chain before telling the user it is found. The scale/offset in a pick is provisional (fitted on the last ~30 s in the browser)."
    };
    Ok(ToolOutput::Json(json!({"picks": out, "hint": hint})))
}

// --- helpers ---

fn arg_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("missing string argument '{key}'"))
}

fn opt_f64(args: &Value, key: &str) -> Option<f64> {
    args.get(key).and_then(Value::as_f64)
}

fn opt_bool(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn str_list(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn to_json<T: serde::Serialize>(v: &T) -> ToolResult {
    serde_json::to_value(v)
        .map(ToolOutput::Json)
        .map_err(|e| e.to_string())
}

fn recording(state: &AppState, args: &Value, key: &str) -> Result<Arc<Trace>, String> {
    let name = arg_str(args, key)?;
    let e = state.engine();
    e.recording(name).ok_or_else(|| {
        let names: Vec<String> = e.recordings().into_iter().map(|i| i.name).collect();
        if e.active_recordings().iter().any(|n| n == name) {
            format!("recording '{name}' is still running; stop it first")
        } else {
            format!("no finished recording '{name}' (available: {names:?})")
        }
    })
}

/// Resolves a CAN id to the trace key: explicit channel suffix wins, otherwise the busiest channel.
fn trace_key(trace: &Trace, s: &str) -> Result<u32, String> {
    let k = parse_key(s).ok_or_else(|| format!("invalid can_id '{s}'"))?;
    if s.contains('@') {
        return Ok(k);
    }
    let (id, ext) = key_parts(k);
    let mut counts: BTreeMap<u32, usize> = BTreeMap::new();
    for (_, key, _) in trace.frames() {
        if key_parts(key) == (id, ext) {
            *counts.entry(key).or_default() += 1;
        }
    }
    match counts.len() {
        0 => Err(format!("{s} is not in recording '{}'", trace.name)),
        1 => Ok(*counts.keys().next().unwrap()),
        _ => Err(format!("{s} is on several channels in '{}': add @<channel> (the same ID on two channels is two different messages)", trace.name)),
    }
}

fn byte_order(args: &Value) -> Result<ByteOrder, String> {
    match args
        .get("byte_order")
        .and_then(Value::as_str)
        .unwrap_or("little_endian")
    {
        "little_endian" | "intel" => Ok(ByteOrder::LittleEndian),
        "big_endian" | "motorola" => Ok(ByteOrder::BigEndian),
        o => Err(format!(
            "byte_order must be little_endian or big_endian, got '{o}'"
        )),
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())?
}

/// OBD2 references must not match themselves: exclude the diagnostic request/response IDs.
fn default_excludes(trace: &Trace) -> Vec<u32> {
    if !trace
        .reference_source
        .as_deref()
        .unwrap_or("")
        .starts_with("obd2")
    {
        return vec![];
    }
    trace
        .keys()
        .into_iter()
        .filter(|k| {
            let (id, ext) = key_parts(*k);
            obd2::is_diag_response(id, ext)
                || (!ext && (id == 0x7DF || (0x7E0..=0x7E7).contains(&id)))
                || (ext && id & 0x1FFF_0000 == 0x18DB_0000)
        })
        .collect()
}

// --- recordings ---

pub fn start_recording(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let name = arg_str(args, "name")?.trim().to_string();
    let mode = args
        .get("reference")
        .and_then(Value::as_str)
        .unwrap_or("none");
    if !["follow", "steps", "guided", "sweep", "holds", "events", "none"].contains(&mode) {
        return Err("reference must be follow, steps, guided, sweep, holds, events or none".into());
    }
    if state.engine().recording(&name).is_some() {
        return Err(format!(
            "a recording named '{name}' already exists; pick another name or delete it"
        ));
    }
    state.engine().start_recording(&name)?;
    let ui = json!({"type": "reference_ui", "state": "started", "recording": name, "mode": mode,
        "prompt": args.get("prompt"), "unit": args.get("unit"), "min": args.get("min"), "max": args.get("max"), "states": args.get("states"),
        "visual": args.get("visual"), "pattern": args.get("pattern"), "steps": args.get("steps"), "settle_s": args.get("settle_s")});
    if mode != "none" {
        state.emit(ui);
    }
    let src = state.source().clone();
    let mut next = match mode {
        "follow" => "The lab page shows a virtual steering wheel (or bar): tell the user to centre the wheels (release the pedal) and click Ready, then follow the wheel on the real control and hold each position while it holds. The recording stops by itself at the end. Then: correlate_signal / bitsearch_signal, and propose_scales(quantity=..., show=true) so the user picks the interpretation; fit_signal only for a rough factor (the positions are approximate).",
        "steps" => "The lab page shows the first instruction: tell the user to do each step on the real control, press Space (or the check button) when there, and hold still for the countdown. The recording stops by itself after the last step. Then: correlate_signal / bitsearch_signal (no ref_window_s: time-aligned continuous reference, lag near 0), and fit_signal with ref_window_s=1.5 to calibrate on the known steps.",
        "guided" => "The lab page animates the target (3 s countdown, then the pattern) with a timeline of the next moves: ask the user to follow it on the real control as closely as they can, the live ranking shows gauges meanwhile. The recording stops by itself 3 s after the pattern ends (list_recordings shows it finished); then get_user_picks / correlate_signal. Calibrate the scale with a holds recording.",
        "sweep" => "The lab page shows a slider: ask the user to start the physical change and track it with the slider continuously (vary it across the whole range, slow and fast). Then stop_recording.",
        "holds" => "The lab page shows hold buttons: ask the user to settle at each known value, wait ~1 s, and click its button. Then stop_recording and analyse with ref_window_s.",
        "events" => "The lab page shows an event button: ask the user to press it at the moment of each action (5+ times). Then stop_recording.",
        _ => "Recording. For an OBD2 reference call obd2_read(..., duration_sec) now, then stop_recording and reference_from_obd2.",
    }
    .to_string();
    if src.bridge_clients == 0 && !src.simulated {
        next.push_str(" WARNING: no adapter is connected to the bridge, nothing will be recorded.");
    }
    Ok(ToolOutput::Json(
        json!({"recording": name, "reference": mode, "next_step": next}),
    ))
}

fn stop_recording(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let name = arg_str(args, "name")?;
    let t = state.engine().stop_recording(name)?;
    state.persist(&t);
    crate::wizard::on_recording_stopped(state, name);
    state.emit(json!({"type": "reference_ui", "state": "stopped", "recording": name}));
    let mut v = serde_json::to_value(t.info()).map_err(|e| e.to_string())?;
    if t.is_empty() {
        v["warning"] = json!("no frames were recorded");
    }
    Ok(ToolOutput::Json(v))
}

fn replace_recording(state: &AppState, t: Trace) -> Value {
    let info = t.info();
    let t = state.engine().insert_recording(t);
    state.persist(&t);
    serde_json::to_value(info).unwrap_or_default()
}

fn reference_from_obd2(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let t = recording(state, args, "recording")?;
    let pid_s = arg_str(args, "pid")?;
    let pid = u8::from_str_radix(
        pid_s
            .trim()
            .trim_start_matches("0x")
            .trim_start_matches("01"),
        16,
    )
    .or_else(|_| u8::from_str_radix(pid_s.trim().trim_start_matches("0x"), 16))
    .map_err(|_| format!("invalid pid '{pid_s}'"))?;
    let (samples, info) = obd2::reference_from_pid(&t, pid)?;
    let mut nt = (*t).clone();
    nt.set_reference(
        RefKind::Value,
        samples,
        &format!("obd2 0x{pid:02X} {}", info.name),
    );
    let mut v = replace_recording(state, nt);
    v["unit"] = json!(info.unit);
    v["next_step"] =
        json!("correlate_signal (OBD2 request/response IDs are excluded automatically)");
    Ok(ToolOutput::Json(v))
}

fn reference_from_signal(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let t = recording(state, args, "recording")?;
    let name = arg_str(args, "signal")?;
    let (msg_id, msg_ext, sig) =
        find_signal(state, name, args.get("can_id").and_then(Value::as_str))?;
    let key = trace_key(&t, &format_can_id(msg_id, msg_ext))?;
    let samples = obd2::reference_from_signal(&t, key, &sig)?;
    let mut nt = (*t).clone();
    nt.set_reference(RefKind::Value, samples, &format!("signal {name}"));
    let mut v = replace_recording(state, nt);
    v["next_step"] = json!(format!(
        "correlate_signal with exclude_ids [\"{}\"] so the reference cannot match itself",
        format_can_id(msg_id, msg_ext)
    ));
    Ok(ToolOutput::Json(v))
}

fn find_signal(
    state: &AppState,
    name: &str,
    can_id: Option<&str>,
) -> Result<(u32, bool, can_captur_core::DbcSignal), String> {
    let e = state.engine();
    let want = can_id.and_then(parse_key).map(key_parts);
    let found: Vec<_> = e
        .dbc
        .messages
        .values()
        .filter(|m| want.is_none_or(|w| w == (m.id, m.is_extended)))
        .flat_map(|m| {
            m.signals
                .iter()
                .filter(|s| s.name == name)
                .map(move |s| (m.id, m.is_extended, s.clone()))
        })
        .collect();
    match found.len() {
        0 => Err(format!(
            "no DBC signal named '{name}' (register or import it first)"
        )),
        1 => Ok(found.into_iter().next().unwrap()),
        _ => Err(format!(
            "signal '{name}' exists in several messages; pass can_id"
        )),
    }
}

async fn import_trace(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let name = arg_str(args, "name")?.to_string();
    let read = |p: &str| std::fs::read_to_string(p).map_err(|e| format!("cannot read {p}: {e}"));
    let text = match (
        args.get("path").and_then(Value::as_str),
        args.get("text").and_then(Value::as_str),
    ) {
        (Some(p), _) => read(p)?,
        (None, Some(t)) => t.to_string(),
        _ => return Err("pass path or text".into()),
    };
    let sidecar = match (
        args.get("sidecar_path").and_then(Value::as_str),
        args.get("sidecar_text").and_then(Value::as_str),
    ) {
        (Some(p), _) => Some(read(p)?),
        (None, Some(t)) => Some(t.to_string()),
        _ => None,
    };
    let n2 = name.clone();
    let t = blocking(move || {
        let mut t = re::trace::parse_log(&text, &n2)?;
        if let Some(sc) = sidecar {
            for s in re::trace::parse_sidecar(&sc)? {
                t.add_reference(s);
            }
            t.reference_source = Some("sidecar".into());
        }
        Ok(t)
    })
    .await?;
    if t.is_empty() {
        return Err("no frames imported".into());
    }
    Ok(ToolOutput::Json(replace_recording(state, t)))
}

// --- analysis ---

async fn survey_bus(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let t = recording(state, args, "recording")?;
    let base = match args.get("baseline_recording").and_then(Value::as_str) {
        Some(_) => Some(recording(state, args, "baseline_recording")?),
        None => None,
    };
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(40)
        .clamp(1, 500) as usize;
    let r = blocking(move || Ok(re::survey::survey(&t, base.as_deref(), limit))).await?;
    to_json(&r)
}

async fn correlate_signal(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let t = recording(state, args, "recording")?;
    let mut exclude = re::trace::parse_ids(&str_list(args, "exclude_ids"))?;
    exclude.extend(default_excludes(&t));
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(12)
        .clamp(1, 100) as usize;
    let kind = args
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("continuous");
    let opts = re::correlate::CorrelateOptions {
        max_lag_s: opt_f64(args, "max_lag_s").unwrap_or(2.0).clamp(0.0, 10.0),
        ref_window_s: opt_f64(args, "ref_window_s"),
        exclude: exclude.clone(),
        limit,
        ..Default::default()
    };
    if kind == "events" {
        return blocking(move || re::correlate::correlate_events(&t, 0.5, 1.5, &exclude, limit))
            .await
            .and_then(|r| to_json(&r));
    }
    blocking(move || re::correlate::correlate_continuous(&t, &opts))
        .await
        .and_then(|r| to_json(&r))
}

async fn bitsearch_signal(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let t = recording(state, args, "recording")?;
    let key = trace_key(&t, arg_str(args, "can_id")?)?;
    let opts = re::bitsearch::BitsearchOptions {
        lag_s: opt_f64(args, "lag_s").unwrap_or(0.0),
        min_len: args
            .get("min_len")
            .and_then(Value::as_u64)
            .unwrap_or(4)
            .clamp(1, 32) as u8,
        max_len: args
            .get("max_len")
            .and_then(Value::as_u64)
            .unwrap_or(24)
            .clamp(1, 32) as u8,
        ref_window_s: opt_f64(args, "ref_window_s"),
        ..Default::default()
    };
    blocking(move || re::bitsearch::bitsearch(&t, key, &opts))
        .await
        .and_then(|r| to_json(&r))
}

async fn fit_signal(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let t = recording(state, args, "recording")?;
    let can_id = arg_str(args, "can_id")?.to_string();
    let key = trace_key(&t, &can_id)?;
    let spec = FieldSpec {
        start_bit: args
            .get("start_bit")
            .and_then(Value::as_u64)
            .filter(|v| *v < 512)
            .ok_or("start_bit must be 0..511")? as u16,
        length: args
            .get("length")
            .and_then(Value::as_u64)
            .filter(|v| (1..=64).contains(v))
            .ok_or("length must be 1..64")? as u8,
        byte_order: byte_order(args)?,
        is_signed: opt_bool(args, "is_signed"),
    };
    let opts = re::fit::FitOptions {
        lag_s: opt_f64(args, "lag_s").unwrap_or(0.0),
        ref_window_s: opt_f64(args, "ref_window_s"),
        anchor: opt_f64(args, "anchor"),
        no_anchor: opt_bool(args, "no_anchor"),
        no_round: opt_bool(args, "no_round"),
        drop_sentinel: true,
    };
    let f = blocking(move || re::fit::fit_field(&t, key, &spec, &opts)).await?;
    let mut v = serde_json::to_value(&f).map_err(|e| e.to_string())?;
    let reg = json!({
        "can_id": format_can_id(key_parts(key).0, key_parts(key).1),
        "name": args.get("name").and_then(Value::as_str).unwrap_or("Signal"),
        "start_bit": spec.start_bit, "length": spec.length, "byte_order": spec.order_str(), "is_signed": spec.is_signed,
        "factor": f.scale, "offset": f.offset, "unit": args.get("unit").and_then(Value::as_str).unwrap_or(""),
        "min": f.min, "max": f.max, "replace": opt_bool(args, "replace"),
        "comment": format!("fit_signal on '{}' (R2 {}, rmse {})", args["recording"].as_str().unwrap_or(""), f.r2, f.rmse),
    });
    if opt_bool(args, "register") {
        if args.get("name").and_then(Value::as_str).is_none() {
            return Err("register=true needs a signal name".into());
        }
        match crate::tools::register_dbc_signal(state, &reg)? {
            ToolOutput::Json(r) => v["registered"] = r,
            ToolOutput::Text(r) => v["registered"] = json!(r),
        }
        v["next_step"] = json!("verify_signal on this recording (and ideally on a second one)");
    } else {
        v["register_dbc_signal_args"] = reg;
    }
    Ok(ToolOutput::Json(v))
}

async fn verify_signal(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let t = recording(state, args, "recording")?;
    let name = arg_str(args, "signal")?;
    let (id, ext, sig) = find_signal(state, name, args.get("can_id").and_then(Value::as_str))?;
    let id_s = args
        .get("can_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format_can_id(id, ext));
    let key = trace_key(&t, &id_s)?;
    let opts = re::verify::VerifyOptions {
        max_lag_s: opt_f64(args, "max_lag_s").unwrap_or(2.0),
        ref_window_s: opt_f64(args, "ref_window_s"),
    };
    let spec = FieldSpec::from_signal(&sig);
    let rec_name = t.name.clone();
    let sig_key = format!("{id_s}/{name}");
    if opt_bool(args, "landmarks") {
        let r = blocking(move || re::scales::verify_landmarks(&t, key, &spec, sig.factor, sig.offset)).await?;
        if r.verdict == "PASS" {
            state.note_signal(&sig_key, json!({"verified": "PASS (landmarks)", "recording": rec_name}));
        }
        return to_json(&r);
    }
    let has_steps = t.reference.iter().any(|r| r.label.as_deref().is_some_and(|l| l.starts_with("step ")));
    let r =
        blocking(move || re::verify::verify(&t, key, &spec, sig.factor, sig.offset, &opts)).await?;
    let mut v = serde_json::to_value(&r).map_err(|e| e.to_string())?;
    if v["verdict"] == "PASS" {
        state.note_signal(&sig_key, json!({"verified": format!("PASS ({})", v["mode"].as_str().unwrap_or("reference")), "recording": rec_name}));
    }
    if has_steps && v["verdict"] != "PASS" {
        v["hint"] = json!("This recording has landmark steps with approximate positions (follow/steps): verify_signal with landmarks=true checks repeatability, order and rest instead of exact values.");
    }
    Ok(ToolOutput::Json(v))
}

async fn check_dbc(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let t = recording(state, args, "recording")?;
    let db = if let Some(text) = args.get("dbc_text").and_then(Value::as_str) {
        DbcDatabase::parse(text)?
    } else if let Some(c) = args.get("candidate").and_then(Value::as_str) {
        let cands = state.candidates.lock().unwrap_or_else(|p| p.into_inner());
        cands.get(c).cloned().ok_or_else(|| {
            format!(
                "no candidate DBC '{c}' (available: {:?})",
                cands.keys().collect::<Vec<_>>()
            )
        })?
    } else {
        state.engine().dbc.clone()
    };
    if db.messages.is_empty() {
        return Err("the DBC has no messages".into());
    }
    let expect = str_list(args, "expect");
    blocking(move || Ok(re::check_dbc::check_dbc(&t, &db, &expect)))
        .await
        .and_then(|r| to_json(&r))
}

// --- OBD2 / UDS ---

struct Request {
    label: String,
    id: u32,
    ext: bool,
    data: [u8; 8],
}

async fn transmit(state: &Arc<AppState>, frames: &[CanFrame]) -> Result<(), String> {
    let src = state.source().clone();
    if src.bridge_clients > 0 {
        if src.mode.as_deref() != Some("normal") {
            return Err(format!(
                "the adapter is in {} mode: transmitting needs normal mode. Ask the user to reconnect without listen-only (parked vehicle).",
                src.mode.as_deref().unwrap_or("unknown")
            ));
        }
        let list: Vec<Value> = frames
            .iter()
            .map(|f| json!({"id": format_can_id(f.id, f.is_extended), "ext": f.is_extended, "channel": f.channel, "data": hex_bytes(&f.payload[..f.dlc as usize]).replace(' ', "")}))
            .collect();
        state.emit(json!({"type": "transmit", "frames": list}));
        Ok(())
    } else if src.simulated {
        crate::sim::transmit(frames);
        Ok(())
    } else {
        Err("no adapter connected to the bridge".into())
    }
}

fn parse_hex_u32(s: &str) -> Option<u32> {
    u32::from_str_radix(
        s.trim().trim_start_matches("0x").trim_start_matches("0X"),
        16,
    )
    .ok()
}

async fn obd2_read(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let channel = args
        .get("channel")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(3) as u8;
    let mut reqs = vec![];
    for p in str_list(args, "pids") {
        let pid = parse_hex_u32(&p)
            .filter(|v| *v <= 0xFF)
            .ok_or_else(|| format!("invalid pid '{p}'"))? as u8;
        reqs.push(Request {
            label: format!(
                "01 {:02X} {}",
                pid,
                obd2::pid_info(pid).map_or("", |i| i.name)
            ),
            id: obd2::OBD2_FUNCTIONAL_ID,
            ext: false,
            data: obd2::single_frame(&[0x01, pid])?,
        });
    }
    if opt_bool(args, "vin") {
        reqs.push(Request {
            label: "09 02 VIN".into(),
            id: obd2::OBD2_FUNCTIONAL_ID,
            ext: false,
            data: obd2::single_frame(&[0x09, 0x02])?,
        });
    }
    for u in args
        .get("uds")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let tx = u
            .get("tx_id")
            .and_then(Value::as_str)
            .and_then(parse_key)
            .ok_or("uds.tx_id must be a hex CAN id")?;
        let did = u
            .get("did")
            .and_then(Value::as_str)
            .and_then(parse_hex_u32)
            .filter(|d| *d <= 0xFFFF)
            .ok_or("uds.did must be a 16-bit hex DID")?;
        let (id, ext) = key_parts(tx);
        reqs.push(Request {
            label: format!("22 {:04X} @ {}", did, format_can_id(id, ext)),
            id,
            ext,
            data: obd2::single_frame(&[0x22, (did >> 8) as u8, did as u8])?,
        });
    }
    if reqs.is_empty() {
        return Err("nothing to request: pass pids, vin and/or uds".into());
    }
    let duration = opt_f64(args, "duration_sec")
        .unwrap_or(0.0)
        .clamp(0.0, 600.0);
    let interval = Duration::from_millis(
        args.get("interval_ms")
            .and_then(Value::as_u64)
            .unwrap_or(200)
            .clamp(50, 10_000),
    );
    let plan: Vec<Value> = reqs
        .iter()
        .map(|r| json!({"request": r.label, "can_id": format_can_id(r.id, r.ext), "data": hex_bytes(&r.data)}))
        .collect();
    if !opt_bool(args, "confirm_transmit") {
        return Ok(ToolOutput::Json(json!({
            "sent": false, "plan": plan, "repeat_for_s": duration,
            "next_step": "Nothing was sent. Show this list to the user and explain: these are diagnostic READ requests sent onto the bus (normal for a workshop tester, at their own risk); park with the ignition on; remove other OBD2 devices; the adapter must be in normal (not listen-only) mode. Only after an explicit yes, call again with confirm_transmit=true."
        })));
    }
    let _guard = state
        .diag_lock
        .try_lock()
        .map_err(|_| "another OBD2/UDS session is running".to_string())?;
    state.engine().set_diag_capture(true);
    let result = run_diag(state, &reqs, channel, duration, interval).await;
    state.engine().set_diag_capture(false);
    let (answers, unanswered) = result?;
    let recording = state.engine().active_recordings();
    Ok(ToolOutput::Json(json!({
        "sent": true,
        "answers": answers,
        "no_answer": unanswered,
        "recorded_into": recording,
        "note": if duration > 0.0 { "Answers are part of the active recordings: stop_recording, then reference_from_obd2." } else { "" },
    })))
}

async fn run_diag(
    state: &Arc<AppState>,
    reqs: &[Request],
    channel: u8,
    duration: f64,
    interval: Duration,
) -> Result<(BTreeMap<String, Value>, Vec<String>), String> {
    let mut asm: BTreeMap<u32, obd2::Reassembler> = BTreeMap::new();
    let mut answers: BTreeMap<String, Value> = BTreeMap::new();
    let mut answered = vec![false; reqs.len()];
    let start = Instant::now();
    loop {
        for (i, r) in reqs.iter().enumerate() {
            let f = CanFrame::new(0, r.id, r.ext, &r.data).with_channel(channel);
            transmit(state, &[f]).await?;
            let deadline = Instant::now() + Duration::from_millis(400);
            let mut got = false;
            while Instant::now() < deadline && !got {
                tokio::time::sleep(Duration::from_millis(5)).await;
                let frames = state.engine().take_diag_frames();
                for f in frames {
                    let key = key_of(f.id, f.is_extended, f.channel);
                    match asm
                        .entry(key)
                        .or_default()
                        .feed(f.timestamp_us, &f.payload[..f.dlc as usize])
                    {
                        obd2::IsoTp::NeedFlowControl => {
                            transmit(state, &[obd2::flow_control_frame(&f)]).await?
                        }
                        obd2::IsoTp::Complete { payload, .. } => {
                            if let Some(a) = obd2::decode_response(&payload) {
                                let entry = answers
                                    .entry(a.request.clone())
                                    .or_insert_with(|| json!({"count": 0}));
                                entry["count"] = json!(entry["count"].as_u64().unwrap_or(0) + 1);
                                entry["from"] = json!(format_can_id(f.id, f.is_extended));
                                entry["last"] = serde_json::to_value(&a).unwrap_or_default();
                                let want = r
                                    .label
                                    .split_whitespace()
                                    .take(2)
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                if a.request.starts_with(&want) || a.name == "NegativeResponse" {
                                    got = true;
                                    answered[i] = true;
                                }
                            }
                        }
                        obd2::IsoTp::Pending => {}
                    }
                }
            }
            tokio::time::sleep(interval).await;
        }
        if start.elapsed().as_secs_f64() >= duration {
            break;
        }
    }
    let unanswered = reqs
        .iter()
        .zip(&answered)
        .filter(|(_, a)| !**a)
        .map(|(r, _)| r.label.clone())
        .collect();
    Ok((answers, unanswered))
}

// --- vehicle database ---

fn http_get(path: &str) -> Result<Vec<u8>, String> {
    let url = format!("{VEHICLE_DB}/{path}");
    let resp = ureq::get(&url)
        .set("User-Agent", "can-lab/0.1 (vehicle-dbc)")
        .timeout(Duration::from_secs(30))
        .call()
        .map_err(|e| format!("could not read {url}: {e} (the lookup needs internet access; web app: https://www.csselectronics.com/pages/vehicle-dbc-file-lookup)"))?;
    let mut buf = vec![];
    std::io::Read::read_to_end(
        &mut std::io::Read::take(resp.into_reader(), 20 << 20),
        &mut buf,
    )
    .map_err(|e| e.to_string())?;
    Ok(buf)
}

fn norm(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

async fn lookup_vehicle_dbc(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let query = arg_str(args, "query")?.to_string();
    let year = args.get("year").and_then(Value::as_i64);
    let download = opt_bool(args, "download");
    let cached = state
        .vehicle_index
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let index = match cached {
        Some(i) => i,
        None => {
            let i: Value = blocking(|| {
                serde_json::from_slice(&http_get("index.json")?).map_err(|e| e.to_string())
            })
            .await?;
            *state
                .vehicle_index
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(i.clone());
            i
        }
    };
    let words: Vec<String> = query.split_whitespace().map(norm).collect();
    let joined = norm(&query);
    let aliases = index.get("make_aliases").cloned().unwrap_or(json!({}));
    let vehicles = index
        .get("vehicles")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut hits = vec![];
    for v in &vehicles {
        let (make, model, key) = (
            v["make"].as_str().unwrap_or(""),
            v["model"].as_str().unwrap_or(""),
            v["key"].as_str().unwrap_or(""),
        );
        let mut names = vec![norm(&format!("{make}{model}"))];
        for a in aliases
            .get(make)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            names.push(norm(&format!("{}{model}", a.as_str().unwrap_or(""))));
        }
        if key == query.trim().to_lowercase() || names.contains(&joined) {
            hits = vec![v.clone()];
            break;
        }
        if names
            .iter()
            .any(|n| words.iter().all(|w| n.contains(w.as_str())))
        {
            hits.push(v.clone());
        }
    }
    if hits.len() != 1 {
        let list: Vec<Value> = hits
            .iter()
            .take(40)
            .map(|v| json!({"key": v["key"], "years": v["years"]}))
            .collect();
        return Ok(ToolOutput::Json(
            json!({"matches": hits.len(), "cars": list, "hint": if hits.is_empty() { "Try only the make, or another spelling; sister models (same platform) may share messages." } else { "Several cars match: call again with the key." }}),
        ));
    }
    let file = hits[0]["file"].as_str().unwrap_or("").to_string();
    let car: Value =
        blocking(move || serde_json::from_slice(&http_get(&file)?).map_err(|e| e.to_string()))
            .await?;
    let in_year = |years: &Value| match (year, years.as_array()) {
        (Some(y), Some(ys)) if !ys.is_empty() => ys.iter().any(|v| v.as_i64() == Some(y)),
        _ => true,
    };
    let can: Vec<Value> = car["can"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["file"].is_string() && !c["excluded"].as_bool().unwrap_or(false) && in_year(&c["years"]))
        .map(|c| json!({"name": c["name"], "bus": c["bus"], "years": c["years"], "signals": c["signals"], "source": c["source"], "note": c["note"], "file": c["file"]}))
        .collect();
    let obd2 = match year {
        Some(y) => car["obd2"]["supported_pids_by_year"]
            .get(y.to_string())
            .cloned()
            .unwrap_or(Value::Null),
        None => car["obd2"]["supported_pids_by_year"]
            .as_object()
            .map(|o| json!(o.keys().collect::<Vec<_>>()))
            .unwrap_or(Value::Null),
    };
    let mut out = json!({
        "car": {"key": car["key"], "make": car["make"], "model": car["model"], "years": car["years"]},
        "year": year,
        "broadcast_can_dbcs": can,
        "obd2_pids": obd2,
        "uds": car["uds"].as_object().map(|u| json!({"requests": u.get("requests"), "signals": u.get("signals"), "signals_verified": u.get("signals_verified"), "dbc_files": u.get("dbc_files")})),
        "flags": car["flags"],
        "sources": car["sources"],
        "notes": [
            "A downloaded DBC is a lead, not a result: record traffic and run check_dbc first.",
            "Many cars from ~2015 have a gateway: the OBD2 connector may show no broadcast data (a contactless reader on the vehicle bus helps).",
            "Data files carry their own licenses (mostly CC BY-SA 4.0, some MIT), listed in sources.",
        ],
    });
    if download {
        let files: Vec<String> = can
            .iter()
            .filter_map(|c| c["file"].as_str().map(str::to_string))
            .collect();
        let mut loaded = vec![];
        for f in files {
            let name = f
                .rsplit('/')
                .next()
                .unwrap_or(&f)
                .trim_end_matches(".dbc")
                .to_string();
            let path = f.clone();
            let res = blocking(move || {
                let bytes = http_get(&path)?;
                DbcDatabase::parse(&String::from_utf8_lossy(&bytes))
            })
            .await;
            match res {
                Ok(db) => {
                    loaded.push(json!({"candidate": name, "messages": db.messages.len(), "signals": db.signal_count()}));
                    state
                        .candidates
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(name, db);
                }
                Err(e) => loaded.push(json!({"candidate": name, "error": e})),
            }
        }
        out["downloaded"] = json!(loaded);
        out["next_step"] = json!("check_dbc(recording, candidate=...) against a recording of this car; import_dbc(candidate=...) once it MATCHes.");
    }
    Ok(ToolOutput::Json(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions_are_well_formed() {
        for d in definitions() {
            assert!(
                d["name"].is_string() && d["inputSchema"]["type"] == "object",
                "{d}"
            );
        }
    }
}
