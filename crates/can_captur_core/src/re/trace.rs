//! Recorded traces (frames with full payloads, up to 64 bytes) plus a time-aligned reference
//! series, and importers for webCAN CSV / candump logs and CSV reference "sidecars".

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::frame::{format_key, key_of, parse_can_id, CHANNEL_MAX};

/// Upper bound per trace (about 25 minutes of a busy 500 kbit/s bus).
pub const MAX_TRACE_FRAMES: usize = 3_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RefKind {
    /// Continuous value (slider sweep, OBD2 PID, decoded signal): sample-and-hold.
    Value,
    /// Known steady value tagged by the user (holds); valid in a window after the tag.
    Anchor,
    /// Momentary event marker (button press, door opened).
    Event,
}

impl RefKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "value" | "sweep" | "continuous" => Some(Self::Value),
            "anchor" | "hold" | "holds" => Some(Self::Anchor),
            "event" | "events" => Some(Self::Event),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RefSample {
    pub t_us: u64,
    pub kind: RefKind,
    pub value: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct TraceFrame {
    t_us: u64,
    key: u32,
    off: u32,
    len: u8,
}

#[derive(Debug, Clone, Default)]
pub struct Trace {
    pub name: String,
    frames: Vec<TraceFrame>,
    payload: Vec<u8>,
    pub reference: Vec<RefSample>,
    /// Where the reference came from: "ui", "obd2 0x0D", "signal VehicleSpeed", "sidecar", ...
    pub reference_source: Option<String>,
    pub start_us: Option<u64>,
    pub end_us: Option<u64>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TraceInfo {
    pub name: String,
    pub frames: usize,
    pub ids: usize,
    pub channels: Vec<u8>,
    pub duration_s: f64,
    pub reference_values: usize,
    pub reference_anchors: usize,
    pub reference_events: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference_range: Option<[f64; 2]>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// All frames of one key, time-ordered, payload rows padded to the longest frame.
#[derive(Debug, Clone)]
pub struct Group {
    pub key: u32,
    pub t: Vec<f64>,
    pub width: usize,
    pub rows: Vec<u8>,
    pub lens: Vec<u8>,
}

impl Group {
    pub fn len(&self) -> usize {
        self.t.len()
    }

    pub fn is_empty(&self) -> bool {
        self.t.is_empty()
    }

    pub fn row(&self, i: usize) -> &[u8] {
        &self.rows[i * self.width..(i + 1) * self.width]
    }

    pub fn id(&self) -> String {
        format_key(self.key)
    }

    /// Index of the last frame at or before `t` (sample-and-hold), for each sorted query time.
    pub fn hold_indices(&self, grid: &[f64]) -> Vec<Option<usize>> {
        let mut out = Vec::with_capacity(grid.len());
        let mut j = 0usize;
        for g in grid {
            while j < self.t.len() && self.t[j] <= *g {
                j += 1;
            }
            out.push(j.checked_sub(1));
        }
        out
    }

    /// Mean frame period in seconds.
    pub fn period_s(&self) -> f64 {
        if self.t.len() < 2 {
            return 0.0;
        }
        (self.t[self.t.len() - 1] - self.t[0]) / (self.t.len() - 1) as f64
    }
}

impl Trace {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            ..Self::default()
        }
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn push(&mut self, t_us: u64, key: u32, data: &[u8]) {
        if self.frames.len() >= MAX_TRACE_FRAMES {
            self.truncated = true;
            return;
        }
        let len = data.len().min(64);
        self.frames.push(TraceFrame {
            t_us,
            key,
            off: self.payload.len() as u32,
            len: len as u8,
        });
        self.payload.extend_from_slice(&data[..len]);
        self.start_us = Some(self.start_us.map_or(t_us, |s| s.min(t_us)));
        self.end_us = Some(self.end_us.map_or(t_us, |e| e.max(t_us)));
    }

    /// Imported logs may be out of order; analysis expects time order.
    pub fn sort(&mut self) {
        self.frames.sort_by_key(|f| f.t_us);
        self.reference.sort_by_key(|r| r.t_us);
    }

    pub fn add_reference(&mut self, s: RefSample) {
        let pos = self.reference.partition_point(|r| r.t_us <= s.t_us);
        self.reference.insert(pos, s);
    }

    /// Replaces all reference samples of `kind`.
    pub fn set_reference(&mut self, kind: RefKind, samples: Vec<RefSample>, source: &str) {
        self.reference.retain(|r| r.kind != kind);
        for s in samples {
            self.add_reference(s);
        }
        self.reference_source = Some(source.to_string());
    }

    pub fn frames(&self) -> impl Iterator<Item = (u64, u32, &[u8])> + '_ {
        self.frames.iter().map(|f| {
            (
                f.t_us,
                f.key,
                &self.payload[f.off as usize..f.off as usize + f.len as usize],
            )
        })
    }

    /// Writes the trace as `CANREC1\n`, a u32 LE header length, a JSON header (name, times,
    /// reference with NaN kept as null) and the frames (t_us u64, key u32, len u8, data), all LE.
    pub fn write_to(&self, w: &mut impl std::io::Write) -> std::io::Result<()> {
        let kind = |k: RefKind| match k {
            RefKind::Value => "value",
            RefKind::Anchor => "anchor",
            RefKind::Event => "event",
        };
        let reference: Vec<serde_json::Value> = self
            .reference
            .iter()
            .map(|r| serde_json::json!([r.t_us, kind(r.kind), r.value.is_finite().then_some(r.value), r.label]))
            .collect();
        let head = serde_json::json!({
            "name": self.name, "start_us": self.start_us, "end_us": self.end_us, "truncated": self.truncated,
            "reference_source": self.reference_source, "reference": reference, "frames": self.frames.len(),
        });
        let head = serde_json::to_vec(&head).map_err(std::io::Error::other)?;
        w.write_all(b"CANREC1\n")?;
        w.write_all(&(head.len() as u32).to_le_bytes())?;
        w.write_all(&head)?;
        for (t, key, data) in self.frames() {
            w.write_all(&t.to_le_bytes())?;
            w.write_all(&key.to_le_bytes())?;
            w.write_all(&[data.len() as u8])?;
            w.write_all(data)?;
        }
        Ok(())
    }

    /// Reads a trace written by `write_to`.
    pub fn read_from(r: &mut impl std::io::Read) -> Result<Trace, String> {
        let mut buf = vec![];
        r.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        if buf.len() < 12 || &buf[..8] != b"CANREC1\n" {
            return Err("not a CANREC1 recording".into());
        }
        let hl = u32::from_le_bytes(buf[8..12].try_into().unwrap()) as usize;
        let head: serde_json::Value = serde_json::from_slice(buf.get(12..12 + hl).ok_or("truncated header")?).map_err(|e| e.to_string())?;
        let mut t = Trace::new(head["name"].as_str().ok_or("no name")?);
        let mut p = 12 + hl;
        while p < buf.len() {
            let h = buf.get(p..p + 13).ok_or("truncated frame")?;
            let ts = u64::from_le_bytes(h[..8].try_into().unwrap());
            let key = u32::from_le_bytes(h[8..12].try_into().unwrap());
            let len = h[12] as usize;
            let data = buf.get(p + 13..p + 13 + len).ok_or("truncated frame")?;
            t.push(ts, key, data);
            p += 13 + len;
        }
        for r in head["reference"].as_array().into_iter().flatten() {
            let kind = r[1].as_str().and_then(RefKind::parse).ok_or("bad reference kind")?;
            t.reference.push(RefSample {
                t_us: r[0].as_u64().ok_or("bad reference time")?,
                kind,
                value: r[2].as_f64().unwrap_or(f64::NAN),
                label: r[3].as_str().map(str::to_string),
            });
        }
        t.start_us = head["start_us"].as_u64().or(t.start_us);
        t.end_us = head["end_us"].as_u64().or(t.end_us);
        t.truncated = head["truncated"].as_bool().unwrap_or(false);
        t.reference_source = head["reference_source"].as_str().map(str::to_string);
        Ok(t)
    }

    pub fn keys(&self) -> BTreeSet<u32> {
        self.frames.iter().map(|f| f.key).collect()
    }

    pub fn duration_s(&self) -> f64 {
        match (self.start_us, self.end_us) {
            (Some(a), Some(b)) => (b - a) as f64 / 1e6,
            _ => 0.0,
        }
    }

    pub fn groups(&self) -> BTreeMap<u32, Group> {
        let mut counts: BTreeMap<u32, (usize, usize)> = BTreeMap::new();
        for f in &self.frames {
            let e = counts.entry(f.key).or_default();
            e.0 += 1;
            e.1 = e.1.max(f.len as usize);
        }
        let mut out: BTreeMap<u32, Group> = counts
            .iter()
            .map(|(k, (n, w))| {
                let w = (*w).max(1);
                (
                    *k,
                    Group {
                        key: *k,
                        t: Vec::with_capacity(*n),
                        width: w,
                        rows: Vec::with_capacity(n * w),
                        lens: Vec::with_capacity(*n),
                    },
                )
            })
            .collect();
        for (t, key, data) in self.frames() {
            let g = out.get_mut(&key).expect("counted");
            g.t.push(t as f64 / 1e6);
            g.lens.push(data.len() as u8);
            g.rows.extend_from_slice(data);
            g.rows.extend(std::iter::repeat_n(0, g.width - data.len()));
        }
        out
    }

    pub fn group(&self, key: u32) -> Option<Group> {
        self.groups().remove(&key)
    }

    /// Times (s) and values of one reference kind. Continuous values keep NaN samples: they mark
    /// a gap (e.g. the unobserved move between two confirmed landmark steps), which every
    /// statistic skips.
    pub fn reference_of(&self, kind: RefKind) -> (Vec<f64>, Vec<f64>) {
        self.reference
            .iter()
            .filter(|r| r.kind == kind && (r.value.is_finite() || kind == RefKind::Value))
            .map(|r| (r.t_us as f64 / 1e6, r.value))
            .unzip()
    }

    pub fn event_times(&self) -> Vec<f64> {
        self.reference
            .iter()
            .filter(|r| r.kind == RefKind::Event)
            .map(|r| r.t_us as f64 / 1e6)
            .collect()
    }

    pub fn info(&self) -> TraceInfo {
        let keys = self.keys();
        let n = |k| self.reference.iter().filter(|r| r.kind == k).count();
        let vals: Vec<f64> = self
            .reference
            .iter()
            .filter(|r| r.kind != RefKind::Event)
            .map(|r| r.value)
            .collect();
        let (lo, hi) = super::stats::min_max(&vals);
        TraceInfo {
            name: self.name.clone(),
            frames: self.frames.len(),
            ids: keys.len(),
            channels: keys
                .iter()
                .map(|k| crate::frame::key_channel(*k))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            duration_s: super::stats::round_to(self.duration_s(), 2),
            reference_values: n(RefKind::Value),
            reference_anchors: n(RefKind::Anchor),
            reference_events: n(RefKind::Event),
            reference_source: self.reference_source.clone(),
            reference_range: lo.is_finite().then_some([lo, hi]),
            truncated: self.truncated,
        }
    }
}

/// Reference lookup used by every scoring stage.
pub enum Sampler {
    /// Sample-and-hold of `kind=value` samples.
    Continuous { t: Vec<f64>, v: Vec<f64> },
    /// The anchor value inside `[t + guard, t + window]` after each tag, NaN elsewhere.
    Windowed {
        t: Vec<f64>,
        v: Vec<f64>,
        window: f64,
        guard: f64,
    },
}

impl Sampler {
    /// Continuous reference when the trace has value samples, else anchor windows (`window_s`, default 2 s).
    pub fn for_trace(trace: &Trace, window_s: Option<f64>) -> Result<Self, String> {
        let (vt, vv) = trace.reference_of(RefKind::Value);
        let (at, av) = trace.reference_of(RefKind::Anchor);
        if window_s.is_none() && vt.len() >= 2 {
            return Ok(Self::Continuous { t: vt, v: vv });
        }
        if !at.is_empty() {
            return Ok(Self::Windowed {
                t: at,
                v: av,
                window: window_s.unwrap_or(2.0).max(0.1),
                guard: 0.0,
            });
        }
        if vt.len() >= 2 {
            return Ok(Self::Continuous { t: vt, v: vv });
        }
        Err(format!(
            "recording '{}' has no usable reference: add value samples (sweep slider, OBD2, a decoded signal) or anchor tags (holds)",
            trace.name
        ))
    }

    pub fn is_windowed(&self) -> bool {
        matches!(self, Self::Windowed { .. })
    }

    /// Reference matching bus time `q` when the reference lags the bus by `lag` seconds
    /// (positive lag = the reference was recorded later, e.g. human reaction time).
    pub fn at(&self, q: f64, lag: f64) -> f64 {
        match self {
            Self::Continuous { t, v } => super::stats::sample_hold(t, v, q + lag),
            Self::Windowed {
                t,
                v,
                window,
                guard,
            } => {
                let q = q + lag;
                let i = t.partition_point(|ti| *ti <= q - guard);
                if i == 0 {
                    return f64::NAN;
                }
                if q <= t[i - 1] + window {
                    v[i - 1]
                } else {
                    f64::NAN
                }
            }
        }
    }

    /// Time span covered by the reference.
    pub fn span(&self) -> (f64, f64) {
        match self {
            Self::Continuous { t, .. } => (t[0], t[t.len() - 1]),
            Self::Windowed { t, window, .. } => (t[0], t[t.len() - 1] + window),
        }
    }

    pub fn values(&self) -> &[f64] {
        match self {
            Self::Continuous { v, .. } | Self::Windowed { v, .. } => v,
        }
    }
}

/// Evenly spaced analysis grid over `[a, b]` at `hz`, capped to `max_points`.
pub fn grid(a: f64, b: f64, hz: f64, max_points: usize) -> Vec<f64> {
    if b <= a {
        return vec![];
    }
    let mut step = 1.0 / hz;
    if ((b - a) / step) as usize > max_points {
        step = (b - a) / max_points as f64;
    }
    let n = ((b - a) / step).floor() as usize + 1;
    (0..n).map(|i| a + i as f64 * step).collect()
}

// --- importers ---

fn hex_to_bytes(s: &str) -> Option<Vec<u8>> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

pub const WEBCAN_COLUMNS: [&str; 12] = [
    "TimestampEpoch",
    "BusChannel",
    "ID",
    "IDE",
    "DLC",
    "DataLength",
    "Dir",
    "EDL",
    "BRS",
    "ESI",
    "RTR",
    "DataBytes",
];

/// webCAN / CANsub CSV (`;`-separated, columns as in [`WEBCAN_COLUMNS`]). BusChannel 1 -> channel 0.
/// Transmitted (Dir != 0) and remote frames are skipped.
pub fn parse_webcan_csv(text: &str, name: &str) -> Result<Trace, String> {
    let mut lines = text.lines();
    let header: Vec<&str> = lines
        .next()
        .ok_or("empty file")?
        .trim_start_matches('\u{feff}')
        .split(';')
        .map(str::trim)
        .collect();
    if header.len() < 12 || header[..12] != WEBCAN_COLUMNS {
        return Err(format!(
            "unexpected webCAN header {header:?}; expected {WEBCAN_COLUMNS:?}"
        ));
    }
    let mut trace = Trace::new(name);
    for (n, line) in lines.enumerate() {
        let c: Vec<&str> = line.split(';').map(str::trim).collect();
        if c.len() < 12 || line.trim().is_empty() {
            continue;
        }
        if c[6] != "0" && !c[6].is_empty() || c[10] == "1" {
            continue;
        }
        let err = |m: &str| format!("line {}: {m}", n + 2);
        let t: f64 = c[0].parse().map_err(|_| err("bad TimestampEpoch"))?;
        let ch = c[1]
            .parse::<u8>()
            .unwrap_or(1)
            .saturating_sub(1)
            .min(CHANNEL_MAX);
        let id =
            u32::from_str_radix(c[2].trim_start_matches("0x"), 16).map_err(|_| err("bad ID"))?;
        let data = hex_to_bytes(c[11]).ok_or_else(|| err("bad DataBytes"))?;
        trace.push((t * 1e6).round() as u64, key_of(id, c[3] == "1", ch), &data);
    }
    trace.sort();
    Ok(trace)
}

/// candump log format: `(1436509052.249713) can0 123#DEADBEEF` (CAN-FD: `123##1DEADBEEF`).
/// Interfaces map to channels 0..=3 in order of appearance.
pub fn parse_candump(text: &str, name: &str) -> Result<Trace, String> {
    let mut trace = Trace::new(name);
    let mut ifaces: Vec<String> = vec![];
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let err = |m: &str| format!("line {}: {m}: '{line}'", n + 1);
        let mut parts = line.split_whitespace();
        let ts = parts.next().ok_or_else(|| err("missing timestamp"))?;
        let t: f64 = ts
            .trim_matches(|c| c == '(' || c == ')')
            .parse()
            .map_err(|_| err("bad timestamp"))?;
        let iface = parts.next().ok_or_else(|| err("missing interface"))?;
        let frame = parts.next().ok_or_else(|| err("missing frame"))?;
        let ch = match ifaces.iter().position(|i| i == iface) {
            Some(p) => p,
            None => {
                ifaces.push(iface.to_string());
                ifaces.len() - 1
            }
        };
        if ch > CHANNEL_MAX as usize {
            return Err(err("more than 4 interfaces"));
        }
        let (id_s, rest) = frame.split_once('#').ok_or_else(|| err("missing '#'"))?;
        if rest.starts_with('R') {
            continue;
        }
        let data = match rest.strip_prefix('#') {
            Some(fd) => hex_to_bytes(fd.get(1..).unwrap_or("")),
            None => hex_to_bytes(rest),
        }
        .ok_or_else(|| err("bad data"))?;
        let id = u32::from_str_radix(id_s, 16).map_err(|_| err("bad id"))?;
        let ext = id_s.len() > 3;
        if id & 0x2000_0000 != 0 && ext {
            continue; // error frame
        }
        trace.push(
            (t * 1e6).round() as u64,
            key_of(id & 0x1FFF_FFFF, ext, ch as u8),
            &data,
        );
    }
    trace.sort();
    Ok(trace)
}

