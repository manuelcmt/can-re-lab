//! `wasm-bindgen` facade used by the web UI (`wasm-pack build --target web -- --features wasm`).

use wasm_bindgen::prelude::*;

use crate::dbc::{DbcDatabase, DbcSignal};
use crate::engine::Engine;
use crate::frame::{key_parts, parse_key};

#[wasm_bindgen]
pub struct CanCore {
    engine: Engine,
    hw_timestamp: bool,
}

fn json<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"))
}

fn key(s: &str) -> Result<u32, JsError> {
    parse_key(s).ok_or_else(|| JsError::new(&format!("invalid CAN id '{s}'")))
}

#[wasm_bindgen]
impl CanCore {
    #[wasm_bindgen(constructor)]
    pub fn new(hw_timestamp: bool, bitrate: Option<u32>) -> CanCore {
        let mut engine = Engine::new();
        engine.set_bitrate(bitrate);
        CanCore {
            engine,
            hw_timestamp,
        }
    }

    /// Ingests one bulk-IN transfer (one or more `gs_host_frame`s). Returns frames accepted.
    pub fn push_gs_usb_frame(&mut self, raw_bytes: &[u8], host_ts_us: f64) -> usize {
        self.engine
            .push_gs_usb_buffer(raw_bytes, self.hw_timestamp, host_ts_us as u64)
            .0
    }

    pub fn summary_json(&self, limit: usize) -> String {
        json(&self.engine.summary(limit, false))
    }

    pub fn heatmap_json(&self, can_id: &str, history: usize) -> Result<String, JsError> {
        Ok(json(&self.engine.heatmap(key(can_id)?, history)))
    }

    pub fn set_muted(&mut self, can_id: &str, muted: bool) -> Result<(), JsError> {
        self.engine.set_muted(key(can_id)?, muted);
        Ok(())
    }

    pub fn open_window(&mut self) -> f64 {
        self.engine.open_window() as f64
    }

    pub fn close_window_as_baseline(&mut self, window: f64) -> Result<String, JsError> {
        let w = self
            .engine
            .close_window(window as u64)
            .ok_or_else(|| JsError::new("unknown window"))?;
        Ok(json(&self.engine.set_baseline(&w, 0.0)))
    }

    pub fn close_window_as_action(&mut self, window: f64, action: &str) -> Result<String, JsError> {
        let w = self
            .engine
            .close_window(window as u64)
            .ok_or_else(|| JsError::new("unknown window"))?;
        let d = self
            .engine
            .diff_action(action, &w, 0.0, 32)
            .map_err(|e| JsError::new(&e))?;
        Ok(json(&d))
    }

    pub fn import_dbc(&mut self, text: &str) -> Result<usize, JsError> {
        let db = DbcDatabase::parse(text).map_err(|e| JsError::new(&e))?;
        let n = db.signal_count();
        self.engine.dbc.merge(db);
        Ok(n)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn register_dbc_signal(
        &mut self,
        can_id: &str,
        name: &str,
        start_bit: u8,
        length: u8,
        factor: f64,
        offset: f64,
    ) -> Result<(), JsError> {
        let k = key(can_id)?;
        let (i, e) = key_parts(k);
        let dlc = self.engine.id_state(k).map_or(8, |s| s.dlc);
        self.engine
            .dbc
            .add_signal(
                i,
                e,
                dlc,
                DbcSignal::new(name, start_bit, length, factor, offset),
                false,
            )
            .map_err(|e| JsError::new(&e))
    }

    pub fn export_dbc(&self) -> String {
        self.engine.dbc.to_dbc_string()
    }

    pub fn reset(&mut self) {
        self.engine.reset();
    }
}

/// The whole lab engine for the browser (see `lab.rs`): frames in, JSON tools out. Runs in a Web
/// Worker (`web/engine-worker.js`).
#[wasm_bindgen]
pub struct LabCore {
    lab: crate::lab::Lab,
}

#[wasm_bindgen]
impl LabCore {
    #[wasm_bindgen(constructor)]
    pub fn new() -> LabCore {
        LabCore { lab: crate::lab::Lab::new() }
    }

    /// A batch of frames, in the live ranking's layout: `t_us[i]` (page clock, microseconds),
    /// raw gs_usb `can_id[i]` (bit 31 = extended), `ch[i]`, `len[i]`, payload at `data[i*64..]`.
    pub fn push_batch(&mut self, t_us: &[f64], can_id: &[u32], ch: &[u8], len: &[u8], data: &[u8]) -> usize {
        let n = t_us.len().min(can_id.len()).min(ch.len()).min(len.len()).min(data.len() / 64);
        for i in 0..n {
            let l = (len[i] as usize).min(64);
            self.lab.push(t_us[i].max(0.0) as u64, can_id[i], ch[i], &data[i * 64..i * 64 + l]);
        }
        n
    }

    /// Runs one tool (`lab.rs`); `args` and the result are JSON text.
    pub fn call(&mut self, tool: &str, args: &str) -> Result<String, JsError> {
        let a: serde_json::Value = serde_json::from_str(if args.is_empty() { "{}" } else { args }).map_err(|e| JsError::new(&e.to_string()))?;
        let v = self.lab.call(tool, &a).map_err(|e| JsError::new(&e))?;
        Ok(v.to_string())
    }

    /// The tools' descriptions and parameters (JSON), for the assistant.
    pub fn tool_definitions() -> String {
        crate::lab::tool_definitions().to_string()
    }

    /// A finished recording as CANREC1 bytes (for browser storage and export).
    pub fn recording_bytes(&self, name: &str) -> Result<Vec<u8>, JsError> {
        self.lab.recording_bytes(name).map_err(|e| JsError::new(&e))
    }

    pub fn load_recording(&mut self, bytes: &[u8]) -> Result<String, JsError> {
        Ok(self.lab.load_recording(bytes).map_err(|e| JsError::new(&e))?.to_string())
    }
}

impl Default for LabCore {
    fn default() -> Self {
        Self::new()
    }
}
