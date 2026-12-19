//! Exhaustive bit-level identification of a continuous field in one ID: every
//! start_bit x length x byte order x signedness, scored by lag-aligned linear R^2, a
//! reference-free plausibility check (wraps / white-noise jumps / smoothness), windowed
//! Spearman, then parsimony among nested candidates. Ported from CSS Electronics'
//! `bitsearch.py` (MIT), simplified.

use std::collections::BTreeSet;
use serde::Serialize;

use super::correlate::{analysis_grid, field_series, lags, N_WINDOWS};
use super::field::FieldSpec;
use super::stats::{linear_fit, round_sig, round_to, windowed_spearman};
use super::survey::changing_bits;
use super::trace::{Group, Sampler, Trace};

#[derive(Debug, Clone)]
pub struct BitsearchOptions {
    pub lag_s: f64,
    pub lag_refine_s: f64,
    pub min_len: u8,
    pub max_len: u8,
    pub ref_window_s: Option<f64>,
    pub top: usize,
}

impl Default for BitsearchOptions {
    fn default() -> Self {
        Self {
            lag_s: 0.0,
            lag_refine_s: 0.5,
            min_len: 4,
            max_len: 24,
            ref_window_s: None,
            top: 8,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Plausibility {
    pub wrap_rate: f64,
    pub jump_rate: f64,
    pub ac1: f64,
    pub score: f64,
}

/// Reference-free plausibility of a per-frame unsigned raw series of a `length`-bit field.
pub fn plausibility(raw_unsigned: &[f64], length: u8) -> Plausibility {
    let n = raw_unsigned.len();
    let rng = super::stats::ptp(raw_unsigned);
    if n < 8 || rng == 0.0 {
        return Plausibility {
            wrap_rate: 0.0,
            jump_rate: 0.0,
            ac1: 0.0,
            score: 0.0,
        };
    }
    let modulus = 2f64.powi(length as i32);
    let d: Vec<f64> = raw_unsigned.windows(2).map(|w| w[1] - w[0]).collect();
    let wrap = d.iter().filter(|x| x.abs() > 0.5 * modulus).count() as f64 / d.len() as f64;
    let jump = d.iter().filter(|x| x.abs() > 0.25 * rng).count() as f64 / d.len() as f64;
    let m = super::stats::mean(raw_unsigned);
    let s: Vec<f64> = raw_unsigned.iter().map(|x| x - m).collect();
    let denom: f64 = s.iter().map(|x| x * x).sum::<f64>().max(1e-12);
    let ac1 = s.windows(2).map(|w| w[0] * w[1]).sum::<f64>() / denom;
    let score = (ac1.max(0.0) * (1.0 - wrap) * (1.0 - 0.5 * jump)).clamp(0.0, 1.0);
    Plausibility {
        wrap_rate: round_to(wrap, 4),
        jump_rate: round_to(jump, 4),
        ac1: round_to(ac1, 4),
        score: round_to(score, 4),
    }
}

/// "Nice" OEM scales: m*10^k (m in 1, 2, 2.5, 5) or 2^-j.
pub fn nearest_nice_scale(scale: f64) -> (f64, f64) {
    let a = scale.abs();
    if a == 0.0 || !a.is_finite() {
        return (0.0, f64::INFINITY);
    }
    let mut best = (1.0, f64::INFINITY);
    let mut consider = |c: f64| {
        let d = (c.ln() - a.ln()).abs();
        if d < best.1 {
            best = (c, d);
        }
    };
    for k in -12..=6 {
        for m in [1.0, 2.0, 2.5, 5.0] {
            consider(m * 10f64.powi(k));
        }
    }
    for j in 0..24 {
        consider(2f64.powi(-j));
    }
    let nearest = best.0;
    (nearest.copysign(scale), (a - nearest).abs() / nearest)
}

#[derive(Debug, Clone, Serialize)]
pub struct BitCandidate {
    pub start_bit: u16,
    pub length: u8,
    pub byte_order: &'static str,
    pub is_signed: bool,
    pub r2: f64,
    pub plausibility: f64,
    pub wrap_rate: f64,
    pub windowed_spearman: f64,
    /// Fitted physical-per-raw scale (its sign comes from the fit).
    pub scale: f64,
    pub offset: f64,
    pub lag_s: f64,
    pub byte_aligned: bool,
    #[serde(skip)]
    spec: FieldSpec,
}

impl BitCandidate {
    pub fn spec(&self) -> FieldSpec {
        self.spec
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BitsearchReport {
    pub id: String,
    pub frames: usize,
    pub changing_bits: String,
    pub candidates_tested: usize,
    pub winner: Option<BitCandidate>,
    pub decision: String,
    pub top: Vec<BitCandidate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale_check: Option<String>,
}

fn significance_positions(spec: &FieldSpec, width: usize) -> Vec<u16> {
    spec.positions(width).unwrap_or_default()
}

/// Flip rate (changes per frame) of every bit.
fn flip_rates(g: &Group) -> Vec<f64> {
    let nbits = g.width * 8;
    let mut c = vec![0usize; nbits];
    for i in 1..g.len() {
        for (byte, (x, y)) in g.row(i - 1).iter().zip(g.row(i)).enumerate() {
            let d = x ^ y;
            for bit in 0..8 {
                if d >> bit & 1 == 1 {
                    c[byte * 8 + bit] += 1;
                }
            }
        }
    }
    let n = (g.len().max(2) - 1) as f64;
    c.into_iter().map(|v| v as f64 / n).collect()
}

/// True when `narrow`'s bits are a subset of `wide`'s.
fn nested(narrow: &[u16], wide: &[u16]) -> bool {
    narrow.len() < wide.len() && narrow.iter().all(|b| wide.contains(b))
}

/// The wide field's extra LSBs (below the narrow field) continue the flip-rate cascade of a real
/// value: going LSB-ward each extra bit flips at least about as often as the bit above it, or sits
/// in the saturated LSB region (>= 60% of the busiest bit of the field). A rolling counter or an
/// unrelated field below breaks the cascade.
fn extra_lsbs_continue(narrow: &[u16], wide: &[u16], rates: &[f64]) -> bool {
    let Some(j) = wide.iter().position(|b| *b == narrow[0]) else {
        return false;
    };
    if j == 0 {
        return false;
    }
    let max = wide.iter().map(|b| rates[*b as usize]).fold(0.0, f64::max);
    (0..j).all(|m| {
        let (below, above) = (rates[wide[m] as usize], rates[wide[m + 1] as usize]);
        below > 0.0 && (below >= 0.9 * above || below >= 0.6 * max)
    })
}

pub fn bitsearch(
    trace: &Trace,
    key: u32,
    opts: &BitsearchOptions,
) -> Result<BitsearchReport, String> {
    let g = trace.group(key).ok_or_else(|| {
        format!(
            "{} is not in recording '{}'",
            crate::frame::format_key(key),
            trace.name
        )
    })?;
    if g.len() < 10 {
        return Err("fewer than 10 frames of this ID in the recording".into());
    }
    let sampler = Sampler::for_trace(trace, opts.ref_window_s)?;
    let grid = analysis_grid(trace, &sampler);
    if grid.len() < 20 {
        return Err("the reference overlaps fewer than 1 s of the recording".into());
    }
    let idx = g.hold_indices(&grid);
    let reference: Vec<f64> = grid.iter().map(|q| sampler.at(*q, opts.lag_s)).collect();
    let changing = changing_bits(&g);
    let rates = flip_rates(&g);
    let nbits = g.width * 8;

    let mut specs = vec![];
    let (lo, hi) = (opts.min_len.max(1), opts.max_len.clamp(1, 32));
    for start in 0..nbits {
        if !changing[start] {
            continue;
        }
        for len in lo..=hi {
            let end = start + len as usize - 1;
            if end >= nbits || !changing[end] {
                continue;
            }
            specs.push(FieldSpec::little(start as u16, len, false));
            if len >= 2 {
                specs.push(FieldSpec::little(start as u16, len, true));
            }
        }
    }
    for b in 0..g.width {
        for w in 1..=4usize {
            if b + w > g.width || (w * 8) as u8 > hi || ((w * 8) as u8) < lo || w == 1 {
                continue;
            }
            let spec = FieldSpec::big((b * 8 + 7) as u16, (w * 8) as u8, false);
            let pos = significance_positions(&spec, g.width);
            let msb_byte_changes = (0..8).any(|i| changing[b * 8 + i]);
            let lsb_byte_changes = (0..8).any(|i| changing[(b + w - 1) * 8 + i]);
            if pos.is_empty() || !msb_byte_changes || !lsb_byte_changes {
                continue;
            }
            specs.push(spec);
            specs.push(FieldSpec::big(spec.start_bit, spec.length, true));
        }
    }

    // stage 1: R^2 at the given lag
    let mut scored: Vec<(FieldSpec, f64)> = specs
        .iter()
        .filter_map(|s| {
            let ex = s.extractor(g.width)?;
            let series = field_series(&g, &idx, &ex);
            let (_, _, r2) = linear_fit(&series, &reference);
            Some((*s, r2))
        })
        .collect();
    let tested = scored.len();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1));
    scored.truncate(60);

    // stage 2: lag refinement, plausibility, windowed Spearman
    let refine = lags(opts.lag_refine_s, 11);
    let mut cands: Vec<BitCandidate> = scored
        .into_iter()
        .filter(|(_, r2)| *r2 > 0.05)
        .filter_map(|(spec, _)| {
            let ex = spec.extractor(g.width)?;
            let series = field_series(&g, &idx, &ex);
            let mut best = (f64::NEG_INFINITY, 0.0, 0.0, opts.lag_s, vec![]);
            for d in &refine {
                let lag = opts.lag_s + d;
                let r: Vec<f64> = grid.iter().map(|q| sampler.at(*q, lag)).collect();
                let (s, o, r2) = linear_fit(&series, &r);
                if r2 > best.0 + 1e-9 {
                    best = (r2, s, o, lag, r);
                }
            }
            let per_frame: Vec<f64> = (0..g.len())
                .filter_map(|i| ex.raw(g.row(i)).map(|v| v as f64))
                .collect();
            let p = plausibility(&per_frame, spec.length);
            Some(BitCandidate {
                start_bit: spec.start_bit,
                length: spec.length,
                byte_order: spec.order_str(),
                is_signed: spec.is_signed,
                r2: round_to(best.0, 4),
                plausibility: p.score,
                wrap_rate: p.wrap_rate,
                windowed_spearman: round_to(windowed_spearman(&series, &best.4, N_WINDOWS), 4),
                scale: round_sig(best.1, 6),
                offset: round_sig(best.2, 6),
                lag_s: round_to(best.3, 3),
                byte_aligned: spec.is_byte_aligned(),
                spec,
            })
        })
        .collect();
    cands.sort_by(|a, b| {
        round_to(b.r2, 3)
            .total_cmp(&round_to(a.r2, 3))
            .then(round_to(b.plausibility, 2).total_cmp(&round_to(a.plausibility, 2)))
            .then(
                b.windowed_spearman
                    .abs()
                    .total_cmp(&a.windowed_spearman.abs()),
            )
            .then(b.byte_aligned.cmp(&a.byte_aligned))
            .then(a.length.cmp(&b.length))
    });

    // stage 3: overlap clustering with parsimony
    let mut kept: Vec<(BitCandidate, Vec<u16>)> = vec![];
    let mut why = None;
    for c in cands {
        let pos = significance_positions(&c.spec, g.width);
        let overlap = kept.iter().position(|(_, kp)| {
            let shared = pos.iter().filter(|b| kp.contains(b)).count();
            shared as f64 >= 0.8 * pos.len().min(kp.len()) as f64
        });
        match overlap {
            None => kept.push((c, pos)),
            Some(i) => {
                let (k, kp) = &kept[i];
                let same_fit = c.r2 >= k.r2 - 0.005 && c.plausibility >= k.plausibility - 0.05;
                if nested(&pos, kp) && same_fit && !extra_lsbs_continue(&pos, kp, &rates) {
                    // parsimony: the wider read only appended bits that add no fit
                    why = Some(format!(
                        "{} fits as well as the wider {} whose extra bits add no fit: kept the narrower field",
                        c.spec.describe(),
                        k.spec.describe()
                    ));
                    kept[i] = (c, pos);
                } else if nested(kp, &pos) && same_fit && extra_lsbs_continue(kp, &pos, &rates) {
                    // resolution refinement: the extra LSBs continue the flip-rate cascade of a real value
                    why = Some(format!(
                        "{} extends {} LSB-ward along the flip-rate cascade: kept the full-resolution field",
                        c.spec.describe(),
                        k.spec.describe()
                    ));
                    kept[i] = (c, pos);
                }
            }
        }
    }
    let mut top: Vec<BitCandidate> = kept.into_iter().map(|(c, _)| c).take(opts.top).collect();
    // stage 4: byte-boundary completion of the winner, the likely DBC geometry.
    // LSB side: changing bits below the LSB in its byte are taken when they improve the fit (more
    // resolution of the same value; a counter or flag nibble below adds noise and stays out).
    // MSB side: bits above the MSB that only ever repeat the sign bit (signed) or stay 0
    // (unsigned) decode to the same values (e.g. steering +/-45 deg in an int16 uses 10 bits).
    if let Some(w) = top.first_mut() {
        let fit_at = |spec: &FieldSpec| -> Option<(f64, f64, f64)> {
            let ex = spec.extractor(g.width)?;
            let series = field_series(&g, &idx, &ex);
            let r: Vec<f64> = grid.iter().map(|q| sampler.at(*q, w.lag_s)).collect();
            Some(linear_fit(&series, &r))
        };
        let mut notes = vec![];
        let from = w.spec;
        // up to three LSB steps (to a nibble, then on to the byte boundary)
        for _ in 0..3 {
            let Some((_, _, base)) = fit_at(&w.spec) else { break };
            let mut taken = None;
            // the strict test, to the byte boundary: the low bits improve the fit
            if let Some(lo) = widen_lsb(&w.spec, g.width, &changing) {
                if let Some((sc, off, r2)) = fit_at(&lo).filter(|f| f.2 > base + 1e-9) {
                    taken = Some((lo, sc, off, r2, "changing LSB(s) added"));
                }
            }
            // an approximate reference cannot show the resolution low bits add: judge them on the
            // bus, one nibble at a time (so a status nibble below the field is judged on its own)
            if taken.is_none() {
                let step = widen_nibble(&w.spec, g.width, &changing).or_else(|| widen_lsb(&w.spec, g.width, &changing));
                if let Some(lo) = step {
                    if let Some((sc, off, r2)) = fit_at(&lo).filter(|f| f.2 >= base - 0.02) {
                        let narrow = w.spec.extractor(g.width).map(|ex| field_series(&g, &idx, &ex));
                        let wide = lo.extractor(g.width).map(|ex| field_series(&g, &idx, &ex));
                        if let (Some(n), Some(wd)) = (narrow, wide) {
                            if lsb_behaves(&n, &wd, 20) {
                                taken = Some((lo, sc, off, r2, "low bits judged on the bus"));
                            }
                        }
                    }
                }
            }
            let Some((lo, sc, off, r2, how)) = taken else { break };
            notes.push(format!("{} {how}", lo.length - w.spec.length));
            w.spec = lo;
            w.scale = round_sig(sc, 6);
            w.offset = round_sig(off, 6);
            w.r2 = round_to(r2, 4);
        }
        if let Some(wide) = widen_msb(&g, &w.spec) {
            notes.push(format!(
                "MSB side {}",
                if w.is_signed { "only repeats the sign bit" } else { "always 0" }
            ));
            w.spec = wide;
        }
        if !notes.is_empty() {
            why = Some(format!(
                "{} completed to {} ({}; same fit)",
                from.describe(),
                w.spec.describe(),
                notes.join(", ")
            ));
            w.start_bit = w.spec.start_bit;
            w.length = w.spec.length;
            w.byte_aligned = w.spec.is_byte_aligned();
        }
    }
    let winner = top.first().cloned();
    let decision = match (&winner, top.get(1)) {
        (None, _) => "no candidate field tracks the reference".into(),
        (Some(w), runner) => {
            let mut d =
                format!(
                "Winner: {} | scale {} (sign from the fit{}) | R2 {} | plausibility {} | lag {} s",
                w.spec.describe(),
                w.scale,
                if w.scale < 0.0 { ": anti-correlated" } else { "" },
                w.r2,
                w.plausibility,
                w.lag_s
            );
            if let Some(r) = runner {
                d.push_str(&format!(
                    ". Runner-up {} (R2 {}, plausibility {})",
                    r.spec.describe(),
                    r.r2,
                    r.plausibility
                ));
            }
            if let Some(p) = &why {
                d.push_str(". ");
                d.push_str(p);
            }
            if w.r2 < 0.9 {
                d.push_str(". R2 < 0.9: treat as unconfirmed, capture another sweep or check the reference");
            }
            d
        }
    };
    let scale_check = winner.as_ref().map(|w| {
        let (nice, rel) = nearest_nice_scale(w.scale);
        if rel <= 0.03 {
            format!("scale {} is close to the round value {} (fit_signal will snap it if the bias stays small)", w.scale, nice)
        } else {
            format!("scale {} is not near a round OEM value (nearest {}): the geometry may be off (sub-slice or wrong byte order)", w.scale, nice)
        }
    });
    Ok(BitsearchReport {
        id: g.id(),
        frames: g.len(),
        changing_bits: super::survey::runs(&changing),
        candidates_tested: tested,
        winner,
        decision,
        top,
        scale_check,
    })
}

/// The field extended at its LSB end down to the byte boundary, if those bits all change.
fn widen_lsb(spec: &FieldSpec, width: usize, changing: &[bool]) -> Option<FieldSpec> {
    let pos = spec.positions(width)?; // LSB first
    let lsb = pos[0];
    let extra = lsb % 8;
    if extra == 0 || spec.length as u16 + extra > 64 {
        return None;
    }
    if !(lsb - extra..lsb).all(|p| changing.get(p as usize).copied().unwrap_or(false)) {
        return None;
    }
    Some(match spec.byte_order {
        crate::dbc::ByteOrder::LittleEndian => FieldSpec {
            start_bit: lsb - extra,
            length: spec.length + extra as u8,
            ..*spec
        },
        // Motorola: start_bit is the MSB, the field just grows towards bit 0 of the LSB's byte
        crate::dbc::ByteOrder::BigEndian => FieldSpec {
            length: spec.length + extra as u8,
            ..*spec
        },
    })
}

/// The field extended at its LSB end to the nibble boundary below (Intel order only): a status
/// nibble may sit under the field in the same byte.
fn widen_nibble(spec: &FieldSpec, width: usize, changing: &[bool]) -> Option<FieldSpec> {
    if spec.byte_order != crate::dbc::ByteOrder::LittleEndian {
        return None;
    }
    let lsb = spec.positions(width)?[0];
    let nib = if lsb % 4 != 0 { lsb - lsb % 4 } else { lsb.checked_sub(4)? };
    let extra = lsb - nib;
    if spec.length as u16 + extra > 64 || !(nib..lsb).all(|p| changing.get(p as usize).copied().unwrap_or(false)) {
        return None;
    }
    Some(FieldSpec { start_bit: nib, length: spec.length + extra as u8, ..*spec })
}

/// Whether the bits below a field behave like its least significant bits on the bus (the grid
/// series of the narrow and the widened field): while the coarse field holds still (>= `min_hold`
/// points, its first half being the end of the move) they change on <= 10% of the points, they
/// change with >= 70% of the coarse field's changes (not a flag on its own schedule), take >= 3
/// values, and during the moves the widened value goes smoothly (total variation <= 1.25 x the
/// net change in >= 80% of the moves). Same rule as web/live-rank-core.js `lsbBehaves`.
pub fn lsb_behaves(narrow: &[f64], wide: &[f64], min_hold: usize) -> bool {
    let n = narrow.len().min(wide.len());
    if n < 2 * min_hold {
        return false;
    }
    let mut hold = vec![0u8; n];
    let mut i = 0;
    while i < n {
        let mut j = i;
        while j + 1 < n && narrow[j + 1] == narrow[i] {
            j += 1;
        }
        if j - i + 1 >= min_hold {
            hold[i..=j].fill(1);
            hold[i + min_hold / 2..=j].fill(2);
        }
        i = j + 1;
    }
    let (mut pts, mut changes) = (0usize, 0usize);
    for i in 1..n {
        if hold[i] == 2 && hold[i - 1] == 2 && narrow[i] == narrow[i - 1] {
            pts += 1;
            if wide[i] != wide[i - 1] {
                changes += 1;
            }
        }
    }
    if pts < min_hold || changes as f64 > 0.1 * pts as f64 {
        return false;
    }
    let Some(ratio) = (0..n).find(|&i| narrow[i] != 0.0).map(|i| (wide[i] / narrow[i]).abs().round()) else { return false };
    if ratio < 2.0 {
        return false;
    }
    let s2 = 2f64.powi(ratio.log2().round() as i32);
    let low = |i: usize| wide[i].rem_euclid(s2);
    let distinct: BTreeSet<i64> = (0..n).map(|i| low(i) as i64).collect();
    if distinct.len() < 3 {
        return false;
    }
    let (mut coarse, mut both) = (0usize, 0usize);
    for i in 1..n {
        if narrow[i] != narrow[i - 1] {
            coarse += 1;
            if low(i) != low(i - 1) {
                both += 1;
            }
        }
    }
    if coarse < 5 || (both as f64) < 0.7 * coarse as f64 {
        return false;
    }
    let (mut moves, mut smooth) = (0usize, 0usize);
    let mut i = 0;
    while i < n {
        if hold[i] != 0 {
            i += 1;
            continue;
        }
        let mut j = i;
        while j + 1 < n && hold[j + 1] == 0 {
            j += 1;
        }
        let (a, b) = (i.saturating_sub(1), (j + 1).min(n - 1));
        let tv: f64 = (a + 1..=b).map(|k| (wide[k] - wide[k - 1]).abs()).sum();
        let net = (wide[b] - wide[a]).abs();
        if net >= 4.0 * s2 {
            moves += 1;
            if tv <= 1.25 * net {
                smooth += 1;
            }
        }
        i = j + 1;
    }
    moves >= 2 && smooth as f64 >= 0.8 * moves as f64
}

/// The field extended at its MSB end to the byte boundary, if every frame's added bits equal the
/// sign bit (signed) or 0 (unsigned), i.e. the wider field decodes to the same values.
fn widen_msb(g: &Group, spec: &FieldSpec) -> Option<FieldSpec> {
    let pos = spec.positions(g.width)?; // LSB first
    let msb = *pos.last()?;
    let extra = 7 - (msb % 8);
    if extra == 0 || spec.length as u16 + extra > 64 {
        return None;
    }
    let wide = match spec.byte_order {
        crate::dbc::ByteOrder::LittleEndian => FieldSpec {
            length: spec.length + extra as u8,
            ..*spec
        },
        crate::dbc::ByteOrder::BigEndian => FieldSpec {
            start_bit: msb | 7,
            length: spec.length + extra as u8,
            ..*spec
        },
    };
    let wpos = wide.positions(g.width)?;
    let added = &wpos[pos.len()..];
    let bit = |row: &[u8], p: u16| (row[p as usize / 8] >> (p % 8)) & 1;
    let ok = (0..g.len()).all(|i| {
        let row = g.row(i);
        let want = if spec.is_signed { bit(row, msb) } else { 0 };
        added.iter().all(|p| bit(row, *p) == want)
    });
    ok.then_some(wide)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::key_of;
    use crate::re::correlate::tests::synthetic;

    #[test]
    fn finds_exact_speed_field() {
        let t = synthetic(0.4);
        let opts = BitsearchOptions {
            lag_s: 0.4,
            ..Default::default()
        };
        let r = bitsearch(&t, key_of(0x1F5, false, 0), &opts).unwrap();
        let w = r.winner.clone().unwrap();
        // speed: u16 LE at bit 16 whose two top bits never change in this data: found as 16|14,
        // then widened to the byte boundary because the added bits are always 0
        assert_eq!(
            (w.start_bit, w.length, w.byte_order),
            (16, 16, "little_endian"),
            "{r:#?}"
        );
        assert!(r.decision.contains("completed"), "{}", r.decision);
        assert!((w.scale - 0.01).abs() < 0.0005, "{r:#?}");
        assert!(w.r2 > 0.99);
        assert_eq!(nearest_nice_scale(0.0099).0, 0.01);
    }

    #[test]
    fn widens_sign_extended_steering_to_int16() {
        use crate::re::trace::{RefKind, RefSample};
        // steering +/-45 deg, int16 LE 0.1 deg/bit in bytes 0..1: only 10 bits ever differ from the sign
        let mut t = Trace::new("steer");
        for i in 0..3000u64 {
            let ts = i as f64 * 0.01;
            let deg = 45.0 * (ts * 0.5).sin();
            let raw = ((deg * 10.0).round() as i16).to_le_bytes();
            t.push(i * 10_000, key_of(0x2E4, false, 0), &[raw[0], raw[1], 0, 0, 0, 0, 0, 0x5A]);
            if i % 5 == 0 {
                t.add_reference(RefSample { t_us: i * 10_000, kind: RefKind::Value, value: deg.round(), label: None });
            }
        }
        let r = bitsearch(&t, key_of(0x2E4, false, 0), &BitsearchOptions::default()).unwrap();
        let w = r.winner.unwrap();
        assert_eq!((w.start_bit, w.length, w.is_signed), (0, 16, true), "{}", r.decision);
        assert!((w.scale - 0.1).abs() < 0.002, "{}", r.decision);
    }

    /// A follow run: holds only (the moves are gaps), the plan's values approximate.
    fn follow_trace(flag_nibble: bool) -> Trace {
        use crate::re::trace::{RefKind, RefSample};
        let truth = [0.0, 45.0, 0.0, -24.0, 45.0, -45.0, 9.0, 0.0, 30.0, -10.0];
        let plan = [0.0, 45.0, 0.0, -12.0, 45.0, -45.0, 15.0, 0.0, 20.0, -12.0];
        let mut t = Trace::new("follow");
        let seg = 3.5;
        for i in 0..3500u64 {
            let ts = i as f64 * 0.01;
            let k = ((ts / seg) as usize).min(truth.len() - 1);
            let into = ts - k as f64 * seg;
            let prev = truth[k.saturating_sub(1)];
            let deg = if into < 1.2 { prev + (truth[k] - prev) * (0.5 - 0.5 * (std::f64::consts::PI * into / 1.2).cos()) } else { truth[k] };
            let raw: u16 = if flag_nibble {
                let flags = [3u16, 9, 5, 12, 6][((ts / 2.3) as usize) % 5];
                ((((deg * 2.0).round() as i16) << 4) as u16) | flags
            } else {
                (deg * 10.0).round() as i16 as u16
            };
            t.push(i * 10_000, key_of(0x2E4, false, 0), &[raw as u8, (raw >> 8) as u8, 0, 0, 0, 0, 0, 0]);
            if i % 5 == 0 {
                let v = if into >= 1.8 { plan[k] } else { f64::NAN };
                t.add_reference(RefSample { t_us: i * 10_000, kind: RefKind::Value, value: v, label: None });
            }
        }
        t
    }

    #[test]
    fn widens_low_bits_by_their_behaviour_with_an_approximate_reference() {
        let r = bitsearch(&follow_trace(false), key_of(0x2E4, false, 0), &BitsearchOptions::default()).unwrap();
        let w = r.winner.unwrap();
        assert_eq!((w.start_bit, w.length, w.is_signed), (0, 16, true), "{}", r.decision);
        // a status nibble below the field stays out
        let r = bitsearch(&follow_trace(true), key_of(0x2E4, false, 0), &BitsearchOptions::default()).unwrap();
        let w = r.winner.unwrap();
        assert_eq!((w.start_bit, w.length, w.is_signed), (4, 12, true), "{}", r.decision);
    }

    #[test]
    fn plausibility_flags_wraps() {
        let smooth: Vec<f64> = (0..100).map(|i| i as f64).collect();
        let wrapped: Vec<f64> = (0..100).map(|i| ((i * 20) % 256) as f64).collect();
        assert!(plausibility(&smooth, 8).score > 0.9);
        assert!(plausibility(&wrapped, 8).wrap_rate > 0.05);
    }
}
