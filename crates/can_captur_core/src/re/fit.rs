//! Scale/offset derivation for a located field: Theil-Sen slope, then offset; OEM rounding gated by
//! the bias it introduces; decimal tidy-up; and a physical "rest = 0" anchor re-fit.
//! Ported from CSS Electronics' `build_dbc.py` / `common.py` (MIT), simplified.

use std::collections::BTreeMap;

use serde::Serialize;

use super::bitsearch::nearest_nice_scale;
use super::field::FieldSpec;
use super::stats::{linear_fit, median, min_max, round_sig, round_to, theil_sen};
use super::trace::{Sampler, Trace};

pub const ROUND_SCALE_TOL: f64 = 0.03;
pub const ROUND_BIAS_BUDGET: f64 = 0.01;
pub const DECIMAL_BIAS_BUDGET: f64 = 0.001;
pub const ANCHOR_BIAS_BUDGET: f64 = 0.06;
pub const ANCHOR_NEGLIGIBLE: f64 = 0.005;

#[derive(Debug, Clone)]
pub struct FitOptions {
    pub lag_s: f64,
    pub ref_window_s: Option<f64>,
    /// Known physical value at a steady state (default: auto-detect "rest = 0").
    pub anchor: Option<f64>,
    pub no_anchor: bool,
    pub no_round: bool,
    /// Drop an all-ones "value unavailable" sentinel from the fit.
    pub drop_sentinel: bool,
}

