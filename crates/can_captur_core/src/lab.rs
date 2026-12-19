//! The lab's engine behind one JSON interface: `Lab::call(tool, args) -> result`. The browser
//! runs it in a Web Worker (wasm, `wasm::LabCore`), so traffic analysis, recordings, field search,
//! scale interpretations, verification and DBC editing all happen in the page; the embedded
//! assistant calls the same tools. Native builds use it too (tests).
//!
//! Frames come in with page-clock timestamps (microseconds), and so do reference samples, so a
//! recording's frames and its reference share one clock.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::dbc::{default_message_name, is_valid_identifier, ByteOrder, DbcDatabase, DbcSignal};
use crate::engine::Engine;
use crate::frame::{format_can_id, key_parts, parse_can_id, parse_key, CanFrame};
use crate::re::{self, field::FieldSpec, trace::Trace, RefKind, RefSample};

pub struct Lab {
    pub engine: Engine,
}

impl Default for Lab {
    fn default() -> Self {
        Self::new()
    }
}

type R = Result<Value, String>;

fn s<'a>(a: &'a Value, k: &str) -> Result<&'a str, String> {
    a.get(k).and_then(Value::as_str).ok_or_else(|| format!("missing string argument '{k}'"))
}
fn f(a: &Value, k: &str) -> Option<f64> {
    a.get(k).and_then(Value::as_f64)
}
fn b(a: &Value, k: &str) -> bool {
    a.get(k).and_then(Value::as_bool).unwrap_or(false)
}
fn u(a: &Value, k: &str, d: u64) -> u64 {
    a.get(k).and_then(Value::as_u64).unwrap_or(d)
}
fn to<T: serde::Serialize>(v: &T) -> R {
    serde_json::to_value(v).map_err(|e| e.to_string())
}
fn order(a: &Value) -> Result<ByteOrder, String> {
    match a.get("byte_order").and_then(Value::as_str).unwrap_or("little_endian") {
        "little_endian" | "intel" => Ok(ByteOrder::LittleEndian),
        "big_endian" | "motorola" => Ok(ByteOrder::BigEndian),
        o => Err(format!("byte_order must be little_endian or big_endian, got '{o}'")),
    }
}
fn spec(a: &Value) -> Result<FieldSpec, String> {
    Ok(FieldSpec {
        start_bit: a.get("start_bit").and_then(Value::as_u64).filter(|v| *v < 512).ok_or("start_bit must be 0..511")? as u16,
        length: a.get("length").and_then(Value::as_u64).filter(|v| (1..=64).contains(v)).ok_or("length must be 1..64")? as u8,
        byte_order: order(a)?,
        is_signed: b(a, "is_signed"),
    })
}
fn id_label(key: u32) -> String {
    let (id, ext) = key_parts(key);
    format_can_id(id, ext)
}

/// Resolves a CAN id in a recording: an explicit `@channel` wins, otherwise the only channel it is on.
fn trace_key(t: &Trace, s: &str) -> Result<u32, String> {
    let k = parse_key(s).ok_or_else(|| format!("invalid can_id '{s}'"))?;
    if s.contains('@') {
        return Ok(k);
    }
    let want = key_parts(k);
    let keys: Vec<u32> = t.keys().into_iter().filter(|x| key_parts(*x) == want).collect();
    match keys.len() {
        0 => Err(format!("{s} is not in recording '{}'", t.name)),
        1 => Ok(keys[0]),
        _ => Err(format!("{s} is on several channels in '{}': add @<channel>", t.name)),
    }
}

