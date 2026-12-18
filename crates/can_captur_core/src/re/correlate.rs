//! Ranks candidate (ID, byte, width, byte order) fields against a reference: continuous values via
//! lag-searched Spearman with an R^2 tie-break, momentary events via change-near-event lift.
//! Ported from CSS Electronics' `correlate.py` (MIT).

use std::collections::BTreeSet;

use serde::Serialize;

use super::field::{Extractor, FieldSpec};
use super::stats::{linear_fit, round_to, spearman, windowed_spearman};
use super::survey::classify_byte;
use super::trace::{grid, Group, Sampler, Trace};

pub const GRID_HZ: f64 = 20.0;
pub const MAX_GRID: usize = 3000;
pub const N_WINDOWS: usize = 6;

#[derive(Debug, Clone)]
pub struct CorrelateOptions {
    pub max_lag_s: f64,
    pub lag_steps: usize,
    pub ref_window_s: Option<f64>,
    /// Keys to skip (compared without the channel bits), e.g. the reference's own IDs.
    pub exclude: BTreeSet<u32>,
    pub limit: usize,
}

impl Default for CorrelateOptions {
    fn default() -> Self {
        Self {
            max_lag_s: 2.0,
            lag_steps: 21,
            ref_window_s: None,
            exclude: BTreeSet::new(),
            limit: 15,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ContinuousCandidate {
    pub id: String,
    pub byte: u16,
    pub width_bytes: u8,
    /// DBC geometry of the candidate, ready for bitsearch/fit.
    pub start_bit: u16,
    pub length: u8,
    pub byte_order: &'static str,
    pub is_signed: bool,
    pub spearman: f64,
    pub windowed_spearman: f64,
    pub r2: f64,
    pub lag_s: f64,
    pub coverage: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContinuousReport {
    pub recording: String,
    pub reference: &'static str,
    pub grid_points: usize,
    pub candidates_tested: usize,
    pub ranked: Vec<ContinuousCandidate>,
    /// Candidates whose |spearman| ties the best within 0.02: compare r2 and confirm with bitsearch.
    pub tie_group: usize,
    pub hint: String,
}

pub(crate) fn strip_channel(k: u32) -> u32 {
    k & !(3 << 29)
}

/// Field values sampled-and-held on `grid`; NaN before the first frame or when the frame is too short.
pub(crate) fn field_series(g: &Group, idx: &[Option<usize>], ex: &Extractor) -> Vec<f64> {
    let need = ex.positions.iter().max().map_or(0, |p| *p as usize / 8 + 1);
    idx.iter()
        .map(|i| match i {
            Some(i) if g.lens[*i] as usize >= need => ex.value(g.row(*i)).unwrap_or(f64::NAN),
            _ => f64::NAN,
        })
        .collect()
}

pub(crate) fn lags(max_lag: f64, steps: usize) -> Vec<f64> {
    if steps <= 1 || max_lag <= 0.0 {
        return vec![0.0];
    }
    (0..steps)
        .map(|i| -max_lag + 2.0 * max_lag * i as f64 / (steps - 1) as f64)
        .collect()
}

/// Byte classes over the whole group.
pub(crate) fn byte_classes(g: &Group) -> Vec<&'static str> {
    (0..g.width)
        .map(|b| {
            let col: Vec<u8> = (0..g.len()).map(|i| g.row(i)[b]).collect();
            classify_byte(&col).0
        })
        .collect()
}

pub fn analysis_grid(trace: &Trace, sampler: &Sampler) -> Vec<f64> {
    let (ra, rb) = sampler.span();
    let (ta, tb) = (
        trace.start_us.unwrap_or(0) as f64 / 1e6,
        trace.end_us.unwrap_or(0) as f64 / 1e6,
    );
    let (a, b) = if sampler.is_windowed() {
        (ta.max(ra), tb.min(rb))
    } else {
        (ta.max(ra), tb)
    };
    grid(a, b, GRID_HZ, MAX_GRID)
}

pub fn correlate_continuous(
    trace: &Trace,
    opts: &CorrelateOptions,
) -> Result<ContinuousReport, String> {
    let sampler = Sampler::for_trace(trace, opts.ref_window_s)?;
    let g = analysis_grid(trace, &sampler);
    if g.len() < 20 {
        return Err("the reference overlaps fewer than 1 s of the recording".into());
    }
    let lag_list = lags(opts.max_lag_s, opts.lag_steps);
    let refs: Vec<Vec<f64>> = lag_list
        .iter()
        .map(|l| g.iter().map(|q| sampler.at(*q, *l)).collect())
        .collect();
    let excluded: BTreeSet<u32> = opts.exclude.iter().map(|k| strip_channel(*k)).collect();
    let mut out = vec![];
    let mut tested = 0;
    for (key, grp) in trace.groups() {
        if excluded.contains(&strip_channel(key)) || grp.len() < 5 {
            continue;
        }
        let classes = byte_classes(&grp);
        let idx = grp.hold_indices(&g);
        let mut specs = vec![];
        for b in 0..grp.width {
            if classes[b] == "static" || classes[b] == "counter" {
                continue;
            }
            let b16 = b as u16;
            specs.push((b16, 1u8, FieldSpec::little(b16 * 8, 8, false)));
            specs.push((b16, 1, FieldSpec::little(b16 * 8, 8, true)));
            for nb in [b.wrapping_sub(1), b + 1] {
                if nb < grp.width && classes[nb] != "counter" {
                    let lo = b.min(nb) as u16;
                    // little-endian: LSB byte = lo; big-endian: MSB byte = lo
                    specs.push((lo, 2, FieldSpec::little(lo * 8, 16, false)));
                    specs.push((lo, 2, FieldSpec::little(lo * 8, 16, true)));
                    specs.push((lo, 2, FieldSpec::big(lo * 8 + 7, 16, false)));
                    specs.push((lo, 2, FieldSpec::big(lo * 8 + 7, 16, true)));
                }
            }
        }
        specs.sort_by_key(|(b, w, s)| (*b, *w, s.start_bit, s.byte_order as u8, s.is_signed));
        specs.dedup();
        for (byte, width, spec) in specs {
            let Some(ex) = spec.extractor(grp.width) else {
                continue;
            };
            let series = field_series(&grp, &idx, &ex);
            if super::stats::ptp(&series) == 0.0 {
                continue;
            }
            tested += 1;
            let (mut best, mut best_i) = (0.0f64, 0usize);
            for (i, r) in refs.iter().enumerate() {
                let s = spearman(&series, r);
                if s.abs() > best.abs() + 1e-9 {
                    best = s;
                    best_i = i;
                }
            }
            if best.abs() < 0.2 {
                continue;
            }
            let r = &refs[best_i];
            let (_, _, r2) = linear_fit(&series, r);
            let coverage = series
                .iter()
                .zip(r)
                .filter(|(a, b)| a.is_finite() && b.is_finite())
                .count() as f64
                / g.len() as f64;
            out.push(ContinuousCandidate {
                id: grp.id(),
                byte,
                width_bytes: width,
                start_bit: spec.start_bit,
                length: spec.length,
                byte_order: spec.order_str(),
                is_signed: spec.is_signed,
                spearman: round_to(best, 4),
                windowed_spearman: round_to(windowed_spearman(&series, r, N_WINDOWS), 4),
                r2: round_to(r2, 4),
                lag_s: round_to(lag_list[best_i], 2),
                coverage: round_to(coverage, 3),
            });
        }
    }
    out.sort_by(|a, b| {
        round_to(b.spearman.abs(), 2)
            .total_cmp(&round_to(a.spearman.abs(), 2))
            .then(b.r2.total_cmp(&a.r2))
            .then(
                b.windowed_spearman
                    .abs()
                    .total_cmp(&a.windowed_spearman.abs()),
            )
    });
    // keep one entry per (id, byte span) unless the variants differ materially
    let mut seen = BTreeSet::new();
    out.retain(|c| {
        seen.insert((
            c.id.clone(),
            c.byte,
            c.width_bytes,
            c.byte_order,
            c.is_signed,
        ))
    });
    let top = out.first().map_or(0.0, |c| c.spearman.abs());
    let tie_group = out
        .iter()
        .filter(|c| top - c.spearman.abs() <= 0.02)
        .count();
    out.truncate(opts.limit);
    let hint = match out.first() {
        None => "Nothing correlates. The bus may not carry this signal, the reference may not have moved enough, or the field is bit-packed: run survey_bus and try bitsearch_signal on the IDs that change.".into(),
        Some(c) if c.spearman.abs() < 0.7 => format!("Weak best match ({}). Capture a sweep with more variation, or check the reference alignment.", c.spearman),
        Some(c) => format!("Confirm the top-r2 candidates of the tie group with bitsearch_signal (can_id {}, lag_s {}). Several real carriers of the same quantity are normal.", c.id, c.lag_s),
    };
    Ok(ContinuousReport {
        recording: trace.name.clone(),
        reference: if sampler.is_windowed() {
            "anchor_windows"
        } else {
            "continuous"
        },
        grid_points: g.len(),
        candidates_tested: tested,
        ranked: out,
        tie_group,
        hint,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct EventCandidate {
    pub id: String,
    pub bit: u16,
    pub byte: u16,
    pub bit_in_byte: u8,
    pub hits: usize,
    pub events: usize,
    pub hit_rate: f64,
    pub expected: f64,
    pub lift: f64,
    pub changes: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct EventReport {
    pub recording: String,
    pub events: usize,
    pub window_s: [f64; 2],
    pub ranked: Vec<EventCandidate>,
}

/// Ranks bits whose changes cluster around the event markers more than their base rate predicts.
pub fn correlate_events(
    trace: &Trace,
    before_s: f64,
    after_s: f64,
    exclude: &BTreeSet<u32>,
    limit: usize,
) -> Result<EventReport, String> {
    let events = trace.event_times();
    if events.is_empty() {
        return Err(format!("recording '{}' has no event markers", trace.name));
    }
    let dur = trace.duration_s().max(1e-3);
    let w = before_s + after_s;
    let excluded: BTreeSet<u32> = exclude.iter().map(|k| strip_channel(*k)).collect();
    let mut out = vec![];
    for (key, g) in trace.groups() {
        if excluded.contains(&strip_channel(key)) || g.len() < 2 {
            continue;
        }
        let nbits = g.width * 8;
        let mut change_t: Vec<Vec<f64>> = vec![vec![]; nbits];
        for i in 1..g.len() {
            for (byte, (x, y)) in g.row(i - 1).iter().zip(g.row(i)).enumerate() {
                let d = x ^ y;
                for bit in 0..8 {
                    if d >> bit & 1 == 1 {
                        change_t[byte * 8 + bit].push(g.t[i]);
                    }
                }
            }
        }
        for (bit, ts) in change_t.iter().enumerate() {
            if ts.is_empty() {
                continue;
            }
            let hits = events
                .iter()
                .filter(|e| {
                    let i = ts.partition_point(|t| *t < *e - before_s);
                    i < ts.len() && ts[i] <= *e + after_s
                })
                .count();
            let rate = ts.len() as f64 / dur;
            let expected = 1.0 - (-rate * w).exp();
            let hit_rate = hits as f64 / events.len() as f64;
            let lift = hit_rate - expected;
            if hits == 0 || lift <= 0.05 {
                continue;
            }
            out.push(EventCandidate {
                id: g.id(),
                bit: bit as u16,
                byte: (bit / 8) as u16,
                bit_in_byte: (bit % 8) as u8,
                hits,
                events: events.len(),
                hit_rate: round_to(hit_rate, 3),
                expected: round_to(expected, 3),
                lift: round_to(lift, 3),
                changes: ts.len(),
            });
        }
    }
    out.sort_by(|a, b| b.lift.total_cmp(&a.lift).then(a.changes.cmp(&b.changes)));
    out.truncate(limit);
    Ok(EventReport {
        recording: trace.name.clone(),
        events: events.len(),
        window_s: [before_s, after_s],
        ranked: out,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::frame::key_of;
    use crate::re::trace::{RefKind, RefSample};

    /// 0x1F5: speed (u16 LE, 0.01 km/h) in bytes 2..3 + counter in byte 0;
    /// 0x0C9: noisy unrelated value; 0x3D1: door bit 8 toggled at the events.
    pub fn synthetic(lag_s: f64) -> Trace {
        let mut t = Trace::new("sweep");
        let mut seed = 7u32;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for i in 0..3000u64 {
            let ts = i as f64 * 0.01;
            let speed = 60.0 + 50.0 * (ts * 0.4).sin() + 10.0 * (ts * 1.3).cos();
            let raw = (speed / 0.01) as u16;
            let b = raw.to_le_bytes();
            t.push(
                i * 10_000,
                key_of(0x1F5, false, 0),
                &[i as u8 & 0xF, 0x20, b[0], b[1], 0, 0, 0, 0],
            );
            if i % 2 == 0 {
                t.push(
                    i * 10_000 + 1,
                    key_of(0x0C9, false, 0),
                    &[(rnd() & 0xFF) as u8, 3],
                );
            }
            if i % 10 == 0 {
                let open = (i / 500) % 2 == 1;
                t.push(
                    i * 10_000 + 2,
                    key_of(0x3D1, false, 0),
                    &[0, open as u8, 0, 0],
                );
            }
            if i % 5 == 0 {
                // human-ish reference: delayed, quantised to 1 km/h, one wrong input
                let rv = if i == 1500 { 0.0 } else { speed.round() };
                t.add_reference(RefSample {
                    t_us: ((ts + lag_s) * 1e6) as u64,
                    kind: RefKind::Value,
                    value: rv,
                    label: None,
                });
            }
        }
        for k in 1..6u64 {
            t.add_reference(RefSample {
                t_us: k * 5_000_000 - 200_000,
                kind: RefKind::Event,
                value: f64::NAN,
                label: Some("door".into()),
            });
        }
        t
    }

    #[test]
    fn finds_speed_and_door() {
        let t = synthetic(0.4);
        let r = correlate_continuous(&t, &CorrelateOptions::default()).unwrap();
        let c = &r.ranked[0];
        assert_eq!(
            (c.id.as_str(), c.byte, c.width_bytes, c.byte_order),
            ("0x1F5", 2, 2, "little_endian"),
            "{r:#?}"
        );
        assert!(c.spearman > 0.98 && c.r2 > 0.98, "{c:?}");
        assert!((c.lag_s - 0.4).abs() <= 0.2, "{c:?}");
        let e = correlate_events(&t, 0.5, 1.5, &BTreeSet::new(), 5).unwrap();
        assert_eq!(
            (e.ranked[0].id.as_str(), e.ranked[0].bit),
            ("0x3D1", 8),
            "{e:#?}"
        );
    }
}
