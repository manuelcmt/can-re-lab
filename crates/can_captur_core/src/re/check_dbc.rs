//! Checks a ready-made DBC (downloaded, or from a sister car) against a recording before trusting
//! it: does it fit this bus (IDs, lengths, counters that count), and can each signal be trusted.
//! Ported from CSS Electronics' `check_dbc.py` (MIT), simplified.

use std::collections::BTreeMap;

use serde::Serialize;

use super::bitsearch::plausibility;
use super::correlate::{analysis_grid, field_series, lags};
use super::field::FieldSpec;
use super::stats::{linear_fit, ptp, round_to, spearman};
use super::trace::{Group, Sampler, Trace};
use crate::dbc::{DbcDatabase, DbcSignal};
use crate::frame::{format_can_id, key_parts};

#[derive(Debug, Clone, Serialize)]
pub struct SignalCheck {
    pub message: String,
    pub id: String,
    pub signal: String,
    pub status: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckReport {
    pub verdict: &'static str,
    pub reason: String,
    pub messages_in_dbc: usize,
    pub messages_on_bus: usize,
    pub right_length: usize,
    pub wrong_length: Vec<String>,
    pub counters_checked: usize,
    pub counters_counting: usize,
    pub status_counts: BTreeMap<&'static str, usize>,
    /// Every signal except plain "plausible" ones (those are only counted).
    pub signals: Vec<SignalCheck>,
}

fn is_counter_name(n: &str) -> bool {
    let l = n.to_ascii_lowercase();
    ["counter", "cnt", "alive", "rolling", "seq"]
        .iter()
        .any(|k| l.contains(k))
        || l.ends_with("_rc")
        || l.starts_with("rc_")
}

fn counts_up(raw: &[f64], length: u8) -> bool {
    if raw.len() < 5 {
        return false;
    }
    let m = 2f64.powi(length as i32);
    let inc = raw
        .windows(2)
        .filter(|w| ((w[1] - w[0]).rem_euclid(m) - 1.0).abs() < 1e-9)
        .count();
    inc as f64 / (raw.len() - 1) as f64 >= 0.8
}

pub fn check_dbc(trace: &Trace, db: &DbcDatabase, expect: &[String]) -> CheckReport {
    let groups = trace.groups();
    // best channel per (id, ext)
    let mut by_id: BTreeMap<u32, &Group> = BTreeMap::new();
    for (k, g) in &groups {
        let base = super::correlate::strip_channel(*k);
        if by_id.get(&base).is_none_or(|o| o.len() < g.len()) {
            by_id.insert(base, g);
        }
    }
    let sampler = Sampler::for_trace(trace, None)
        .ok()
        .filter(|s| !s.is_windowed());
    let grid = sampler
        .as_ref()
        .map(|s| analysis_grid(trace, s))
        .unwrap_or_default();
    let lag_list = lags(2.0, 9);
    let refs: Vec<Vec<f64>> = sampler
        .as_ref()
        .map(|s| {
            lag_list
                .iter()
                .map(|l| grid.iter().map(|q| s.at(*q, *l)).collect())
                .collect()
        })
        .unwrap_or_default();

    let mut signals = vec![];
    let (mut on_bus, mut right_len, mut wrong_len) = (0, 0, vec![]);
    let (mut ctr_checked, mut ctr_counting) = (0, 0);
    for (key, msg) in &db.messages {
        let id = format_can_id(msg.id, msg.is_extended);
        let Some(g) = by_id.get(key) else {
            for s in &msg.signals {
                signals.push(SignalCheck {
                    message: msg.name.clone(),
                    id: id.clone(),
                    signal: s.name.clone(),
                    status: "not_on_bus",
                    detail: String::new(),
                });
            }
            continue;
        };
        on_bus += 1;
        let observed = *g.lens.iter().max().unwrap_or(&0);
        if observed != msg.dlc {
            wrong_len.push(format!(
                "{id} {}: DBC {} bytes, bus {}",
                msg.name, msg.dlc, observed
            ));
            for s in &msg.signals {
                signals.push(SignalCheck {
                    message: msg.name.clone(),
                    id: id.clone(),
                    signal: s.name.clone(),
                    status: "wrong_length",
                    detail: format!("DBC {} bytes, bus {observed}", msg.dlc),
                });
            }
            continue;
        }
        right_len += 1;
        let idx = g.hold_indices(&grid);
        for s in &msg.signals {
            let (status, detail) =
                check_signal(g, s, &idx, &refs, &lag_list, expect.contains(&s.name));
            if is_counter_name(&s.name) && s.multiplexer.is_none() {
                if let Some(ex) = FieldSpec::from_signal(s).extractor(g.width) {
                    ctr_checked += 1;
                    let raw: Vec<f64> = (0..g.len())
                        .filter_map(|i| ex.raw(g.row(i)).map(|v| v as f64))
                        .collect();
                    if counts_up(&raw, s.length) {
                        ctr_counting += 1;
                    }
                }
            }
            signals.push(SignalCheck {
                message: msg.name.clone(),
                id: id.clone(),
                signal: s.name.clone(),
                status,
                detail,
            });
        }
    }
    let n = db.messages.len().max(1);
    let found = right_len as f64 / n as f64;
    let (verdict, reason) = if ctr_checked >= 2 {
        let f = ctr_counting as f64 / ctr_checked as f64;
        if f >= 0.6 {
            ("MATCH", format!("{ctr_counting}/{ctr_checked} counters count up; {right_len}/{n} messages present with the right length"))
        } else if f <= 0.2 {
            (
                "NO MATCH",
                format!(
                    "only {ctr_counting}/{ctr_checked} counters count: the IDs match by chance"
                ),
            )
        } else {
            (
                "UNCLEAR",
                format!("{ctr_counting}/{ctr_checked} counters count"),
            )
        }
    } else if found >= 0.7 {
        (
            "MATCH",
            format!(
                "{right_len}/{n} messages present with the right length (no counters to confirm)"
            ),
        )
    } else if found <= 0.3 {
        ("NO MATCH", format!("only {right_len}/{n} messages present with the right length (an unrelated DBC often matches 10-20% by chance)"))
    } else {
        (
            "UNCLEAR",
            format!("{right_len}/{n} messages present with the right length"),
        )
    };
    let mut status_counts = BTreeMap::new();
    for s in &signals {
        *status_counts.entry(s.status).or_insert(0) += 1;
    }
    signals.retain(|s| s.status != "plausible");
    signals.truncate(200);
    CheckReport {
        verdict,
        reason,
        messages_in_dbc: db.messages.len(),
        messages_on_bus: on_bus,
        right_length: right_len,
        wrong_length: wrong_len,
        counters_checked: ctr_checked,
        counters_counting: ctr_counting,
        status_counts,
        signals,
    }
}

fn check_signal(
    g: &Group,
    s: &DbcSignal,
    idx: &[Option<usize>],
    refs: &[Vec<f64>],
    lag_list: &[f64],
    expected: bool,
) -> (&'static str, String) {
    if s.multiplexer.is_some() {
        return ("multiplexed", "not checked".into());
    }
    let spec = FieldSpec::from_signal(s);
    let Some(ex) = spec.extractor(g.width) else {
        return ("wrong_length", "does not fit the payload".into());
    };
    let raw: Vec<f64> = (0..g.len())
        .filter_map(|i| ex.raw(g.row(i)).map(|v| v as f64))
        .collect();
    if ptp(&raw) == 0.0 {
        return (
            "no_change",
            "constant in this recording: exercise the signal".into(),
        );
    }
    let phys: Vec<f64> = (0..g.len())
        .filter_map(|i| ex.value(g.row(i)))
        .map(|v| v * s.factor + s.offset)
        .collect();
    if s.max > s.min {
        let out = phys
            .iter()
            .filter(|v| **v < s.min - 1e-9 || **v > s.max + 1e-9)
            .count();
        if out * 50 > phys.len() {
            return (
                "contradicted",
                format!("{out} values outside [{}|{}]", s.min, s.max),
            );
        }
    }
    let p = plausibility(&raw, s.length);
    if p.wrap_rate > 0.05 && !is_counter_name(&s.name) {
        return (
            "contradicted",
            format!("wraps on {:.0}% of frames", p.wrap_rate * 100.0),
        );
    }
    if refs.is_empty() {
        return ("plausible", String::new());
    }
    let series: Vec<f64> = field_series(g, idx, &ex)
        .iter()
        .map(|v| v * s.factor + s.offset)
        .collect();
    let (mut best, mut bi) = (0.0f64, 0);
    for (i, r) in refs.iter().enumerate() {
        let c = spearman(&series, r);
        if c.abs() > best.abs() {
            best = c;
            bi = i;
        }
    }
    if best.abs() >= 0.9 {
        let (slope, _, _) = linear_fit(&series, &refs[bi]);
        if (slope - 1.0).abs() <= 0.05 {
            return (
                "confirmed",
                format!(
                    "tracks the reference (Spearman {:.3}, lag {} s)",
                    best, lag_list[bi]
                ),
            );
        }
        return (
            "other_scale",
            format!(
                "tracks the reference with factor x{:.4}: wrong scale/unit, or a related quantity",
                round_to(slope, 4)
            ),
        );
    }
    if expected {
        return (
            "contradicted",
            format!(
                "expected to track the reference but Spearman is {:.2}",
                best
            ),
        );
    }
    ("plausible", String::new())
}

pub fn message_name_for(db: &DbcDatabase, key: u32) -> Option<String> {
    let (id, ext) = key_parts(key);
    db.message(id, ext).map(|m| m.name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::re::correlate::tests::synthetic;

    #[test]
    fn verdicts() {
        let t = synthetic(0.0);
        let good = DbcDatabase::parse(
            "BO_ 501 Speed: 8 X\n SG_ Counter : 0|4@1+ (1,0) [0|15] \"\" X\n SG_ VehicleSpeed : 16|16@1+ (0.01,0) [0|655.35] \"km/h\" X\n\
             BO_ 201 Noise: 2 X\n SG_ AliveCnt : 8|4@1+ (1,0) [0|15] \"\" X\n",
        )
        .unwrap();
        let r = check_dbc(&t, &good, &[]);
        assert_eq!(r.right_length, 2);
        assert_eq!(
            r.signals
                .iter()
                .find(|s| s.signal == "VehicleSpeed")
                .unwrap()
                .status,
            "confirmed",
            "{r:#?}"
        );
        let wrong = DbcDatabase::parse("BO_ 501 Speed: 8 X\n SG_ VehicleSpeed : 16|16@1+ (0.02,0) [0|1310] \"km/h\" X\nBO_ 1904 Other: 8 X\n SG_ A : 0|8@1+ (1,0) [0|255] \"\" X\nBO_ 1905 Other2: 8 X\n SG_ B : 0|8@1+ (1,0) [0|255] \"\" X\nBO_ 1906 Other3: 8 X\n SG_ C : 0|8@1+ (1,0) [0|255] \"\" X\n").unwrap();
        let r = check_dbc(&t, &wrong, &[]);
        assert_eq!(r.verdict, "NO MATCH", "{r:#?}");
        assert_eq!(
            r.signals
                .iter()
                .find(|s| s.signal == "VehicleSpeed")
                .unwrap()
                .status,
            "other_scale"
        );
    }
}