/// The tools, for the assistant's tool list and for documentation: (name, description, parameters).
pub fn tool_definitions() -> Value {
    let id = json!({"type": "string", "description": "CAN id, hex like 0x2E4 (add @1 for channel 1)"});
    let rec = json!({"type": "string", "description": "recording name"});
    let field = |extra: Value| {
        let mut p = json!({"recording": rec, "can_id": id, "start_bit": {"type": "integer"}, "length": {"type": "integer"},
            "byte_order": {"type": "string", "enum": ["little_endian", "big_endian"]}, "is_signed": {"type": "boolean"}});
        if let (Some(o), Some(e)) = (p.as_object_mut(), extra.as_object()) {
            o.extend(e.clone());
        }
        p
    };
    json!([
        {"name": "bus_summary", "description": "Every ID on the bus now: rate, DLC, payload, changing bits by class (counter, continuous, event), decoded profile signals.", "parameters": {"limit": {"type": "integer"}}},
        {"name": "heatmap", "description": "One ID in detail: per-bit change counts and classes (counter/checksum, continuous, event, static), recent payloads, decoded signals.", "parameters": {"id": id, "history": {"type": "integer"}}, "required": ["id"]},
        {"name": "layout", "description": "The active profile's DBC: messages and signals with their bit positions, scale and unit.", "parameters": {}},
        {"name": "list_recordings", "description": "Finished and running recordings.", "parameters": {}},
        {"name": "survey", "description": "Which IDs and bytes changed during a recording (optionally against an idle baseline recording).", "parameters": {"recording": rec, "baseline_recording": rec, "limit": {"type": "integer"}}, "required": ["recording"]},
        {"name": "correlate", "description": "Rank the IDs whose payload follows the recording's reference (the control the user moved). type=events for on/off actions.", "parameters": {"recording": rec, "type": {"type": "string", "enum": ["continuous", "events"]}, "limit": {"type": "integer"}, "max_lag_s": {"type": "number"}}, "required": ["recording"]},
        {"name": "bitsearch", "description": "The exact field (start bit, length, byte order, sign) in one ID that follows the reference.", "parameters": {"recording": rec, "can_id": id}, "required": ["recording", "can_id"]},
        {"name": "propose_scales", "description": "Plausible scale interpretations (factor, offset, unit) of a located field, with what each would read at the recording's landmarks.", "parameters": field(json!({"quantity": {"type": "string", "enum": ["steering_angle", "road_wheel_angle", "pedal_percent", "speed_kmh", "rpm", "temperature_c", "other"]}, "unit": {"type": "string"}})), "required": ["recording", "can_id", "start_bit", "length"]},
        {"name": "fit", "description": "Least-squares factor/offset of a field against the reference (exact references only).", "parameters": field(json!({})), "required": ["recording", "can_id", "start_bit", "length"]},
        {"name": "verify", "description": "Verify a profile signal on a recording (landmarks=true for follow/steps recordings with approximate positions).", "parameters": {"recording": rec, "signal": {"type": "string"}, "can_id": id, "landmarks": {"type": "boolean"}}, "required": ["recording", "signal"]},
        {"name": "check_dbc", "description": "Check every signal of the profile against a recording: plausible, stuck, out of range.", "parameters": {"recording": rec}, "required": ["recording"]},
    ])
}

impl Lab {
    pub fn new() -> Self {
        Self { engine: Engine::new() }
    }

    /// Ingests frames: page-clock microseconds, raw gs_usb can_id (bit 31 = extended), channel, payload.
    pub fn push(&mut self, t_us: u64, can_id: u32, channel: u8, data: &[u8]) {
        if can_id & 0x6000_0000 != 0 {
            return; // RTR / error frames
        }
        let ext = can_id & 0x8000_0000 != 0;
        let id = if ext { can_id & 0x1FFF_FFFF } else { can_id & 0x7FF };
        let mut f = CanFrame::new(t_us, id, ext, data).with_channel(channel);
        f.dlc = data.len().min(8) as u8;
        self.engine.push_frame_data(f, data);
    }

    pub fn recording_bytes(&self, name: &str) -> Result<Vec<u8>, String> {
        let t = self.engine.recording(name).ok_or_else(|| format!("no finished recording '{name}'"))?;
        let mut out = vec![];
        t.write_to(&mut out).map_err(|e| e.to_string())?;
        Ok(out)
    }

    pub fn load_recording(&mut self, bytes: &[u8]) -> R {
        let t = Trace::read_from(&mut &bytes[..])?;
        let info = t.info();
        self.engine.insert_recording(t);
        to(&info)
    }

    fn rec(&self, a: &Value, k: &str) -> Result<std::sync::Arc<Trace>, String> {
        let name = s(a, k)?;
        self.engine.recording(name).ok_or_else(|| {
            if self.engine.active_recordings().iter().any(|n| n == name) {
                format!("recording '{name}' is still running")
            } else {
                let names: Vec<String> = self.engine.recordings().into_iter().map(|i| i.name).collect();
                format!("no recording '{name}' (available: {names:?})")
            }
        })
    }