/// Auto-detects webCAN CSV or candump text.
pub fn parse_log(text: &str, name: &str) -> Result<Trace, String> {
    let first = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim_start_matches('\u{feff}')
        .trim();
    if first.starts_with("TimestampEpoch") {
        parse_webcan_csv(text, name)
    } else if first.starts_with('(') {
        parse_candump(text, name)
    } else {
        Err("unrecognised log format: expected a webCAN CSV (TimestampEpoch;BusChannel;...) or a candump log ((ts) can0 123#...)".into())
    }
}

/// Reference sidecar CSV: `epoch;kind;label;value` with kind value | anchor | event.
pub fn parse_sidecar(text: &str) -> Result<Vec<RefSample>, String> {
    let mut lines = text.lines();
    let header: Vec<String> = lines
        .next()
        .ok_or("empty sidecar")?
        .trim_start_matches('\u{feff}')
        .split([';', ','])
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    let col = |n: &str| header.iter().position(|h| h == n);
    let (Some(ce), Some(ck)) = (col("epoch"), col("kind")) else {
        return Err("sidecar needs columns epoch;kind;label;value".into());
    };
    let (cl, cv) = (col("label"), col("value"));
    let mut out = vec![];
    for line in lines {
        let c: Vec<&str> = line.split([';', ',']).map(str::trim).collect();
        let (Some(t), Some(kind)) = (
            c.get(ce).and_then(|v| v.parse::<f64>().ok()),
            c.get(ck).and_then(|k| RefKind::parse(k)),
        ) else {
            continue;
        };
        let value = cv
            .and_then(|i| c.get(i))
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(f64::NAN);
        if kind != RefKind::Event && !value.is_finite() {
            continue;
        }
        out.push(RefSample {
            t_us: (t * 1e6).round() as u64,
            kind,
            value,
            label: cl
                .and_then(|i| c.get(i))
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string()),
        });
    }
    out.sort_by_key(|r| r.t_us);
    Ok(out)
}

