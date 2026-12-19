//! The lab's own "find a signal" wizard: extends the active vehicle profile without an assistant
//! in the loop. Start: a follow recording (steering wheel or pedal) or a sweep (anything else).
//! When the page reports the pattern done, the recording stops and the analysis runs: the best
//! carrier (correlate), its exact field (bitsearch, low bits judged on the bus) and the scale
//! interpretations (propose_scales, shown as cards). The user's choice is registered in the active
//! profile and verified (landmarks for follow, the reference for a sweep), and the profile notes
//! where the signal came from. Progress goes to the pages as `{"type":"wizard",...}` events.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::state::AppState;
use crate::tools::{self, ToolOutput};

#[derive(Debug, Clone)]
pub struct Wizard {
    pub recording: String,
    pub control: String,
    pub name: String,
    pub quantity: String,
    pub unit: String,
    pub reference: &'static str,
    pub can_id: Option<String>,
    /// The field the analysis located: (can_id, start_bit, length, byte_order, is_signed).
    pub field: Option<(String, u64, u64, String, bool)>,
}

async fn tool(state: &Arc<AppState>, name: &str, args: Value) -> Result<Value, String> {
    match tools::call(state, name, &args).await {
        Some(Ok(ToolOutput::Json(v))) => Ok(v),
        Some(Ok(ToolOutput::Text(t))) => Ok(json!({"text": t})),
        Some(Err(e)) => Err(e),
        None => Err(format!("no tool {name}")),
    }
}

fn progress(state: &AppState, stage: &str, extra: Value) {
    let mut v = json!({"type": "wizard", "stage": stage});
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        for (k, x) in e {
            o.insert(k.clone(), x.clone());
        }
    }
    state.emit(v);
}

/// `{control: steering|accelerator|brake|other, name, can_id?, unit?, min?, max?}`: starts the recording.
pub fn start(state: &Arc<AppState>, b: &Value) -> Result<Value, String> {
    if state.active_profile().is_none() {
        return Err("create or choose a vehicle profile first: the signal goes into it".into());
    }
    if state.wizard.lock().unwrap_or_else(|p| p.into_inner()).is_some() {
        return Err("a wizard run is in progress (cancel it first)".into());
    }
    let control = b["control"].as_str().unwrap_or("other").to_string();
    let name = b["name"].as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or("name the signal (e.g. SteeringAngle)")?.to_string();
    if !can_captur_core::dbc::is_valid_identifier(&name) {
        return Err(format!("'{name}' is not a valid DBC signal name (letters, digits, _)"));
    }
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let recording = format!("find-{}-{stamp}", name.to_lowercase());
    // a real car has no readout: the wheel and the pedal are drawn on a relative scale and only
    // the rest positions are known; the scale comes from the user's choice among interpretations
    let (reference, args, quantity, unit) = match control.as_str() {
        "steering" => ("follow", json!({"visual": "steering", "min": -100, "max": 100, "unit": "", "steps": steering_steps()}), "steering_angle", "deg"),
        "accelerator" | "brake" => ("follow", json!({"visual": "pedal", "min": 0, "max": 100, "unit": "%", "steps": pedal_steps()}), "pedal_percent", "%"),
        _ => ("sweep", json!({"unit": b["unit"].as_str().unwrap_or(""), "min": b["min"].as_f64().unwrap_or(0.0), "max": b["max"].as_f64().unwrap_or(100.0),
            "prompt": format!("Move the control and track it with the slider: {name}")}), "other", b["unit"].as_str().unwrap_or("")),
    };
    let mut a = args;
    a["name"] = json!(recording);
    a["reference"] = json!(reference);
    crate::re_tools::start_recording(state, &a)?;
    let w = Wizard {
        recording: recording.clone(),
        control: control.clone(),
        name: name.clone(),
        quantity: quantity.into(),
        unit: unit.into(),
        reference,
        can_id: b["can_id"].as_str().map(str::to_string),
        field: None,
    };
    *state.wizard.lock().unwrap_or_else(|p| p.into_inner()) = Some(w);
    progress(state, "recording", json!({"recording": recording, "control": control, "name": name, "reference": reference}));
    Ok(json!({"recording": recording, "reference": reference}))
}