    fn find_signal(&self, name: &str, can_id: Option<&str>) -> Result<(u32, bool, DbcSignal), String> {
        let want = can_id.and_then(parse_key).map(key_parts);
        let found: Vec<_> = self
            .engine
            .dbc
            .messages
            .values()
            .filter(|m| want.is_none_or(|w| w == (m.id, m.is_extended)))
            .flat_map(|m| m.signals.iter().filter(|s| s.name == name).map(move |s| (m.id, m.is_extended, s.clone())))
            .collect();
        match found.len() {
            0 => Err(format!("no signal named '{name}' in the profile")),
            1 => Ok(found.into_iter().next().unwrap()),
            _ => Err(format!("signal '{name}' is in several messages; pass can_id")),
        }
    }

    pub fn call(&mut self, tool: &str, a: &Value) -> R {
        match tool {
            // --- traffic ---
            "bus_summary" => to(&self.engine.summary(u(a, "limit", 2000).clamp(1, 5000) as usize, a.get("include_muted").and_then(Value::as_bool).unwrap_or(true))),
            "heatmap" => {
                let id = s(a, "id")?;
                let key = parse_key(id).ok_or_else(|| format!("invalid id '{id}'"))?;
                let h = self.engine.heatmap(key, u(a, "history", 40).min(400) as usize).ok_or_else(|| format!("{id} has not been seen on the bus"))?;
                to(&h)
            }
            "mute" => {
                let key = parse_key(s(a, "id")?).ok_or("invalid id")?;
                self.engine.set_muted(key, b(a, "muted"));
                Ok(json!({"ok": true}))
            }
            "values" => Ok(self.values()),
            "reset" => {
                self.engine.reset();
                Ok(json!({"ok": true}))
            }
            // --- the DBC of the active profile ---
            "load_dbc" => {
                let db = DbcDatabase::parse(a.get("text").and_then(Value::as_str).unwrap_or(""))?;
                let n = db.signal_count();
                self.engine.dbc = db;
                Ok(json!({"signals": n}))
            }
            "export_dbc" => Ok(json!({"text": self.engine.dbc.to_dbc_string()})),
            "layout" => Ok(self.layout()),
            "register_signal" => self.register(a),
            "remove_signal" => {
                let (id, ext) = parse_can_id(s(a, "can_id")?).ok_or("invalid can_id")?;
                let ok = self.engine.dbc.remove_signal(id, ext, s(a, "name")?);
                Ok(json!({"removed": ok}))
            }
            "rename_message" => {
                let (id, ext) = parse_can_id(s(a, "can_id")?).ok_or("invalid can_id")?;
                let name = s(a, "name")?;
                if !is_valid_identifier(name) {
                    return Err(format!("'{name}' is not a valid DBC name"));
                }
                let m = self.engine.dbc.messages.values_mut().find(|m| m.id == id && m.is_extended == ext).ok_or("no such message in the profile")?;
                m.name = name.to_string();
                Ok(json!({"ok": true}))
            }
            // --- recordings ---
            "start_recording" => {
                let name = s(a, "name")?.trim();
                if self.engine.recording(name).is_some() {
                    return Err(format!("a recording named '{name}' exists"));
                }
                self.engine.start_recording(name)?;
                Ok(json!({"recording": name}))
            }
            "stop_recording" => {
                let t = self.engine.stop_recording(s(a, "name")?)?;
                let mut v = to(&t.info())?;
                if t.is_empty() {
                    v["warning"] = json!("no frames were recorded");
                }
                Ok(v)
            }
            "add_reference" => {
                let kind = a.get("kind").and_then(Value::as_str).and_then(RefKind::parse).ok_or("kind must be value, anchor or event")?;
                let value = f(a, "value").unwrap_or(f64::NAN);
                let n = self.engine.add_reference(RefSample {
                    t_us: f(a, "t_us").ok_or("t_us missing")?.max(0.0) as u64,
                    kind,
                    value,
                    label: a.get("label").and_then(Value::as_str).map(str::to_string),
                });
                Ok(json!({"recordings": n}))
            }
            "list_recordings" => Ok(json!({"active": self.engine.active_recordings(), "recordings": self.engine.recordings()})),
            "delete_recording" => Ok(json!({"deleted": self.engine.delete_recording(s(a, "name")?)})),
            "window_open" => Ok(json!({"window": self.engine.open_window()})),
            "window_close" => {
                let w = self.engine.close_window(u(a, "window", 0)).ok_or("unknown window")?;
                match a.get("action").and_then(Value::as_str) {
                    None => to(&self.engine.set_baseline(&w, 0.0)),
                    Some(action) => to(&self.engine.diff_action(action, &w, 0.0, 32)?),
                }
            }
            // --- analysis ---
            "survey" => {
                let t = self.rec(a, "recording")?;
                let base = match a.get("baseline_recording").and_then(Value::as_str) {
                    Some(_) => Some(self.rec(a, "baseline_recording")?),
                    None => None,
                };
                to(&re::survey::survey(&t, base.as_deref(), u(a, "limit", 40).clamp(1, 500) as usize))
            }
            "correlate" => {
                let t = self.rec(a, "recording")?;
                let ex: Vec<String> = a.get("exclude_ids").and_then(Value::as_array).map(|v| v.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
                let exclude = re::trace::parse_ids(&ex)?;
                let limit = u(a, "limit", 12).clamp(1, 100) as usize;
                if a.get("type").and_then(Value::as_str) == Some("events") {
                    return to(&re::correlate::correlate_events(&t, 0.5, 1.5, &exclude, limit)?);
                }
                let opts = re::correlate::CorrelateOptions {
                    max_lag_s: f(a, "max_lag_s").unwrap_or(2.0).clamp(0.0, 10.0),
                    ref_window_s: f(a, "ref_window_s"),
                    exclude,
                    limit,
                    ..Default::default()
                };
                to(&re::correlate::correlate_continuous(&t, &opts)?)
            }
            "bitsearch" => {
                let t = self.rec(a, "recording")?;
                let key = trace_key(&t, s(a, "can_id")?)?;
                let opts = re::bitsearch::BitsearchOptions {
                    lag_s: f(a, "lag_s").unwrap_or(0.0),
                    min_len: u(a, "min_len", 4).clamp(1, 32) as u8,
                    max_len: u(a, "max_len", 24).clamp(1, 32) as u8,
                    ref_window_s: f(a, "ref_window_s"),
                    ..Default::default()
                };
                to(&re::bitsearch::bitsearch(&t, key, &opts)?)
            }
            "fit" => {
                let t = self.rec(a, "recording")?;
                let key = trace_key(&t, s(a, "can_id")?)?;
                let opts = re::fit::FitOptions {
                    lag_s: f(a, "lag_s").unwrap_or(0.0),
                    ref_window_s: f(a, "ref_window_s"),
                    anchor: f(a, "anchor"),
                    no_anchor: b(a, "no_anchor"),
                    no_round: b(a, "no_round"),
                    drop_sentinel: true,
                };
                to(&re::fit::fit_field(&t, key, &spec(a)?, &opts)?)
            }
            "propose_scales" => {
                let t = self.rec(a, "recording")?;
                let key = trace_key(&t, s(a, "can_id")?)?;
                let sp = spec(a)?;
                let lag = f(a, "lag_s").unwrap_or(0.0);
                let fitted = re::fit::fit_field(&t, key, &sp, &re::fit::FitOptions { lag_s: lag, no_anchor: true, no_round: true, ..Default::default() })
                    .ok()
                    .map(|x| x.fitted_scale);
                let quantity = a.get("quantity").and_then(Value::as_str).filter(|q| *q != "other");
                let mut r = re::scales::propose(&t, key, &sp, quantity, a.get("unit").and_then(Value::as_str), fitted)?;
                r.id = id_label(key);
                to(&r)
            }
            "verify" => {
                let t = self.rec(a, "recording")?;
                let name = s(a, "signal")?;
                let (id, ext, sig) = self.find_signal(name, a.get("can_id").and_then(Value::as_str))?;
                let id_s = a.get("can_id").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| format_can_id(id, ext));
                let key = trace_key(&t, &id_s)?;
                let sp = FieldSpec::from_signal(&sig);
                if b(a, "landmarks") {
                    return to(&re::scales::verify_landmarks(&t, key, &sp, sig.factor, sig.offset)?);
                }
                let opts = re::verify::VerifyOptions { max_lag_s: f(a, "max_lag_s").unwrap_or(2.0), ref_window_s: f(a, "ref_window_s") };
                to(&re::verify::verify(&t, key, &sp, sig.factor, sig.offset, &opts)?)
            }
            "check_dbc" => {
                let t = self.rec(a, "recording")?;
                to(&re::check_dbc::check_dbc(&t, &self.engine.dbc, &[]))
            }
            _ => Err(format!("unknown tool '{tool}'")),
        }
    }

