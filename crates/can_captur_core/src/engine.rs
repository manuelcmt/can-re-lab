//! Streaming analysis engine: per-ID metrics, bit-state matrices, capture windows and action diffs.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use serde::Serialize;

use crate::bits::{BitClass, BitStateMatrix};
use crate::dbc::{DbcDatabase, DecodedSignal};
use crate::frame::{format_key, hex_bytes, key_parts, CanFrame};
use crate::gs_usb::{GsHostFrame, TimestampExtender};
use crate::re::obd2::is_diag_response;
use crate::re::trace::{RefSample, Trace, TraceInfo};

pub const HISTORY_LEN: usize = 32;
const DT_EMA_ALPHA: f64 = 0.1;
/// An ID is stale when no frame arrived for this many mean periods (and at least `STALE_MIN_US`).
const STALE_PERIODS: f64 = 5.0;
const STALE_MIN_US: u64 = 500_000;

#[derive(Debug, Clone)]
pub struct IdState {
    pub key: u32,
    pub id: u32,
    pub is_extended: bool,
    pub count: u64,
    pub first_ts: u64,
    pub last_ts: u64,
    pub dlc: u8,
    pub payload: [u8; 8],
    pub mean_dt_ms: f64,
    pub bits: BitStateMatrix,
    pub history: VecDeque<CanFrame>,
}

impl IdState {
    fn new(f: &CanFrame) -> Self {
        Self {
            key: f.key(),
            id: f.id,
            is_extended: f.is_extended,
            count: 0,
            first_ts: f.timestamp_us,
            last_ts: f.timestamp_us,
            dlc: f.dlc,
            payload: f.payload,
            mean_dt_ms: 0.0,
            bits: BitStateMatrix::default(),
            history: VecDeque::with_capacity(HISTORY_LEN),
        }
    }

    pub fn frequency_hz(&self) -> f64 {
        if self.mean_dt_ms > 0.0 {
            1000.0 / self.mean_dt_ms
        } else {
            0.0
        }
    }

