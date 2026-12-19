use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use can_captur_core::{DbcDatabase, Engine};
use serde::Serialize;
use tokio::sync::broadcast;

#[derive(Debug, Clone, Default, Serialize)]
pub struct SourceInfo {
    pub bridge_clients: usize,
    pub simulated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub hw_timestamp: bool,
    /// "adapter" (hardware timestamps) or "browser" (bridge clock).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp_source: Option<String>,
    /// Controller state reported by the bridge: {state, rxerr, txerr}.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bus_state: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_transmit_error: Option<String>,
}

pub struct AppState {
    engine: Mutex<Engine>,
    pub source: Mutex<SourceInfo>,
    pub started: Instant,
    /// Serialises baseline/action captures.
    pub capture_lock: tokio::sync::Mutex<()>,
    /// Events pushed to connected browsers (capture prompts, DBC updates).
    pub events: broadcast::Sender<String>,
    pub allow_origins: Vec<String>,
    /// One OBD2/UDS session at a time.
    pub diag_lock: tokio::sync::Mutex<()>,
    /// DBC files downloaded from the vehicle database, by name, not yet merged into the schema.
    pub candidates: Mutex<BTreeMap<String, DbcDatabase>>,
    pub vehicle_index: Mutex<Option<serde_json::Value>>,
    /// Fields the user marked in the lab page's live ranking ("This one"), oldest first.
    pub picks: Mutex<Vec<serde_json::Value>>,
}

impl AppState {
    pub fn new(bitrate: Option<u32>, allow_origins: Vec<String>) -> Self {
        let mut engine = Engine::new();
        engine.set_bitrate(bitrate);
        Self {
            engine: Mutex::new(engine),
            source: Mutex::new(SourceInfo::default()),
            started: Instant::now(),
            capture_lock: tokio::sync::Mutex::new(()),
            events: broadcast::channel(64).0,
            allow_origins,
            diag_lock: tokio::sync::Mutex::new(()),
            candidates: Mutex::new(BTreeMap::new()),
            vehicle_index: Mutex::new(None),
            picks: Mutex::new(Vec::new()),
        }
    }

    pub fn engine(&self) -> MutexGuard<'_, Engine> {
        self.engine.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn source(&self) -> MutexGuard<'_, SourceInfo> {
        self.source.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn picks(&self) -> MutexGuard<'_, Vec<serde_json::Value>> {
        self.picks.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn host_ts_us(&self) -> u64 {
        self.started.elapsed().as_micros() as u64
    }

    pub fn emit(&self, event: serde_json::Value) {
        let _ = self.events.send(event.to_string());
    }

    /// Browsers may only connect from loopback pages or explicitly allowed origins
    /// (DNS-rebinding protection required by the MCP Streamable HTTP spec).
    pub fn origin_allowed(&self, origin: Option<&str>) -> bool {
        let Some(origin) = origin else { return true };
        if self.allow_origins.iter().any(|o| o == "*" || o == origin) {
            return true;
        }
        let host = origin
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(origin)
            .split('/')
            .next()
            .unwrap_or("");
        let host = if host.starts_with('[') {
            host.split(']')
                .next()
                .map(|h| format!("{h}]"))
                .unwrap_or_default()
        } else {
            host.split(':').next().unwrap_or("").to_string()
        };
        matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]")
    }
}