    /// The latest decoded value of every profile signal seen on the bus: `{"0x2E4/SteeringAngle": {value, unit, age_ms}}`.
    fn values(&self) -> Value {
        let now = self.engine.now_us();
        let mut out = serde_json::Map::new();
        for m in self.engine.dbc.messages.values() {
            let Some(st) = self.engine.id_state_any_channel(m.id, m.is_extended) else { continue };
            for sig in &m.signals {
                if let Ok(v) = sig.decode(&st.payload) {
                    out.insert(
                        format!("{}/{}", format_can_id(m.id, m.is_extended), sig.name),
                        json!({"value": v, "unit": sig.unit, "age_ms": now.saturating_sub(st.last_ts) as f64 / 1000.0}),
                    );
                }
            }
        }
        Value::Object(out)
    }

    fn layout(&self) -> Value {
        let msgs: Vec<Value> = self
            .engine
            .dbc
            .messages
            .values()
            .map(|m| {
                let sigs: Vec<Value> = m
                    .signals
                    .iter()
                    .map(|s| json!({"name": s.name, "bits": s.bit_positions().unwrap_or_default(), "start_bit": s.start_bit, "length": s.length,
                        "byte_order": if s.byte_order == ByteOrder::BigEndian { "big_endian" } else { "little_endian" },
                        "is_signed": s.is_signed, "factor": s.factor, "offset": s.offset, "min": s.min, "max": s.max, "unit": s.unit, "comment": s.comment}))
                    .collect();
                json!({"id": format_can_id(m.id, m.is_extended), "name": m.name, "dlc": m.dlc, "signals": sigs})
            })
            .collect();
        json!({"messages": msgs})
    }