    pub fn is_stale(&self, now: u64) -> bool {
        let limit = ((self.mean_dt_ms * 1000.0 * STALE_PERIODS) as u64).max(STALE_MIN_US);
        now.saturating_sub(self.last_ts) > limit
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct IdMetrics {
    pub id: String,
    pub count: u64,
    pub hz: f64,
    pub dt_ms: f64,
    pub dlc: u8,
    pub data: String,
    /// Dominant non-static bit class (STATIC if nothing ever changed).
    pub label: BitClass,
    /// Number of bits per class: counter_or_crc / continuous_signal / event_trigger.
    pub dynamic_bits: [u16; 3],
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub muted: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BusSummary {
    pub total_frames: u64,
    pub active_ids: usize,
    pub frames_per_sec: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bus_load_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<u32>,
    pub error_frames: u64,
    pub overflows: u64,
    /// CAN-FD frames longer than 8 bytes: the live heatmap covers their first 8 bytes,
    /// recordings keep the full payload.
    #[serde(skip_serializing_if = "is_zero")]
    pub fd_frames_over_8_bytes: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub recording: Vec<String>,
    pub baseline_captured: bool,
    pub dbc_signals: usize,
    pub ids: Vec<IdMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HeatmapBit {
    pub bit: u8,
    pub byte: u8,
    pub value: u8,
    pub changes: u32,
    pub toggle_ratio: f64,
    pub class: BitClass,
    pub last_change_age_ms: f64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub baseline_noise: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct HistoryEntry {
    pub t_ms: f64,
    pub data: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Heatmap {
    pub id: String,
    pub count: u64,
    pub hz: f64,
    pub dlc: u8,
    pub data: String,
    /// One string per byte (byte 0 first), MSB (bit 7) to LSB (bit 0).
    pub grid: Vec<String>,
    pub legend: &'static str,
    /// Only bits that ever changed.
    pub dynamic_bits: Vec<HeatmapBit>,
    /// Most recent payloads, newest last; `t_ms` relative to the latest bus timestamp.
    pub history: Vec<HistoryEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub decoded: Vec<DecodedSignal>,
}

pub type WindowId = u64;

#[derive(Debug, Clone)]
struct WindowId_ {
    count: u64,
    toggles: [u32; 64],
    toggled: u64,
    first_value: u64,
    last_value: u64,
    or_value: u64,
    and_value: u64,
    dlc: u8,
}

#[derive(Debug, Clone, Default)]
pub struct Window {
    pub frames: u64,
    pub start_ts: Option<u64>,
    pub end_ts: Option<u64>,
    per_id: HashMap<u32, WindowId_>,
}

impl Window {
    fn record(&mut self, f: &CanFrame, changed: u64) {
        self.frames += 1;
        self.start_ts.get_or_insert(f.timestamp_us);
        self.end_ts = Some(f.timestamp_us);
        let v = f.bits();
        let e = self.per_id.entry(f.key()).or_insert(WindowId_ {
            count: 0,
            toggles: [0; 64],
            toggled: 0,
            first_value: v,
            last_value: v,
            or_value: 0,
            and_value: !0,
            dlc: f.dlc,
        });
        e.count += 1;
        e.toggled |= changed;
        let mut m = changed;
        while m != 0 {
            let b = m.trailing_zeros() as usize;
            e.toggles[b] += 1;
            m &= m - 1;
        }
        e.last_value = v;
        e.or_value |= v;
        e.and_value &= v;
        e.dlc = e.dlc.max(f.dlc);
    }

    fn duration_s(&self) -> f64 {
        match (self.start_ts, self.end_ts) {
            (Some(a), Some(b)) if b > a => (b - a) as f64 / 1e6,
            _ => 0.0,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BaselineId {
    pub count: u64,
    pub hz: f64,
    pub noise_mask: u64,
    pub last_value: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Baseline {
    pub frames: u64,
    pub duration_s: f64,
    pub ids: BTreeMap<u32, BaselineId>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BaselineReport {
    pub frames: u64,
    pub duration_s: f64,
    pub ids: usize,
    pub noisy_ids: usize,
    pub noise_bits: u32,
    /// IDs with the most background-noise bits, e.g. counters and checksums.
    pub noisiest: Vec<NoisyId>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NoisyId {
    pub id: String,
    pub noise_bits: u32,
    /// Hex mask of noisy bits per byte, byte 0 first.
    pub noise_mask: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiffBit {
    pub bit: u8,
    pub byte: u8,
    pub bit_in_byte: u8,
    pub toggles: u32,
    pub before: u8,
    pub after: u8,
}

#[derive(Debug, Clone, Serialize)]
pub struct SignalCandidate {
    /// DBC Intel (little-endian) start bit / length of a contiguous run of changed bits.
    pub start_bit: u8,
    pub length: u8,
    pub kind: &'static str,
    pub raw_before: u64,
    pub raw_after: u64,
    pub raw_min: u64,
    pub raw_max: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct IdDiff {
    pub id: String,
    pub frames: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub new_id: bool,
    pub data_before: String,
    pub data_after: String,
    /// Per byte, the mask of bits that changed (non-noise).
    pub changed_bytes: Vec<ChangedByte>,
    pub bits: Vec<DiffBit>,
    pub candidates: Vec<SignalCandidate>,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChangedByte {
    pub byte: u8,
    pub mask: String,
    pub before: String,
    pub after: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RateChange {
    pub id: String,
    pub baseline_hz: f64,
    pub action_hz: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActionDiff {
    pub action: String,
    pub frames: u64,
    pub duration_s: f64,
    pub changed_ids: Vec<IdDiff>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rate_changes: Vec<RateChange>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub silent_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<usize>,
}

#[derive(Debug, Default)]
pub struct Engine {
    ids: BTreeMap<u32, IdState>,
    total_frames: u64,
    first_ts: Option<u64>,
    last_ts: u64,
    error_frames: u64,
    overflows: u64,
    fd_large: u64,
    ts_ext: TimestampExtender,
    /// min(host clock - bus clock) over received frames, to place host-timed events on the bus clock.
    host_minus_bus: Option<i64>,
    active_recordings: BTreeMap<String, Trace>,
    recordings: BTreeMap<String, Arc<Trace>>,
    /// Diagnostic responses (0x7E8.., 0x18DAF1xx) collected while an OBD2/UDS session runs.
    diag_inbox: Option<Vec<CanFrame>>,
    windows: HashMap<WindowId, Window>,
    next_window: WindowId,
    baseline: Option<Baseline>,
    muted: BTreeSet<u32>,
    bitrate: Option<u32>,
    pub dbc: DbcDatabase,
    pub actions: Vec<ActionDiff>,
}

impl Engine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_bitrate(&mut self, bitrate: Option<u32>) {
        self.bitrate = bitrate;
    }

    pub fn now_us(&self) -> u64 {
        self.last_ts
    }

    pub fn total_frames(&self) -> u64 {
        self.total_frames
    }

    pub fn baseline(&self) -> Option<&Baseline> {
        self.baseline.as_ref()
    }

    pub fn id_state(&self, key: u32) -> Option<&IdState> {
        self.ids.get(&key)
    }

    /// Latest state of an identifier on any channel (the busiest one).
    pub fn id_state_any_channel(&self, id: u32, is_extended: bool) -> Option<&IdState> {
        self.ids
            .values()
            .filter(|s| s.id == id && s.is_extended == is_extended)
            .max_by_key(|s| s.count)
    }

    pub fn set_muted(&mut self, k: u32, muted: bool) {
        if muted {
            self.muted.insert(k);
        } else {
            self.muted.remove(&k);
        }
    }

    /// Clears all statistics, the baseline, windows and active recordings. Keeps the DBC schema
    /// and finished recordings.
    pub fn reset(&mut self) {
        let dbc = std::mem::take(&mut self.dbc);
        let recordings = std::mem::take(&mut self.recordings);
        let bitrate = self.bitrate;
        *self = Self {
            dbc,
            bitrate,
            recordings,
            ..Self::default()
        };
    }

    // --- recordings ---

    pub fn start_recording(&mut self, name: &str) -> Result<(), String> {
        if self.active_recordings.contains_key(name) {
            return Err(format!("recording '{name}' is already running"));
        }
        let mut t = Trace::new(name);
        t.start_us = Some(self.last_ts);
        self.active_recordings.insert(name.to_string(), t);
        Ok(())
    }

    pub fn stop_recording(&mut self, name: &str) -> Result<Arc<Trace>, String> {
        let mut t = self
            .active_recordings
            .remove(name)
            .ok_or_else(|| format!("no active recording '{name}'"))?;
        t.end_us = Some(t.end_us.unwrap_or(self.last_ts).max(self.last_ts));
        let t = Arc::new(t);
        self.recordings.insert(name.to_string(), t.clone());
        Ok(t)
    }

    pub fn active_recordings(&self) -> Vec<String> {
        self.active_recordings.keys().cloned().collect()
    }

    pub fn active_recording_info(&self, name: &str) -> Option<TraceInfo> {
        self.active_recordings.get(name).map(|t| t.info())
    }

    pub fn recording(&self, name: &str) -> Option<Arc<Trace>> {
        self.recordings.get(name).cloned()
    }

    pub fn recordings(&self) -> Vec<TraceInfo> {
        self.recordings.values().map(|t| t.info()).collect()
    }

    pub fn insert_recording(&mut self, t: Trace) -> Arc<Trace> {
        let t = Arc::new(t);
        self.recordings.insert(t.name.clone(), t.clone());
        t
    }

    pub fn delete_recording(&mut self, name: &str) -> bool {
        self.recordings.remove(name).is_some() | self.active_recordings.remove(name).is_some()
    }

    /// Adds a reference sample to every active recording. Returns how many received it.
    pub fn add_reference(&mut self, s: RefSample) -> usize {
        for t in self.active_recordings.values_mut() {
            t.add_reference(s.clone());
        }
        self.active_recordings.len()
    }

    /// Bus-clock time (us) that corresponds to a host-clock time.
    pub fn bus_time_for_host(&self, host_us: u64) -> u64 {
        match self.host_minus_bus {
            Some(d) => (host_us as i64 - d).max(0) as u64,
            None => host_us,
        }
    }

    /// Extends a 32-bit bus timestamp (adapter/bridge clock) to the 64-bit timeline, choosing the
    /// wrap that lands closest to the latest frame.
    pub fn extend_bus_ts32(&self, ts: u32) -> u64 {
        let base = self.last_ts & !0xFFFF_FFFF;
        [base.wrapping_sub(1 << 32), base, base + (1 << 32)]
            .into_iter()
            .map(|b| b | ts as u64)
            .min_by_key(|c| c.abs_diff(self.last_ts))
            .unwrap_or(ts as u64)
    }

    pub fn set_diag_capture(&mut self, on: bool) {
        self.diag_inbox = on.then(Vec::new);
    }

    pub fn take_diag_frames(&mut self) -> Vec<CanFrame> {
        self.diag_inbox
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    /// Ingests one parsed `gs_host_frame`. `host_ts_us` is used when no hardware timestamp is present.
    /// Returns false for error frames.
    pub fn push_gs_host_frame(&mut self, g: &GsHostFrame, host_ts_us: u64) -> bool {
        if g.is_overflow() {
            self.overflows += 1;
        }
        if g.is_error() {
            self.error_frames += 1;
            return false;
        }
        if g.len > 8 {
            self.fd_large += 1;
        }
        let ts = match g.timestamp_us {
            Some(t) => self.ts_ext.extend(t),
            None => host_ts_us,
        };
        if host_ts_us > 0 {
            let d = host_ts_us as i64 - ts as i64;
            self.host_minus_bus = Some(self.host_minus_bus.map_or(d, |m| m.min(d)));
        }
        self.push_frame_data(g.to_can_frame(ts), g.payload());
        true
    }

    /// Ingests a buffer of one or more consecutive `gs_host_frame`s (classic 20/24 bytes or
    /// CAN-FD 76/80 bytes each). Returns `(frames accepted, bytes consumed)`; trailing bytes that
    /// do not form a whole frame are left unconsumed.
    pub fn push_gs_usb_buffer(
        &mut self,
        raw: &[u8],
        hw_timestamp: bool,
        host_ts_us: u64,
    ) -> (usize, usize) {
        let (mut accepted, mut off) = (0, 0);
        while let Some(g) = GsHostFrame::parse(&raw[off..], hw_timestamp) {
            off += g.wire_size();
            if self.push_gs_host_frame(&g, host_ts_us) {
                accepted += 1;
            }
        }
        (accepted, off)
    }

    pub fn push_frame(&mut self, f: CanFrame) {
        self.push_frame_data(f, &f.payload[..f.dlc.min(8) as usize]);
    }

    /// Ingests a frame; `data` is the full payload (up to 64 bytes) kept by recordings.
    pub fn push_frame_data(&mut self, f: CanFrame, data: &[u8]) {
        for t in self.active_recordings.values_mut() {
            t.push(f.timestamp_us, f.key(), data);
        }
        if let Some(inbox) = self.diag_inbox.as_mut() {
            if is_diag_response(f.id, f.is_extended) && inbox.len() < 10_000 {
                inbox.push(f);
            }
        }
        self.total_frames += 1;
        self.first_ts.get_or_insert(f.timestamp_us);
        self.last_ts = self.last_ts.max(f.timestamp_us);
        let st = self.ids.entry(f.key()).or_insert_with(|| IdState::new(&f));
        if st.count > 0 && f.timestamp_us >= st.last_ts {
            let dt = (f.timestamp_us - st.last_ts) as f64 / 1000.0;
            st.mean_dt_ms = if st.count == 1 {
                dt
            } else {
                st.mean_dt_ms + DT_EMA_ALPHA * (dt - st.mean_dt_ms)
            };
        }
        st.count += 1;
        st.last_ts = f.timestamp_us;
        st.dlc = f.dlc;
        st.payload = f.payload;
        let changed = st.bits.update(f.bits(), f.timestamp_us);
        if st.history.len() == HISTORY_LEN {
            st.history.pop_front();
        }
        st.history.push_back(f);
        for w in self.windows.values_mut() {
            w.record(&f, changed);
        }
    }

    pub fn summary(&self, limit: usize, include_muted: bool) -> BusSummary {
        let now = self.last_ts;
        let mut ids: Vec<IdMetrics> = self
            .ids
            .iter()
            .filter(|(k, _)| include_muted || !self.muted.contains(k))
            .map(|(k, st)| {
                let classes = st.bits.classes();
                let mut n = [0u16; 3];
                for c in classes.iter() {
                    match c {
                        BitClass::CounterOrCrc => n[0] += 1,
                        BitClass::ContinuousSignal => n[1] += 1,
                        BitClass::EventTrigger => n[2] += 1,
                        BitClass::Static => {}
                    }
                }
                let label = match n.iter().enumerate().max_by_key(|(i, v)| (**v, 3 - *i)) {
                    Some((_, 0)) | None => BitClass::Static,
                    Some((0, _)) => BitClass::CounterOrCrc,
                    Some((1, _)) => BitClass::ContinuousSignal,
                    Some(_) => BitClass::EventTrigger,
                };
                IdMetrics {
                    id: format_key(*k),
                    count: st.count,
                    hz: round(st.frequency_hz(), 1),
                    dt_ms: round(st.mean_dt_ms, 2),
                    dlc: st.dlc,
                    data: hex_bytes(&st.payload[..st.dlc as usize]),
                    label,
                    dynamic_bits: n,
                    stale: st.is_stale(now),
                    muted: self.muted.contains(k),
                }
            })
            .collect();
        let active: Vec<&IdState> = self.ids.values().filter(|s| !s.is_stale(now)).collect();
        let fps: f64 = active.iter().map(|s| s.frequency_hz()).sum();
        let bus_load_pct = self.bitrate.filter(|b| *b > 0).map(|b| {
            let bits: f64 = active
                .iter()
                .map(|s| s.frequency_hz() * frame_bits(s.dlc, s.is_extended))
                .sum();
            round(bits / b as f64 * 100.0, 1)
        });
        let truncated = (ids.len() > limit).then(|| ids.len() - limit);
        ids.truncate(limit);
        BusSummary {
            total_frames: self.total_frames,
            active_ids: active.len(),
            frames_per_sec: round(fps, 1) + 0.0,
            bus_load_pct,
            bitrate: self.bitrate,
            error_frames: self.error_frames,
            overflows: self.overflows,
            fd_frames_over_8_bytes: self.fd_large,
            recording: self.active_recordings(),
            baseline_captured: self.baseline.is_some(),
            dbc_signals: self.dbc.signal_count(),
            ids,
            truncated,
        }
    }

    pub fn heatmap(&self, key: u32, history: usize) -> Option<Heatmap> {
        let st = self.ids.get(&key)?;
        let (id, is_extended) = key_parts(key);
        let noise = self
            .baseline
            .as_ref()
            .and_then(|b| b.ids.get(&key))
            .map_or(0, |b| b.noise_mask);
        let classes = st.bits.classes();
        let value = st.bits.last_value;
        let grid = (0..8)
            .map(|byte| (0..8).rev().map(|b| classes[byte * 8 + b].code()).collect())
            .collect();
        let dynamic_bits = (0..64)
            .filter(|b| st.bits.change_count[*b] > 0)
            .map(|b| HeatmapBit {
                bit: b as u8,
                byte: (b / 8) as u8,
                value: ((value >> b) & 1) as u8,
                changes: st.bits.change_count[b],
                toggle_ratio: round(st.bits.toggle_ratio(b), 3),
                class: classes[b],
                last_change_age_ms: round(
                    self.last_ts.saturating_sub(st.bits.last_change_ts[b]) as f64 / 1000.0,
                    1,
                ),
                baseline_noise: noise >> b & 1 == 1,
            })
            .collect();
        let history = st
            .history
            .iter()
            .skip(st.history.len().saturating_sub(history))
            .map(|f| HistoryEntry {
                t_ms: -round(
                    self.last_ts.saturating_sub(f.timestamp_us) as f64 / 1000.0,
                    1,
                ),
                data: hex_bytes(&f.payload[..f.dlc as usize]),
            })
            .collect();
        let latest = CanFrame {
            timestamp_us: st.last_ts,
            id,
            is_extended,
            dlc: st.dlc,
            payload: st.payload,
            channel: crate::frame::key_channel(key),
        };
        Some(Heatmap {
            id: format_key(key),
            count: st.count,
            hz: round(st.frequency_hz(), 1),
            dlc: st.dlc,
            data: hex_bytes(&st.payload[..st.dlc as usize]),
            grid,
            legend: "byte rows, bit7..bit0; '.'=STATIC 'C'=COUNTER_OR_CRC 'S'=CONTINUOUS_SIGNAL 'E'=EVENT_TRIGGER",
            dynamic_bits,
            history,
            decoded: self.dbc.decode(&latest),
        })
    }

    /// Starts recording a capture window. Every frame pushed until `close_window` is attributed to it.
    pub fn open_window(&mut self) -> WindowId {
        self.next_window += 1;
        self.windows.insert(self.next_window, Window::default());
        self.next_window
    }

    pub fn close_window(&mut self, id: WindowId) -> Option<Window> {
        self.windows.remove(&id)
    }

    /// Turns an idle window into the baseline. Any bit that toggled while idle is background noise.
    pub fn set_baseline(&mut self, w: &Window, wall_duration_s: f64) -> BaselineReport {
        let duration_s = if w.duration_s() > 0.0 {
            w.duration_s()
        } else {
            wall_duration_s
        };
        let ids: BTreeMap<u32, BaselineId> = w
            .per_id
            .iter()
            .map(|(k, e)| {
                let hz = if duration_s > 0.0 {
                    e.count as f64 / duration_s
                } else {
                    0.0
                };
                (
                    *k,
                    BaselineId {
                        count: e.count,
                        hz,
                        noise_mask: e.toggled,
                        last_value: e.last_value,
                    },
                )
            })
            .collect();
        let mut noisy: Vec<NoisyId> = ids
            .iter()
            .filter(|(_, b)| b.noise_mask != 0)
            .map(|(k, b)| NoisyId {
                id: format_key(*k),
                noise_bits: b.noise_mask.count_ones(),
                noise_mask: hex_bytes(&b.noise_mask.to_le_bytes()),
            })
            .collect();
        noisy.sort_by_key(|n| std::cmp::Reverse(n.noise_bits));
        let report = BaselineReport {
            frames: w.frames,
            duration_s: round(duration_s, 2),
            ids: ids.len(),
            noisy_ids: noisy.len(),
            noise_bits: noisy.iter().map(|n| n.noise_bits).sum(),
            noisiest: noisy.into_iter().take(10).collect(),
        };
        self.baseline = Some(Baseline {
            frames: w.frames,
            duration_s,
            ids,
        });
        report
    }

    /// Diffs an action window against the baseline, keeping only bits that changed and are not noise.
    pub fn diff_action(
        &mut self,
        action: &str,
        w: &Window,
        wall_duration_s: f64,
        limit: usize,
    ) -> Result<ActionDiff, String> {
        let baseline = self
            .baseline
            .as_ref()
            .ok_or("no baseline captured; run capture_baseline first")?;
        let duration_s = if w.duration_s() > 0.0 {
            w.duration_s()
        } else {
            wall_duration_s
        };
        let mut changed_ids = vec![];
        let mut rate_changes = vec![];
        for (k, e) in &w.per_id {
            let name = format_key(*k);
            let base = baseline.ids.get(k);
            let action_hz = if duration_s > 0.0 {
                e.count as f64 / duration_s
            } else {
                0.0
            };
            if let Some(b) = base {
                if b.hz > 0.0 && action_hz > 0.0 {
                    let ratio = action_hz / b.hz;
                    if (ratio > 1.5 || ratio < 0.5) && e.count >= 3 {
                        rate_changes.push(RateChange {
                            id: name.clone(),
                            baseline_hz: round(b.hz, 1),
                            action_hz: round(action_hz, 1),
                        });
                    }
                }
            }
            let (noise, before) = base.map_or((0, e.first_value), |b| (b.noise_mask, b.last_value));
            let dlc_mask = if e.dlc >= 8 {
                !0u64
            } else {
                (1u64 << (e.dlc as u32 * 8)) - 1
            };
            // A bit counts when it held a value different from the baseline at any point in the window,
            // so bits that merely settle back to their idle value at the window start are ignored.
            let deviated = (e.or_value & !before) | (!e.and_value & before);
            let mut changed = deviated & !noise & dlc_mask;
            if base.is_none() {
                // Message only appears during the action: report its non-zero bits as well.
                changed |= (e.or_value | e.toggled) & dlc_mask & !noise;
            }
            if changed == 0 {
                continue;
            }
            let bits: Vec<DiffBit> = (0..64u8)
                .filter(|b| changed >> b & 1 == 1)
                .map(|b| DiffBit {
                    bit: b,
                    byte: b / 8,
                    bit_in_byte: b % 8,
                    toggles: e.toggles[b as usize],
                    before: (before >> b & 1) as u8,
                    after: (e.last_value >> b & 1) as u8,
                })
                .collect();
            let total_toggles: u32 = bits.iter().map(|b| b.toggles).sum();
            // Few, consistent toggles on few bits are the strongest evidence of a user action.
            let score = round(
                bits.len() as f64
                    / (1.0 + (total_toggles as f64 / bits.len() as f64 - 2.0).max(0.0) / 4.0)
                    + if base.is_none() { 1.0 } else { 0.0 },
                2,
            );
            let changed_bytes = (0..8u8)
                .filter_map(|byte| {
                    let m = (changed >> (byte * 8)) as u8;
                    (m != 0).then(|| ChangedByte {
                        byte,
                        mask: format!("{:08b}", m),
                        before: format!("{:02X}", (before >> (byte * 8)) as u8),
                        after: format!("{:02X}", (e.last_value >> (byte * 8)) as u8),
                    })
                })
                .collect();
            let candidates = candidates(changed, before, e);
            let dlc = e.dlc as usize;
            changed_ids.push(IdDiff {
                id: name,
                frames: e.count,
                new_id: base.is_none(),
                data_before: hex_bytes(&before.to_le_bytes()[..dlc]),
                data_after: hex_bytes(&e.last_value.to_le_bytes()[..dlc]),
                changed_bytes,
                bits,
                candidates,
                score,
            });
        }
        let silent_ids = baseline
            .ids
            .iter()
            .filter(|(k, b)| b.hz >= 2.0 && !w.per_id.contains_key(k) && duration_s >= 1.0)
            .map(|(k, _)| format_key(*k))
            .collect();
        changed_ids.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let truncated = (changed_ids.len() > limit).then(|| changed_ids.len() - limit);
        changed_ids.truncate(limit);
        rate_changes.sort_by(|a, b| a.id.cmp(&b.id));
        let diff = ActionDiff {
            action: action.to_string(),
            frames: w.frames,
            duration_s: round(duration_s, 2),
            changed_ids,
            rate_changes,
            silent_ids,
            truncated,
        };
        self.actions.retain(|a| a.action != action);
        self.actions.push(diff.clone());
        Ok(diff)
    }
}

/// Groups changed bits into contiguous Intel fields. Runs separated by at most `MAX_GAP` unchanged
/// bits are merged (value LSBs/MSBs that did not move), and fields of 3+ bits are widened to byte
/// boundaries because most ECUs pack multi-bit values on whole bytes.
fn candidates(changed: u64, before: u64, e: &WindowId_) -> Vec<SignalCandidate> {
    const MAX_GAP: u32 = 2;
    let mut runs: Vec<(u32, u32)> = vec![];
    let mut m = changed;
    while m != 0 {
        let start = m.trailing_zeros();
        let len = (m >> start).trailing_ones();
        let end = start + len;
        match runs.last_mut() {
            Some(last) if start - last.1 <= MAX_GAP => last.1 = end,
            _ => runs.push((start, end)),
        }
        m = if end >= 64 { 0 } else { m & (!0u64 << end) };
    }
    let mut fields: Vec<(u32, u32)> = vec![];
    for (s, e2) in runs {
        let (s, e2) = if e2 - s >= 3 {
            (s / 8 * 8, e2.div_ceil(8) * 8)
        } else {
            (s, e2)
        };
        match fields.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e2),
            _ => fields.push((s, e2)),
        }
    }
    fields
        .into_iter()
        .map(|(start, end)| {
            let len = end - start;
            let field = |v: u64| {
                if len == 64 {
                    v
                } else {
                    (v >> start) & ((1u64 << len) - 1)
                }
            };
            SignalCandidate {
                start_bit: start as u8,
                length: len as u8,
                kind: if len == 1 {
                    "boolean"
                } else if len <= 4 {
                    "enum_or_state"
                } else {
                    "unsigned_value"
                },
                raw_before: field(before),
                raw_after: field(e.last_value),
                // and/or bounds are exact for 1-bit fields and an envelope for wider ones.
                raw_min: field(e.and_value),
                raw_max: field(e.or_value),
            }
        })
        .collect()
}

/// Approximate on-wire bits per frame, including a ~10% stuffing allowance.
fn frame_bits(dlc: u8, ext: bool) -> f64 {
    let base = if ext { 67.0 } else { 47.0 };
    (base + 8.0 * dlc as f64) * 1.1
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

fn round(v: f64, digits: i32) -> f64 {
    let p = 10f64.powi(digits);
    (v * p).round() / p
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gs_usb::GsHostFrame;

    fn frame(ts_ms: u64, id: u32, data: [u8; 8]) -> CanFrame {
        CanFrame {
            timestamp_us: ts_ms * 1000,
            id,
            is_extended: false,
            dlc: 8,
            payload: data,
            channel: 0,
        }
    }

    /// 0x100: rolling counter in byte 0 + brake flag in byte 2 bit 4.
    /// 0x200: rpm in bytes 0..1 with LSB jitter.
    fn feed(e: &mut Engine, t0: u64, n: u64, brake: bool) {
        for i in 0..n {
            let t = t0 + i * 10;
            let flag = if brake { 0x10 } else { 0 };
            e.push_frame(frame(t, 0x100, [(t / 10) as u8, 0, flag, 0, 0, 0, 0, 0]));
            let rpm: u16 = 800 + (i % 3) as u16;
            let b = rpm.to_le_bytes();
            e.push_frame(frame(t + 1, 0x200, [b[0], b[1], 0, 0, 0, 0, 0, 0]));
        }
    }

    #[test]
    fn baseline_and_action_diff_isolate_brake_bit() {
        let mut e = Engine::new();
        feed(&mut e, 0, 20, false);
        let w = e.open_window();
        feed(&mut e, 200, 200, false);
        let w = e.close_window(w).unwrap();
        let rep = e.set_baseline(&w, 2.0);
        assert_eq!(rep.ids, 2);
        assert!(rep.noisy_ids >= 2);

        let a = e.open_window();
        feed(&mut e, 2200, 100, true);
        let a = e.close_window(a).unwrap();
        let d = e.diff_action("brake_pedal", &a, 1.0, 10).unwrap();
        assert_eq!(d.changed_ids.len(), 1, "{d:#?}");
        let id = &d.changed_ids[0];
        assert_eq!(id.id, "0x100");
        assert_eq!(id.bits.len(), 1);
        assert_eq!(id.bits[0].bit, 20);
        assert_eq!((id.bits[0].before, id.bits[0].after), (0, 1));
        assert_eq!(id.candidates[0].start_bit, 20);
        assert_eq!(id.candidates[0].length, 1);
        assert_eq!(e.actions.len(), 1);
    }

    #[test]
    fn candidates_merge_gaps_and_align_bytes() {
        let w = WindowId_ {
            count: 1,
            toggles: [0; 64],
            toggled: 0,
            first_value: 0,
            last_value: 0x96 << 8,
            or_value: 0x96 << 8,
            and_value: 0,
            dlc: 8,
        };
        // bits 9,10,12,15 changed (throttle 0x96 in byte 1) plus an unrelated flag at bit 40
        let c = candidates(0x96 << 8 | 1 << 40, 0, &w);
        assert_eq!(c.len(), 2);
        assert_eq!((c[0].start_bit, c[0].length, c[0].raw_after), (8, 8, 0x96));
        assert_eq!((c[1].start_bit, c[1].length, c[1].kind), (40, 1, "boolean"));
    }

    #[test]
    fn diff_requires_baseline() {
        let mut e = Engine::new();
        let w = e.open_window();
        let w = e.close_window(w).unwrap();
        assert!(e.diff_action("x", &w, 1.0, 10).is_err());
    }

    #[test]
    fn gs_usb_buffer_ingestion_and_summary() {
        let mut e = Engine::new();
        e.set_bitrate(Some(500_000));
        let mut buf = vec![];
        for i in 0..100u64 {
            let f = frame(i * 10, 0x7E8, [i as u8, 0, 0, 0, 0, 0, 0, 0]);
            buf.extend(GsHostFrame::from_can_frame(&f, true).encode());
        }
        assert_eq!(e.push_gs_usb_buffer(&buf, true, 0), (100, 2400));
        let s = e.summary(50, false);
        assert_eq!(s.total_frames, 100);
        assert_eq!(s.ids[0].id, "0x7E8");
        assert!((s.ids[0].hz - 100.0).abs() < 0.5, "{}", s.ids[0].hz);
        assert!(s.bus_load_pct.unwrap() > 0.0);
        let h = e.heatmap(crate::frame::id_key(0x7E8, false), 4).unwrap();
        assert_eq!(h.grid.len(), 8);
        assert_eq!(&h.grid[0][7..8], "C");
        assert_eq!(h.history.len(), 4);
    }
}