fn steering_steps() -> Value {
    json!([
        {"say": "Centre the wheels (straight ahead)", "value": 0, "known": true},
        {"say": "Turn RIGHT to the lock", "value": 100, "known": false},
        {"say": "Back to the centre", "value": 0, "known": true},
        {"say": "A little LEFT of centre", "value": -30, "known": false},
        {"say": "Turn RIGHT to the lock", "value": 100, "known": false},
        {"say": "Turn LEFT to the lock", "value": -100, "known": false},
        {"say": "A little RIGHT of centre", "value": 35, "known": false},
        {"say": "Back to the centre", "value": 0, "known": true}
    ])
}

fn pedal_steps() -> Value {
    json!([
        {"say": "Foot off the pedal (released)", "value": 0, "known": true},
        {"say": "Press all the way down", "value": 100, "known": false},
        {"say": "Release completely", "value": 0, "known": true},
        {"say": "About half way", "value": 50, "known": false},
        {"say": "All the way down", "value": 100, "known": false},
        {"say": "A little (just touching)", "value": 20, "known": false},
        {"say": "Release completely", "value": 0, "known": true}
    ])
}

pub fn cancel(state: &Arc<AppState>) -> Value {
    let w = state.wizard.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(w) = &w {
        if state.engine().active_recordings().iter().any(|n| *n == w.recording) {
            let _ = state.engine().stop_recording(&w.recording);
        }
        progress(state, "cancelled", json!({"recording": w.recording}));
    }
    json!({"cancelled": w.map(|w| w.recording)})
}

/// The recording of the running wizard stopped: analyse it.
pub fn on_recording_stopped(state: &Arc<AppState>, recording: &str) {
    let w = state.wizard.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let Some(w) = w.filter(|w| w.recording == recording) else { return };
    let state = state.clone();
    tokio::spawn(async move {
        if let Err(e) = analyse(&state, &w).await {
            progress(&state, "failed", json!({"recording": w.recording, "error": e}));
            *state.wizard.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
    });
}

async fn analyse(state: &Arc<AppState>, w: &Wizard) -> Result<(), String> {
    progress(state, "analysing", json!({"recording": w.recording, "step": "which ID follows the control"}));
    let c = tool(state, "correlate_signal", json!({"recording": w.recording, "limit": 5, "max_lag_s": 3})).await?;
    let ranked = c["ranked"].as_array().cloned().unwrap_or_default();
    let top = ranked.first().ok_or("no field follows the control: was the adapter connected and did the control move?")?;
    let can_id = w.can_id.clone().filter(|id| ranked.iter().any(|r| r["id"] == json!(id))).unwrap_or_else(|| top["id"].as_str().unwrap_or("").to_string());
    progress(state, "analysing", json!({"recording": w.recording, "step": format!("exact field in {can_id}"), "candidates": ranked.iter().take(5).map(|r| json!({"id": r["id"], "r2": r["r2"], "spearman": r["spearman"]})).collect::<Vec<_>>()}));
    let b = tool(state, "bitsearch_signal", json!({"recording": w.recording, "can_id": can_id})).await?;
    let win = b["winner"].clone();
    if win.is_null() {
        return Err(format!("no field in {can_id} follows the control well enough"));
    }
    let field = (can_id.clone(), win["start_bit"].as_u64().unwrap_or(0), win["length"].as_u64().unwrap_or(8),
        win["byte_order"].as_str().unwrap_or("little_endian").to_string(), win["is_signed"].as_bool().unwrap_or(false));
    let r2 = win["r2"].as_f64().unwrap_or(0.0);
    if let Some(x) = state.wizard.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
        x.field = Some(field.clone());
    }
    progress(state, "analysing", json!({"recording": w.recording, "step": "scale interpretations", "field": {"can_id": field.0, "start_bit": field.1, "length": field.2, "byte_order": field.3, "is_signed": field.4, "r2": r2}, "decision": b["decision"]}));
    let p = tool(state, "propose_scales", json!({"recording": w.recording, "can_id": field.0, "start_bit": field.1, "length": field.2,
        "byte_order": field.3, "is_signed": field.4, "quantity": w.quantity, "unit": w.unit, "name": w.name, "show": true})).await?;
    progress(state, "choose", json!({"recording": w.recording, "field": {"can_id": field.0, "start_bit": field.1, "length": field.2, "byte_order": field.3, "is_signed": field.4, "r2": r2},
        "warnings": p["warnings"], "options": p["options"].as_array().map_or(0, |o| o.len())}));
    Ok(())
}