    fn register(&mut self, a: &Value) -> R {
        let id_s = s(a, "can_id")?;
        let (id, ext) = parse_can_id(id_s).ok_or_else(|| format!("invalid can_id '{id_s}'"))?;
        let name = s(a, "name")?;
        if !is_valid_identifier(name) {
            return Err(format!("'{name}' is not a valid DBC signal name (letters, digits, _)"));
        }
        let start_bit = a.get("start_bit").and_then(Value::as_u64).filter(|v| *v <= 63).ok_or("start_bit must be 0..63")? as u8;
        let length = a.get("length").and_then(Value::as_u64).filter(|v| (1..=64).contains(v)).ok_or("length must be 1..64")? as u8;
        let mut sig = DbcSignal::new(name, start_bit, length, f(a, "factor").ok_or("factor missing")?, f(a, "offset").unwrap_or(0.0));
        sig.byte_order = order(a)?;
        sig.is_signed = b(a, "is_signed");
        sig.unit = a.get("unit").and_then(Value::as_str).unwrap_or("").to_string();
        sig.comment = a.get("comment").and_then(Value::as_str).map(str::to_string);
        sig.set_default_range();
        if let Some(v) = f(a, "min") {
            sig.min = v;
        }
        if let Some(v) = f(a, "max") {
            sig.max = v;
        }
        let mask = sig.mask()?;
        let st = self.engine.id_state_any_channel(id, ext).cloned();
        let mut warnings = vec![];
        let dlc = match &st {
            Some(st) => {
                let used = 64 - mask.leading_zeros() as u8;
                if used > st.dlc * 8 {
                    return Err(format!("the signal uses bits up to {} but {id_s} carries {} bytes", used - 1, st.dlc));
                }
                let quiet = (0..64).filter(|b| mask >> b & 1 == 1 && st.bits.change_count[*b] == 0).count();
                if quiet == length as usize {
                    warnings.push("none of these bits changed since the bus was opened".to_string());
                }
                st.dlc
            }
            None => {
                warnings.push(format!("{id_s} has not been seen on the bus yet"));
                8
            }
        };
        self.engine.dbc.add_signal(id, ext, dlc, sig.clone(), b(a, "replace"))?;
        let current = st.as_ref().and_then(|st| sig.decode(&st.payload).ok());
        let msg = self.engine.dbc.message(id, ext).map(|m| m.name.clone()).unwrap_or_else(|| default_message_name(id, ext));
        Ok(json!({"registered": name, "message": msg, "can_id": format_can_id(id, ext), "bits": sig.bit_positions()?,
            "range": [sig.min, sig.max], "current_value": current, "unit": sig.unit, "warnings": warnings, "signals": self.engine.dbc.signal_count()}))
    }
}