/// Parses an ID list like `["0x7E8", "0x7DF@1"]` into keys (channel suffix optional).
pub fn parse_ids(ids: &[String]) -> Result<BTreeSet<u32>, String> {
    ids.iter()
        .map(|s| {
            crate::frame::parse_key(s)
                .or_else(|| parse_can_id(s).map(|(i, e)| key_of(i, e, 0)))
                .ok_or_else(|| format!("invalid CAN id '{s}'"))
        })
        .collect()
}

#[cfg(test)]
mod persist_tests {
    use super::*;

    #[test]
    fn round_trips_frames_and_reference_with_gaps() {
        let mut t = Trace::new("r1");
        t.push(1_000, key_of(0x2E4, false, 0), &[1, 2, 3]);
        t.push(2_000, key_of(0x1F5, false, 1), &[9; 64]);
        t.add_reference(RefSample { t_us: 1_500, kind: RefKind::Value, value: 4.5, label: None });
        t.add_reference(RefSample { t_us: 1_600, kind: RefKind::Value, value: f64::NAN, label: None });
        t.add_reference(RefSample { t_us: 1_700, kind: RefKind::Event, value: f64::NAN, label: Some("step 1: Centre = 0".into()) });
        t.reference_source = Some("ui".into());
        let mut b = vec![];
        t.write_to(&mut b).unwrap();
        let u = Trace::read_from(&mut b.as_slice()).unwrap();
        assert_eq!(u.name, "r1");
        assert_eq!(u.frames().map(|(a, k, d)| (a, k, d.to_vec())).collect::<Vec<_>>(), t.frames().map(|(a, k, d)| (a, k, d.to_vec())).collect::<Vec<_>>());
        assert_eq!(u.reference.len(), 3);
        assert!(u.reference[1].value.is_nan());
        assert_eq!(u.reference[2].label.as_deref(), Some("step 1: Centre = 0"));
        assert_eq!((u.start_us, u.end_us, u.reference_source.as_deref()), (Some(1_000), Some(2_000), Some("ui")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports() {
        let csv = "TimestampEpoch;BusChannel;ID;IDE;DLC;DataLength;Dir;EDL;BRS;ESI;RTR;DataBytes\n\
                   1700000000.5;1;1A0;0;8;8;0;0;0;0;0;0011223344556677\n\
                   1700000000.4;2;18FEF100;1;2;2;0;0;0;0;0;AABB\n\
                   1700000000.6;1;7DF;0;8;8;1;0;0;0;0;0201";
        let t = parse_log(csv, "w").unwrap();
        assert_eq!(t.len(), 2);
        let f: Vec<_> = t.frames().collect();
        assert_eq!(f[0].1, key_of(0x18FE_F100, true, 1));
        assert_eq!(f[1].2, &[0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77]);
        assert!((t.duration_s() - 0.1).abs() < 1e-6);

        let dump = "(1.000000) can0 1A0#0102\n(1.010000) can1 1A0#03\n(1.020000) can0 18DAF110##1"
            .to_string()
            + &"00".repeat(12)
            + "\n(1.03) can0 123#R";
        let t = parse_log(&dump, "d").unwrap();
        assert_eq!(t.keys().len(), 3);
        let g = t.groups();
        assert_eq!(g[&key_of(0x18DA_F110, true, 0)].width, 12);
        assert_eq!(g[&key_of(0x1A0, false, 1)].row(0), &[3]);

        let sc = parse_sidecar("epoch;kind;label;value\n1.5;value;speed;10\n1.0;anchor;s;0\n2;event;press;\n3;note;x;1").unwrap();
        assert_eq!(sc.len(), 3);
        assert_eq!(sc[0].kind, RefKind::Anchor);
    }

    #[test]
    fn samplers() {
        let mut t = Trace::new("r");
        for (i, v) in [(1.0, 10.0), (2.0, 20.0)] {
            t.add_reference(RefSample {
                t_us: (i * 1e6) as u64,
                kind: RefKind::Value,
                value: v,
                label: None,
            });
        }
        let s = Sampler::for_trace(&t, None).unwrap();
        assert!(s.at(0.5, 0.0).is_nan());
        assert_eq!(s.at(1.5, 0.0), 10.0);
        assert_eq!(s.at(1.2, 0.5), 10.0);
        assert_eq!(s.at(1.6, 0.5), 20.0);
        t.add_reference(RefSample {
            t_us: 5_000_000,
            kind: RefKind::Anchor,
            value: 3.0,
            label: None,
        });
        let w = Sampler::for_trace(&t, Some(1.0)).unwrap();
        assert_eq!(w.at(5.5, 0.0), 3.0);
        assert!(w.at(6.5, 0.0).is_nan());
        assert_eq!(grid(0.0, 1.0, 10.0, 1000).len(), 11);
    }
}