impl Default for FitOptions {
    fn default() -> Self {
        Self {
            lag_s: 0.0,
            ref_window_s: None,
            anchor: None,
            no_anchor: false,
            no_round: false,
            drop_sentinel: true,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FitResult {
    pub samples: usize,
    pub raw_range: [f64; 2],
    pub reference_range: [f64; 2],
    pub fitted_scale: f64,
    pub fitted_offset: f64,
    pub scale: f64,
    pub offset: f64,
    pub r2: f64,
    pub rmse: f64,
    /// Mean (decoded - reference) as % of the reference range, after rounding/anchoring.
    pub bias_pct: f64,
    pub min: f64,
    pub max: f64,
    pub notes: Vec<String>,
}

fn decode_bias(s0: f64, o0: f64, s1: f64, o1: f64, raw_lo: f64, raw_hi: f64, range: f64) -> f64 {
    let a = ((s1 - s0) * raw_lo + (o1 - o0)).abs();
    let b = ((s1 - s0) * raw_hi + (o1 - o0)).abs();
    a.max(b) / range.max(1e-12)
}

fn snap_offset(o: f64, range: f64) -> f64 {
    if o.abs() <= 0.02 * range {
        0.0
    } else if (o - o.round()).abs() <= 0.02 * range {
        o.round()
    } else {
        o
    }
}

fn fewest_decimals(v: f64, abs_budget: f64) -> f64 {
    for d in 0..=12 {
        let r = round_to(v, d);
        if (r - v).abs() <= abs_budget && (r != 0.0 || v == 0.0) {
            return r;
        }
    }
    v
}

/// A dense steady plateau at the low end of the reference (within 3% of range above the minimum,
/// at least max(10, 2%) of the samples) where the raw field sits at one value. With an explicit anchor
/// > the plateau is searched around that value instead. Returns (raw mode, reference level).
fn rest_cluster(raw: &[f64], refv: &[f64], anchor: Option<f64>) -> Option<(f64, f64)> {
    let (lo, hi) = min_max(refv);
    let range = hi - lo;
    if range <= 0.0 {
        return None;
    }
    let centre = anchor.unwrap_or(lo);
    let band = if anchor.is_some() { 0.03 * range } else { 0.0 };
    let idx: Vec<usize> = (0..refv.len())
        .filter(|i| refv[*i] >= centre - band && refv[*i] <= centre + 0.03 * range)
        .collect();
    if idx.len() < 10.max(refv.len() / 50) {
        return None;
    }
    let mut counts: BTreeMap<i64, usize> = BTreeMap::new();
    for i in &idx {
        *counts.entry(raw[*i].round() as i64).or_default() += 1;
    }
    let (mode, n) = counts.iter().max_by_key(|(_, c)| **c)?;
    // a real rest state holds ONE raw value; a sweep merely passing the minimum does not
    if *n * 10 < idx.len() * 3 {
        return None;
    }
    let level = median(&idx.iter().map(|i| refv[*i]).collect::<Vec<_>>());
    Some((*mode as f64, level))
}

pub type Pairs = (Vec<f64>, Vec<f64>, Vec<f64>);

/// (raw, reference, time) pairs: every frame of the ID with the lag-aligned reference.
pub fn pairs(
    trace: &Trace,
    key: u32,
    spec: &FieldSpec,
    sampler: &Sampler,
    lag: f64,
) -> Result<Pairs, String> {
    let g = trace.group(key).ok_or_else(|| {
        format!(
            "{} is not in recording '{}'",
            crate::frame::format_key(key),
            trace.name
        )
    })?;
    let ex = spec.extractor(g.width).ok_or_else(|| {
        format!(
            "{} does not fit the {}-byte payload",
            spec.describe(),
            g.width
        )
    })?;
    let (mut raw, mut refv, mut t) = (vec![], vec![], vec![]);
    for i in 0..g.len() {
        let (Some(v), r) = (ex.value(g.row(i)), sampler.at(g.t[i], lag)) else {
            continue;
        };
        if r.is_finite() {
            raw.push(v);
            refv.push(r);
            t.push(g.t[i]);
        }
    }
    if raw.len() < 5 {
        return Err("fewer than 5 frames overlap the reference".into());
    }
    Ok((raw, refv, t))
}

pub fn fit_field(
    trace: &Trace,
    key: u32,
    spec: &FieldSpec,
    opts: &FitOptions,
) -> Result<FitResult, String> {
    let sampler = Sampler::for_trace(trace, opts.ref_window_s)?;
    let (mut raw, mut refv, _) = pairs(trace, key, spec, &sampler, opts.lag_s)?;
    let mut notes = vec![];
    // all-ones "value unavailable" sentinel
    let all_ones = if spec.is_signed {
        -1.0
    } else {
        2f64.powi(spec.length as i32) - 1.0
    };
    let n_sent = raw.iter().filter(|r| **r == all_ones).count();
    if n_sent > 0 && n_sent * 7 < raw.len() && spec.length >= 4 {
        let others: Vec<f64> = raw.iter().copied().filter(|r| *r != all_ones).collect();
        let (_, hi) = min_max(&others);
        if (all_ones - hi).abs() > 0.1 * 2f64.powi(spec.length as i32) {
            if opts.drop_sentinel {
                let keep: Vec<bool> = raw.iter().map(|r| *r != all_ones).collect();
                raw = raw
                    .iter()
                    .zip(&keep)
                    .filter(|(_, k)| **k)
                    .map(|(v, _)| *v)
                    .collect();
                refv = refv
                    .iter()
                    .zip(&keep)
                    .filter(|(_, k)| **k)
                    .map(|(v, _)| *v)
                    .collect();
                notes.push(format!("dropped {n_sent} all-ones sentinel frames (raw {all_ones}, 'value unavailable') from the fit"));
            } else {
                notes.push(format!("{n_sent} frames hold the all-ones sentinel raw {all_ones}; pass drop_sentinel to exclude them"));
            }
        }
    }
    let (raw_lo, raw_hi) = min_max(&raw);
    let (ref_lo, ref_hi) = min_max(&refv);
    let range = (ref_hi - ref_lo).max(1e-9);
    if raw_hi == raw_lo {
        return Err("the field is constant where the reference is defined".into());
    }
    let (s0, o0) = theil_sen(&raw, &refv).ok_or("could not fit a slope")?;
    let (mut s, mut o) = (s0, o0);

    // physical anchor (default "rest = 0"): re-fit the line through the rest plateau
    let mut anchor: Option<(f64, f64)> = None; // (raw_rest, target)
    if !opts.no_anchor {
        if let Some((raw_rest, level)) = rest_cluster(&raw, &refv, opts.anchor) {
            // auto "rest = 0" only when the reference itself rests at ~0 there (<= 1% of range):
            // a low plateau the reference puts at, say, 2% is a held value, not the rest state
            let target = opts
                .anchor
                .or_else(|| (level.abs() <= 0.01 * range).then_some(0.0));
            if let Some(target) = target {
                let current = s * raw_rest + o;
                let frac = (target - current).abs() / range;
                if frac <= ANCHOR_NEGLIGIBLE {
                    notes.push(format!(
                        "anchor {target}: the rest state already decodes within {:.2}% of range",
                        frac * 100.0
                    ));
                    anchor = Some((raw_rest, target));
                } else if frac <= ANCHOR_BIAS_BUDGET || opts.anchor.is_some() {
                    let (mut num, mut den) = (0.0, 0.0);
                    for (x, y) in raw.iter().zip(&refv) {
                        num += (x - raw_rest) * (y - target);
                        den += (x - raw_rest).powi(2);
                    }
                    if den > 0.0 {
                        s = num / den;
                        o = target - s * raw_rest;
                        anchor = Some((raw_rest, target));
                        notes.push(format!("anchor {target}: re-fitted through the rest state (raw {raw_rest}); it decoded {} before ({:.1}% of range)", round_sig(current, 4), frac * 100.0));
                    }
                } else {
                    notes.push(format!("anchor {target}: the rest state decodes {} ({:.1}% of range off); NOT applied, the field geometry is probably wrong", round_sig(current, 4), frac * 100.0));
                }
            }
        }
    }

    if !opts.no_round {
        let (nice, rel) = nearest_nice_scale(s);
        let mut rounded = false;
        if rel <= ROUND_SCALE_TOL {
            let o_n = match anchor {
                Some((raw_rest, target)) => target - nice * raw_rest,
                None => {
                    let resid: Vec<f64> =
                        raw.iter().zip(&refv).map(|(x, y)| y - nice * x).collect();
                    snap_offset(median(&resid), range)
                }
            };
            let bias = decode_bias(s, o, nice, o_n, raw_lo, raw_hi, range);
            if bias <= ROUND_BIAS_BUDGET {
                notes.push(format!("rounded scale {} -> {nice}, offset {} -> {} (max decode shift {:.2}% of range)", round_sig(s, 6), round_sig(o, 6), round_sig(o_n, 10), bias * 100.0));
                s = nice;
                o = o_n;
                rounded = true;
            } else {
                notes.push(format!("NOT rounding scale to {nice}: it would shift the decode by {:.1}% of range (systematic bias); kept the precise fit", bias * 100.0));
            }
        }
        if !rounded {
            let budget = DECIMAL_BIAS_BUDGET * range;
            let raw_span = raw_lo.abs().max(raw_hi.abs()).max(1.0);
            let s_d = fewest_decimals(s, budget / 2.0 / raw_span);
            let o_d = fewest_decimals(o, budget / 2.0);
            if (s_d, o_d) != (s, o) {
                notes.push(format!(
                    "decimals: scale {s} -> {s_d}, offset {o} -> {o_d} (<= 0.1% of range)"
                ));
                s = s_d;
                o = o_d;
            }
        }
    }

    let decoded: Vec<f64> = raw.iter().map(|x| s * x + o).collect();
    let (_, _, r2) = linear_fit(&decoded, &refv);
    let err: Vec<f64> = decoded.iter().zip(&refv).map(|(d, y)| d - y).collect();
    let rmse = (err.iter().map(|e| e * e).sum::<f64>() / err.len() as f64).sqrt();
    let bias = super::stats::mean(&err);
    let len = spec.length as i32;
    let (rmin, rmax) = if spec.is_signed {
        (-(2f64.powi(len - 1)), 2f64.powi(len - 1) - 1.0)
    } else {
        (0.0, 2f64.powi(len) - 1.0)
    };
    let (a, b) = (rmin * s + o, rmax * s + o);
    let (nice, rel) = nearest_nice_scale(s);
    if rel > ROUND_SCALE_TOL {
        notes.push(format!("scale {} is not near a round OEM value ({nice}): double-check the geometry with bitsearch_signal", round_sig(s, 6)));
    }
    Ok(FitResult {
        samples: raw.len(),
        raw_range: [raw_lo, raw_hi],
        reference_range: [ref_lo, ref_hi],
        fitted_scale: round_sig(s0, 8),
        fitted_offset: round_sig(o0, 8),
        scale: s,
        offset: o,
        r2: round_to(r2, 5),
        rmse: round_sig(rmse, 4),
        bias_pct: round_to(bias / range * 100.0, 3),
        min: round_sig(a.min(b), 10),
        max: round_sig(a.max(b), 10),
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::key_of;
    use crate::re::correlate::tests::synthetic;

    #[test]
    fn no_rest_anchor_when_the_reference_never_rests() {
        use crate::re::trace::{RefKind, RefSample};
        // throttle swept between ~2.5% and 98%, holding ~2.4% for a while: that hold is not "0"
        let mut t = Trace::new("sweep");
        let k = key_of(0x204, false, 0);
        for i in 0..3000u64 {
            let ts = i as f64 * 0.01;
            let v = if ts < 6.0 { 2.4 } else { 50.0 + 47.5 * (ts * 0.5).sin() };
            t.push(i * 10_000, k, &[0, (v * 2.5).round() as u8]);
            if i % 5 == 0 {
                t.add_reference(RefSample { t_us: i * 10_000, kind: RefKind::Value, value: v, label: None });
            }
        }
        let f = fit_field(&t, k, &FieldSpec::little(8, 8, false), &FitOptions::default()).unwrap();
        assert!((f.scale - 0.4).abs() < 0.002, "{f:#?}");
        assert!(!f.notes.iter().any(|n| n.contains("re-fitted")), "{f:#?}");
    }

    #[test]
    fn anchors_rest_to_zero() {
        use crate::re::trace::{RefKind, RefSample};
        let mut t = Trace::new("park");
        let k = key_of(0x100, false, 0);
        for i in 0..2000u64 {
            let ts = i as f64 * 0.01;
            let v = if ts < 8.0 { 0.0 } else { (ts - 8.0) * 5.0 };
            // raw has a +3 offset at rest that a plain fit spreads across the range
            let raw = (v / 0.05) as u16 + 3;
            t.push(i * 10_000, k, &raw.to_le_bytes());
            if i % 5 == 0 {
                let noisy = if v > 0.0 { v * 1.01 } else { 0.0 };
                t.add_reference(RefSample {
                    t_us: i * 10_000,
                    kind: RefKind::Value,
                    value: noisy,
                    label: None,
                });
            }
        }
        let f = fit_field(
            &t,
            k,
            &FieldSpec::little(0, 16, false),
            &FitOptions::default(),
        )
        .unwrap();
        let decoded_rest = f.scale * 3.0 + f.offset;
        assert!(decoded_rest.abs() < 0.01, "{f:#?}");
        assert!(f.notes.iter().any(|n| n.contains("anchor 0")), "{f:#?}");
    }

    #[test]
    fn rounds_to_oem_scale() {
        let t = synthetic(0.4);
        let f = fit_field(
            &t,
            key_of(0x1F5, false, 0),
            &FieldSpec::little(16, 16, false),
            &FitOptions {
                lag_s: 0.4,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(f.scale, 0.01, "{f:#?}");
        assert!(f.offset.abs() < 0.6, "{f:#?}");
        assert!(f.r2 > 0.99);
        assert_eq!((f.min, f.max), (0.0, 655.35));
    }
}