/// Small helper for tests and the worker: the count of signals per message id.
pub fn signal_counts(db: &DbcDatabase) -> BTreeMap<String, usize> {
    db.messages.values().map(|m| (format_can_id(m.id, m.is_extended), m.signals.len())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole browser flow on a synthetic follow run: frames and a held reference with gaps,
    /// then correlate -> bitsearch -> propose_scales -> register -> verify (landmarks).
    #[test]
    fn follow_run_through_the_json_interface() {
        let mut lab = Lab::new();
        lab.call("start_recording", &json!({"name": "r"})).unwrap();
        // steering: s16 LE at bit 0 of 0x2E4, x0.1 deg; a decoy counter on 0x0C9
        let plan = [(0.0, true), (400.0, false), (0.0, true), (-120.0, false), (400.0, false), (-400.0, false), (140.0, false), (0.0, true)];
        let mut t = 0u64;
        let mut v = 0.0f64;
        let mut n = 0u32;
        for (i, (target, rest)) in plan.iter().enumerate() {
            // like the follow page: the landmark is marked where the hold starts (after the move)
            let label = format!("step {}: s{i} {} {}", i + 1, if *rest { "=" } else { "~" }, target / 4.0);
            for k in 0..120 {
                if k == 50 {
                    lab.call("add_reference", &json!({"kind": "event", "t_us": t as f64, "label": label})).unwrap();
                    if *rest {
                        lab.call("add_reference", &json!({"kind": "anchor", "t_us": t as f64 + 1e6, "value": target / 4.0, "label": label})).unwrap();
                    }
                }
                // ramp in the first 30 frames, then hold
                let x = if k < 30 { v + (target - v) * (k as f64 / 30.0) } else { *target };
                let raw = (x * 10.0).round() as i16;
                let mut d = [0u8; 8];
                d[..2].copy_from_slice(&raw.to_le_bytes());
                lab.push(t, 0x2E4, 0, &d);
                lab.push(t + 7, 0x0C9, 0, &[(n % 16) as u8, 0, 0, 0, 0, 0, 0, 0]);
                n += 1;
                let refv = if k >= 50 { json!(target / 4.0) } else { Value::Null };
                if k % 2 == 0 {
                    lab.call("add_reference", &json!({"kind": "value", "t_us": t as f64, "value": refv})).unwrap();
                }
                t += 50_000;
            }
            v = *target;
        }
        lab.call("stop_recording", &json!({"name": "r"})).unwrap();
        let c = lab.call("correlate", &json!({"recording": "r", "limit": 3, "max_lag_s": 3})).unwrap();
        assert_eq!(c["ranked"][0]["id"], "0x2E4", "{c}");
        let bs = lab.call("bitsearch", &json!({"recording": "r", "can_id": "0x2E4"})).unwrap();
        let w = &bs["winner"];
        assert_eq!((w["start_bit"].as_u64(), w["length"].as_u64(), w["is_signed"].as_bool()), (Some(0), Some(16), Some(true)), "{bs}");
        let p = lab.call("propose_scales", &json!({"recording": "r", "can_id": "0x2E4", "start_bit": 0, "length": 16, "is_signed": true, "quantity": "steering_angle", "unit": "deg"})).unwrap();
        assert!(p["options"].as_array().unwrap().iter().any(|o| o["factor"] == json!(0.1)), "{p}");
        lab.call("register_signal", &json!({"can_id": "0x2E4", "name": "SteeringAngle", "start_bit": 0, "length": 16, "is_signed": true, "factor": 0.1, "offset": 0, "unit": "deg"})).unwrap();
        let vr = lab.call("verify", &json!({"recording": "r", "signal": "SteeringAngle", "landmarks": true})).unwrap();
        assert_eq!(vr["verdict"], "PASS", "{vr}");
        // the decoded value and the DBC round trip
        assert!(lab.call("values", &json!({})).unwrap()["0x2E4/SteeringAngle"]["value"].is_number());
        let text = lab.call("export_dbc", &json!({})).unwrap()["text"].as_str().unwrap().to_string();
        let mut lab2 = Lab::new();
        assert_eq!(lab2.call("load_dbc", &json!({"text": text})).unwrap()["signals"], 1);
        // recordings survive a byte round trip
        let bytes = lab.recording_bytes("r").unwrap();
        lab2.load_recording(&bytes).unwrap();
        assert_eq!(lab2.call("bitsearch", &json!({"recording": "r", "can_id": "0x2E4"})).unwrap()["winner"]["length"], 16);
    }
}