/// A scale choice arrived (the lab's "Use this"): if it is the wizard's, register and verify it.
pub fn on_scale_choice(state: &Arc<AppState>, pick: &Value) {
    let w = state.wizard.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let Some(w) = w.filter(|w| pick["recording"] == json!(w.recording)) else { return };
    let state = state.clone();
    let pick = pick.clone();
    tokio::spawn(async move {
        match finish(&state, &w, &pick).await {
            Ok(v) => progress(&state, "done", v),
            Err(e) => progress(&state, "failed", json!({"recording": w.recording, "error": e})),
        }
        *state.wizard.lock().unwrap_or_else(|p| p.into_inner()) = None;
    });
}

async fn finish(state: &Arc<AppState>, w: &Wizard, pick: &Value) -> Result<Value, String> {
    let (can_id, sb, len, order, signed) = w.field.clone().ok_or("the field was not located")?;
    let factor = pick["factor"].as_f64().ok_or("no factor")?;
    let offset = pick["offset"].as_f64().unwrap_or(0.0);
    let n = 2f64.powi(len as i32);
    let (rmin, rmax) = if signed { (-n / 2.0, n / 2.0 - 1.0) } else { (0.0, n - 1.0) };
    let (a, b) = (factor * rmin + offset, factor * rmax + offset);
    let reg = tool(state, "register_dbc_signal", json!({"can_id": can_id, "name": w.name, "start_bit": sb, "length": len, "byte_order": order,
        "is_signed": signed, "factor": factor, "offset": offset, "unit": w.unit, "min": a.min(b), "max": a.max(b), "replace": true,
        "comment": format!("lab wizard ({} run '{}'), scale x{factor} chosen by the user", w.reference, w.recording)})).await?;
    let verify = if w.reference == "follow" {
        tool(state, "verify_signal", json!({"recording": w.recording, "signal": w.name, "can_id": can_id, "landmarks": true})).await?
    } else {
        tool(state, "verify_signal", json!({"recording": w.recording, "signal": w.name, "can_id": can_id})).await?
    };
    let verdict = verify["verdict"].as_str().unwrap_or("UNCONFIRMED").to_string();
    state.note_signal(&format!("{can_id}/{}", w.name), json!({"method": format!("lab wizard: {} ({})", w.reference, w.control), "recording": w.recording,
        "verified": if verdict == "PASS" { json!(format!("PASS ({})", verify["mode"].as_str().unwrap_or(""))) } else { json!(format!("UNCONFIRMED: {}", verify["reasons"].as_array().map(|r| r.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; ")).unwrap_or_default())) },
        "field": format!("{sb}|{len} {order} {}", if signed { "signed" } else { "unsigned" }), "factor": factor, "offset": offset, "unit": w.unit}));
    Ok(json!({"recording": w.recording, "signal": w.name, "can_id": can_id, "registered": reg["registered"], "current_value": reg["current_value"],
        "verdict": verdict, "checks": verify["checks"], "reasons": verify["reasons"]}))
}
