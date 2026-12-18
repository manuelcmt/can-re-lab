//! Bus survey: per-ID rate/jitter, byte classes (static | counter | checksum | signal), changing
//! bits and, against a baseline recording, what became active. Shrinks the search space before
//! correlating. Ported from CSS Electronics' `survey.py` (MIT).

use std::collections::BTreeMap;

use serde::Serialize;

use super::stats::round_to;
use super::trace::{Group, Trace};
use crate::frame::hex_bytes;

#[derive(Debug, Clone, Serialize)]
pub struct ByteInfo {
    pub byte: u16,
    pub class: &'static str,
    pub distinct: usize,
    pub entropy: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Delta {
    pub new_id: bool,
    /// Bytes static in the baseline that change now.
    pub newly_active_bytes: Vec<u16>,
    /// Bits (Intel numbering) that change now but did not change in the baseline.
    pub newly_changing_bits: String,
    pub newly_changing_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SurveyId {
    pub id: String,
    pub frames: usize,
    pub hz: f64,
    pub jitter_ms: f64,
    pub len: usize,
    pub latest: String,
    /// One char per byte: `.` static, `C` counter, `X` checksum-like, `S` signal.
    pub byte_map: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub bytes: Vec<ByteInfo>,
    /// Changing bits as Intel-numbered runs, e.g. "8-15,20".
    #[serde(skip_serializing_if = "String::is_empty")]
    pub changing_bits: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repeat_unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<Delta>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SurveyReport {
    pub recording: String,
    pub unique_ids: usize,
    pub static_ids: usize,
    pub duration_s: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline: Option<String>,
    pub ids: Vec<SurveyId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<usize>,
    pub notes: Vec<&'static str>,
}

fn entropy(col: &[u8]) -> f64 {
    let mut counts = [0usize; 256];
    for b in col {
        counts[*b as usize] += 1;
    }
    let n = col.len() as f64;
    counts
        .iter()
        .filter(|c| **c > 0)
        .map(|c| {
            let p = *c as f64 / n;
            -p * p.log2()
        })
        .sum()
}

fn counter_fraction(col: &[u8], f: impl Fn(u8) -> u8, modulo: u16) -> f64 {
    if col.len() < 3 {
        return 0.0;
    }
    let inc = col
        .windows(2)
        .filter(|w| (f(w[1]) as u16 + modulo - f(w[0]) as u16) % modulo == 1)
        .count();
    inc as f64 / (col.len() - 1) as f64
}

/// static | counter | checksum | signal for one time-ordered byte column.
pub fn classify_byte(col: &[u8]) -> (&'static str, Option<&'static str>) {
    let mut seen = [false; 256];
    let mut distinct = 0;
    for b in col {
        if !seen[*b as usize] {
            seen[*b as usize] = true;
            distinct += 1;
        }
    }
    if distinct <= 1 {
        return ("static", None);
    }
    for (name, frac) in [
        ("byte", counter_fraction(col, |b| b, 256)),
        ("low_nibble", counter_fraction(col, |b| b & 0x0F, 16)),
        ("high_nibble", counter_fraction(col, |b| b >> 4, 16)),
    ] {
        if frac >= 0.9 {
            return ("counter", Some(name));
        }
    }
    let change_rate =
        col.windows(2).filter(|w| w[0] != w[1]).count() as f64 / (col.len() - 1).max(1) as f64;
    let e = entropy(col);
    // Checksum/CRC-like: changes almost every frame and is spread over the byte. Short captures
    // cannot reach the 7.5-bit entropy of a long one, so fall back to "mostly unique values".
    let spread = e >= 7.5 || (col.len() < 400 && distinct as f64 >= 0.6 * col.len() as f64);
    if change_rate >= 0.9 && spread {
        return ("checksum", None);
    }
    ("signal", None)
}

/// Changing bits (Intel numbering) of a group, as a bitmask vector.
pub fn changing_bits(g: &Group) -> Vec<bool> {
    let nbits = g.width * 8;
    let mut out = vec![false; nbits];
    for i in 1..g.len() {
        let (a, b) = (g.row(i - 1), g.row(i));
        for (byte, (x, y)) in a.iter().zip(b).enumerate() {
            let d = x ^ y;
            if d != 0 {
                for bit in 0..8 {
                    if d >> bit & 1 == 1 {
                        out[byte * 8 + bit] = true;
                    }
                }
            }
        }
    }
    out
}

pub fn runs(bits: &[bool]) -> String {
    let mut parts = vec![];
    let mut i = 0;
    while i < bits.len() {
        if bits[i] {
            let s = i;
            while i + 1 < bits.len() && bits[i + 1] {
                i += 1;
            }
            parts.push(if s == i {
                s.to_string()
            } else {
                format!("{s}-{i}")
            });
        }
        i += 1;
    }
    parts.join(",")
}

fn repeat_unit(v: &[u8]) -> Option<String> {
    let n = v.len();
    [1usize, 2, 4]
        .into_iter()
        .find(|p| *p < n && n.is_multiple_of(*p) && (0..n).all(|i| v[i] == v[i % p]))
        .map(|p| hex_bytes(&v[..p]).replace(' ', ""))
}

struct Analysed {
    info: SurveyId,
    classes: Vec<&'static str>,
    changing: Vec<bool>,
}

fn analyse(g: &Group) -> Analysed {
    let n = g.len();
    let mut bytes = vec![];
    let mut classes = vec![];
    let mut map = String::new();
    for b in 0..g.width {
        let col: Vec<u8> = (0..n).map(|i| g.row(i)[b]).collect();
        let (class, counter) = classify_byte(&col);
        classes.push(class);
        map.push(match class {
            "static" => '.',
            "counter" => 'C',
            "checksum" => 'X',
            _ => 'S',
        });
        if class != "static" {
            let mut distinct = col.clone();
            distinct.sort_unstable();
            distinct.dedup();
            bytes.push(ByteInfo {
                byte: b as u16,
                class,
                distinct: distinct.len(),
                entropy: round_to(entropy(&col), 2),
                counter,
            });
        }
    }
    let dts: Vec<f64> = g.t.windows(2).map(|w| w[1] - w[0]).collect();
    let mean_dt = super::stats::mean(&dts);
    let jitter = if dts.len() > 1 {
        (dts.iter().map(|d| (d - mean_dt).powi(2)).sum::<f64>() / dts.len() as f64).sqrt()
    } else {
        0.0
    };
    let latest = g.row(n - 1);
    let last_len = g.lens[n - 1] as usize;
    let changing = changing_bits(g);
    let all_static = classes.iter().all(|c| *c == "static");
    Analysed {
        info: SurveyId {
            id: g.id(),
            frames: n,
            hz: if mean_dt > 0.0 {
                round_to(1.0 / mean_dt, 1)
            } else {
                0.0
            },
            jitter_ms: round_to(jitter * 1000.0, 2),
            len: g.width,
            latest: hex_bytes(&latest[..last_len]),
            byte_map: map,
            bytes,
            changing_bits: runs(&changing),
            repeat_unit: if all_static {
                repeat_unit(&latest[..last_len])
            } else {
                None
            },
            delta: None,
        },
        classes,
        changing,
    }
}

pub fn survey(trace: &Trace, baseline: Option<&Trace>, limit: usize) -> SurveyReport {
    let base: BTreeMap<u32, Analysed> = baseline
        .map(|b| b.groups().iter().map(|(k, g)| (*k, analyse(g))).collect())
        .unwrap_or_default();
    let mut ids: Vec<(usize, SurveyId)> = vec![];
    let mut static_ids = 0;
    for (k, g) in trace.groups() {
        let mut a = analyse(&g);
        if a.classes.iter().all(|c| *c == "static") {
            static_ids += 1;
        }
        let mut score = a.changing.iter().filter(|b| **b).count();
        if baseline.is_some() {
            let d = match base.get(&k) {
                None => Delta {
                    new_id: true,
                    newly_active_bytes: (0..g.width as u16).collect(),
                    newly_changing_bits: runs(&a.changing),
                    newly_changing_count: a.changing.iter().filter(|b| **b).count(),
                },
                Some(b) => {
                    let newly: Vec<bool> = a
                        .changing
                        .iter()
                        .enumerate()
                        .map(|(i, c)| *c && !b.changing.get(i).copied().unwrap_or(false))
                        .collect();
                    Delta {
                        new_id: false,
                        newly_active_bytes: a
                            .classes
                            .iter()
                            .enumerate()
                            .filter(|(i, c)| {
                                **c != "static"
                                    && b.classes.get(*i).copied().unwrap_or("static") == "static"
                            })
                            .map(|(i, _)| i as u16)
                            .collect(),
                        newly_changing_bits: runs(&newly),
                        newly_changing_count: newly.iter().filter(|b| **b).count(),
                    }
                }
            };
            score += d.newly_changing_count * 100;
            a.info.delta = Some(d);
        }
        ids.push((score, a.info));
    }
    let unique = ids.len();
    if baseline.is_some() {
        ids.sort_by_key(|x| std::cmp::Reverse(x.0));
    }
    let truncated = (ids.len() > limit).then(|| ids.len() - limit);
    ids.truncate(limit);
    SurveyReport {
        recording: trace.name.clone(),
        unique_ids: unique,
        static_ids,
        duration_s: round_to(trace.duration_s(), 2),
        baseline: baseline.map(|b| b.name.clone()),
        ids: ids.into_iter().map(|(_, i)| i).collect(),
        truncated,
        notes: vec![
            "Counters are excluded from correlation; checksum-like bytes are only a hint (a wide signal's low byte can look similar).",
            "Do not decide from a calm scan: the delta against a baseline plus correlation against a reference decide.",
            "A static payload made of a repeating unit (e.g. 8x 0x80) is usually unused/zeroed channels, not N signals.",
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::key_of;

    #[test]
    fn classifies_and_diffs() {
        let mut base = Trace::new("base");
        let mut act = Trace::new("act");
        for i in 0..300u64 {
            let ctr = (i % 16) as u8;
            let row = [ctr, 0x80, 0x80, 0, (i * 37 % 251) as u8 ^ 0x5A, 0, 0, 0];
            base.push(i * 10_000, key_of(0x100, false, 0), &row);
            let mut r2 = row;
            r2[3] = (i / 20) as u8; // a slowly rising signal during the action
            act.push(i * 10_000, key_of(0x100, false, 0), &r2);
        }
        act.push(5, key_of(0x200, false, 0), &[1]);
        let r = survey(&act, Some(&base), 10);
        assert_eq!(r.unique_ids, 2);
        let top = &r.ids[0];
        assert_eq!(top.id, "0x100");
        assert_eq!(top.byte_map, "C..SX...");
        assert_eq!(top.delta.as_ref().unwrap().newly_active_bytes, vec![3]);
        assert!(r.ids[1].delta.as_ref().unwrap().new_id);
        assert_eq!(runs(&[false, true, true, false, true]), "1-2,4");
    }
}
