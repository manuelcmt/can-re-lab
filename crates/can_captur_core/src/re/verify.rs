//! Gates a decoded signal against the reference: PASS / UNCONFIRMED. Scores parked (steady) and
//! moving segments separately ("matches when parked, diverges in motion" = scrambled field),
//! checks plausibility (wraps) and absolute agreement (bias, slope); anchor holds and event
//! references have their own checks. Ported from CSS Electronics' `verify.py` (MIT), simplified.

use serde::Serialize;

use super::bitsearch::plausibility;
use super::correlate::{analysis_grid, field_series, lags};
use super::field::FieldSpec;
use super::stats::{linear_fit, mean, median, ptp, round_to, spearman};
use super::trace::{RefKind, Sampler, Trace};

pub const PASS_SPEARMAN: f64 = 0.90;
pub const MAX_GAP: f64 = 0.25;
pub const MAX_WRAP: f64 = 0.02;
pub const MIN_PLAUSIBILITY: f64 = 0.5;

#[derive(Debug, Clone, Serialize)]
pub struct AnchorCheck {
    pub value: f64,
    pub decoded: f64,
    pub error: f64,
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifyReport {
    pub verdict: &'static str,
    pub mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lag_s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spearman: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steady_spearman: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moving_spearman: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slope: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bias_pct: Option<f64>,
    pub plausibility: f64,
    pub wrap_rate: f64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub anchors: Vec<AnchorCheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_hit_rate: Option<f64>,
    pub reasons: Vec<String>,
    pub next_action: String,
}

pub struct VerifyOptions {
    pub max_lag_s: f64,
    pub ref_window_s: Option<f64>,
}

impl Default for VerifyOptions {
    fn default() -> Self {
        Self {
            max_lag_s: 2.0,
            ref_window_s: None,
        }
    }
}

pub fn verify(
    trace: &Trace,
    key: u32,
    spec: &FieldSpec,
    factor: f64,
    offset: f64,
    opts: &VerifyOptions,
) -> Result<VerifyReport, String> {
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
    let raw_u: Vec<f64> = (0..g.len())
        .filter_map(|i| ex.raw(g.row(i)).map(|v| v as f64))
        .collect();
    let p = plausibility(&raw_u, spec.length);
    let decode_row = |i: usize| ex.value(g.row(i)).map(|v| v * factor + offset);
    let mut reasons = vec![];
    let has = |k| trace.reference.iter().any(|r| r.kind == k);

    // events: the signal must change around the markers, and rarely elsewhere
    if !has(RefKind::Value) && !has(RefKind::Anchor) && has(RefKind::Event) {
        let ev = trace.event_times();
        let changes: Vec<f64> = (1..g.len())
            .filter(|i| decode_row(*i) != decode_row(i - 1))
            .map(|i| g.t[i])
            .collect();
        let near = |t: f64| ev.iter().any(|e| t >= e - 0.5 && t <= e + 2.0);
        let hits = ev
            .iter()
            .filter(|e| changes.iter().any(|t| *t >= *e - 0.5 && *t <= *e + 2.0))
            .count();
        let spurious = changes.iter().filter(|t| !near(**t)).count();
        let hr = hits as f64 / ev.len() as f64;
        if hr < 0.8 {
            reasons.push(format!("changes at only {hits} of {} events", ev.len()));
        }
        if spurious > ev.len() {
            reasons.push(format!("{spurious} changes away from any event"));
        }
        let pass = reasons.is_empty();
        return Ok(VerifyReport {
            verdict: if pass { "PASS" } else { "UNCONFIRMED" },
            mode: "events",
            lag_s: None,
            spearman: None,
            steady_spearman: None,
            moving_spearman: None,
            slope: None,
            bias_pct: None,
            plausibility: p.score,
            wrap_rate: p.wrap_rate,
            anchors: vec![],
            event_hit_rate: Some(round_to(hr, 3)),
            reasons,
            next_action: if pass {
                "register/keep the signal".into()
            } else {
                "capture more events or try the next event candidate".into()
            },
        });
    }

    let sampler = Sampler::for_trace(trace, opts.ref_window_s)?;
    if let Sampler::Windowed { t, v, window, .. } = &sampler {
        // holds: decoded median inside each anchor window vs the anchor value
        let span = ptp(v)
            .max(v.iter().fold(0.0f64, |m, x| m.max(x.abs())))
            .max(1e-9);
        let anchors: Vec<AnchorCheck> = t
            .iter()
            .zip(v)
            .filter_map(|(ta, va)| {
                let d: Vec<f64> = (0..g.len())
                    .filter(|i| g.t[*i] >= *ta && g.t[*i] <= ta + window)
                    .filter_map(decode_row)
                    .collect();
                (!d.is_empty()).then(|| {
                    let m = median(&d);
                    AnchorCheck {
                        value: *va,
                        decoded: round_to(m, 4),
                        error: round_to(m - va, 4),
                        ok: (m - va).abs() <= 0.03 * span,
                    }
                })
            })
            .collect();
        let bad = anchors.iter().filter(|a| !a.ok).count();
        if anchors.is_empty() {
            reasons.push("no frames inside the anchor windows".into());
        } else if bad > 0 {
            reasons.push(format!(
                "{bad} of {} anchors decode more than 3% off",
                anchors.len()
            ));
        }
        if p.wrap_rate > MAX_WRAP {
            reasons.push(format!(
                "decoded field wraps ({:.1}% of frames)",
                p.wrap_rate * 100.0
            ));
        }
        let pass = reasons.is_empty();
        return Ok(VerifyReport {
            verdict: if pass { "PASS" } else { "UNCONFIRMED" },
            mode: "holds",
            lag_s: None,
            spearman: None,
            steady_spearman: None,
            moving_spearman: None,
            slope: None,
            bias_pct: None,
            plausibility: p.score,
            wrap_rate: p.wrap_rate,
            anchors,
            event_hit_rate: None,
            reasons,
            next_action: if pass {
                "confirmed at the held values; also validate on a sweep if possible".into()
            } else {
                "recheck scale/offset with fit_signal, or the geometry with bitsearch_signal".into()
            },
        });
    }

    let grid = analysis_grid(trace, &sampler);
    if grid.len() < 20 {
        return Err("the reference overlaps fewer than 1 s of the recording".into());
    }
    let idx = g.hold_indices(&grid);
    let dec: Vec<f64> = field_series(&g, &idx, &ex)
        .iter()
        .map(|v| v * factor + offset)
        .collect();
    let (mut best, mut best_lag) = (f64::NEG_INFINITY, 0.0);
    for lag in lags(opts.max_lag_s, 41) {
        let r: Vec<f64> = grid.iter().map(|q| sampler.at(*q, lag)).collect();
        let s = spearman(&dec, &r);
        if s > best + 1e-9 {
            best = s;
            best_lag = lag;
        }
    }
    let r: Vec<f64> = grid.iter().map(|q| sampler.at(*q, best_lag)).collect();
    let range = ptp(&r).max(1e-9);
    // steady where the reference moves < 5% of its range within +-0.5 s
    let half = (0.5 * super::correlate::GRID_HZ) as usize;
    let steady: Vec<bool> = (0..r.len())
        .map(|i| {
            let w = &r[i.saturating_sub(half)..(i + half + 1).min(r.len())];
            ptp(w) < 0.05 * range
        })
        .collect();
    let subset = |want: bool| -> Option<f64> {
        let (a, b): (Vec<f64>, Vec<f64>) = dec
            .iter()
            .zip(&r)
            .zip(&steady)
            .filter(|((x, y), s)| **s == want && x.is_finite() && y.is_finite())
            .map(|((x, y), _)| (*x, *y))
            .unzip();
        (a.len() >= 30 && ptp(&b) > 0.0).then(|| spearman(&a, &b))
    };
    let (ss, ms) = (subset(true), subset(false));
    let (slope, _, _) = linear_fit(&dec, &r);
    let err: Vec<f64> = dec
        .iter()
        .zip(&r)
        .filter(|(a, b)| a.is_finite() && b.is_finite())
        .map(|(a, b)| a - b)
        .collect();
    let bias_pct = mean(&err) / range * 100.0;
    if best < PASS_SPEARMAN {
        reasons.push(format!("Spearman {:.3} < {PASS_SPEARMAN}", best));
    }
    if let (Some(s), Some(m)) = (ss, ms) {
        if s - m > MAX_GAP {
            reasons.push(format!(
                "matches when steady ({s:.2}) but not in motion ({m:.2}): scrambled/partial field"
            ));
        }
    }
    if p.wrap_rate > MAX_WRAP {
        reasons.push(format!(
            "decoded field wraps ({:.1}% of frames): wrong width or byte order",
            p.wrap_rate * 100.0
        ));
    }
    if p.score < MIN_PLAUSIBILITY {
        reasons.push(format!("low plausibility {}", p.score));
    }
    if best >= PASS_SPEARMAN && ((slope - 1.0).abs() > 0.05 || bias_pct.abs() > 5.0) {
        reasons.push(format!(
            "tracks the reference but the scale/offset is off (slope {:.3}, bias {:.1}% of range)",
            slope, bias_pct
        ));
    }
    let pass = reasons.is_empty();
    Ok(VerifyReport {
        verdict: if pass { "PASS" } else { "UNCONFIRMED" },
        mode: "continuous",
        lag_s: Some(round_to(best_lag, 2)),
        spearman: Some(round_to(best, 4)),
        steady_spearman: ss.map(|v| round_to(v, 4)),
        moving_spearman: ms.map(|v| round_to(v, 4)),
        slope: Some(round_to(slope, 4)),
        bias_pct: Some(round_to(bias_pct, 2)),
        plausibility: p.score,
        wrap_rate: p.wrap_rate,
        anchors: vec![],
        event_hit_rate: None,
        reasons,
        next_action: if pass {
            "PASS: keep the signal; verifying on a second recording is the strongest check against overfitting".into()
        } else {
            "UNCONFIRMED is a stop: re-run bitsearch_signal, capture another sweep, or reconsider the geometry; do not blame the reference".into()
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::key_of;
    use crate::re::correlate::tests::synthetic;

    #[test]
    fn pass_and_unconfirmed() {
        let t = synthetic(0.4);
        let k = key_of(0x1F5, false, 0);
        let ok = verify(
            &t,
            k,
            &FieldSpec::little(16, 16, false),
            0.01,
            0.0,
            &Default::default(),
        )
        .unwrap();
        assert_eq!(ok.verdict, "PASS", "{ok:#?}");
        assert!((ok.lag_s.unwrap() - 0.4).abs() <= 0.1);
        // wrong byte order
        let bad = verify(
            &t,
            k,
            &FieldSpec::big(23, 16, false),
            0.01,
            0.0,
            &Default::default(),
        )
        .unwrap();
        assert_eq!(bad.verdict, "UNCONFIRMED", "{bad:#?}");
        // right field, wrong scale
        let sc = verify(
            &t,
            k,
            &FieldSpec::little(16, 16, false),
            0.02,
            0.0,
            &Default::default(),
        )
        .unwrap();
        assert_eq!(sc.verdict, "UNCONFIRMED");
        assert!(sc.reasons.iter().any(|r| r.contains("scale")), "{sc:#?}");
    }
}
