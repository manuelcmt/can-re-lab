//! Scale interpretations for a located field. In a real vehicle the only exactly known positions
//! are the rest states (wheel centred, pedal released); limits ("lock", "floored") and visual
//! landmarks ("quarter turn") are approximate, so a fitted factor lands on odd values (0.0833,
//! offset -0.33). Instead of one number, this proposes the typical OEM factors, each with the
//! offset that puts the rest state at its value and what every landmark would then read, ranked by
//! how plausible those readings are for the quantity and how close the factor is to the data fit.

use serde::Serialize;

use super::field::FieldSpec;
use super::stats::{median, round_sig, round_to};
use super::trace::{RefKind, Trace};

/// Factors OEM DBCs use (powers of two and decimal steps).
const FACTORS: &[f64] = &[
    10.0, 5.0, 4.0, 2.0, 1.0, 0.5, 0.25, 0.2, 0.125, 0.1, 0.0625, 0.05, 0.04, 0.03125, 0.025, 0.02,
    0.015625, 0.01, 0.005, 0.0025, 0.002, 0.001,
];

type Prior = (&'static str, f64, [f64; 2], [f64; 2]);

/// The priors a quantity name stands for: "steering_angle" is either a steering-wheel or a
/// road-wheel angle (both are reported by cars), so both readings compete.
fn priors(quantity: &str) -> Vec<(&'static str, Prior)> {
    match quantity {
        "steering_angle" => ["steering_wheel_angle", "road_wheel_angle"].iter().filter_map(|q| prior(q).map(|p| (*q, p))).collect(),
        q => prior(q).map(|p| vec![(q_static(q), p)]).unwrap_or_default(),
    }
}

fn q_static(q: &str) -> &'static str {
    ["steering_wheel_angle", "road_wheel_angle", "pedal_percent", "vehicle_speed", "engine_rpm", "brake_pressure"]
        .into_iter()
        .find(|x| *x == q)
        .unwrap_or("other")
}

/// What a quantity's landmarks plausibly read: (unit, rest value, typical |extreme| range, plausible |extreme| range).
fn prior(quantity: &str) -> Option<Prior> {
    Some(match quantity {
        "steering_wheel_angle" => ("deg", 0.0, [420.0, 650.0], [300.0, 900.0]),
        "road_wheel_angle" => ("deg", 0.0, [30.0, 45.0], [20.0, 60.0]),
        "pedal_percent" => ("%", 0.0, [95.0, 101.0], [80.0, 110.0]),
        "vehicle_speed" => ("km/h", 0.0, [20.0, 250.0], [1.0, 320.0]),
        "engine_rpm" => ("rpm", 0.0, [1500.0, 7000.0], [500.0, 9500.0]),
        "brake_pressure" => ("bar", 0.0, [10.0, 150.0], [2.0, 250.0]),
        _ => return None,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct Landmark {
    pub label: String,
    /// Median raw value of the field while the landmark was held.
    pub raw: f64,
    /// The value the step script gave (exact only when `known`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stated: Option<f64>,
    pub known: bool,
    /// Rough value the script expected ("~ 15" in the step label), for the order check.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<f64>,
    /// The field settled for at least 0.5 s during the hold; false: still moving (read at the end).
    pub settled: bool,
    /// How long the field stayed within 1% of range of the reading at the end of the hold.
    pub settled_s: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScaleOption {
    pub factor: f64,
    pub offset: f64,
    pub unit: String,
    /// What each landmark reads with this factor/offset.
    pub readings: Vec<(String, f64)>,
    /// Physical range of the values seen in the recording.
    pub seen: [f64; 2],
    /// Physical range the field can encode.
    pub field_range: [f64; 2],
    pub score: f64,
    /// Which quantity reading this option stands for (with quantity "steering_angle": steering wheel or road wheel).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub as_quantity: Option<String>,
    pub why: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScalesReport {
    pub recording: String,
    pub id: String,
    pub field: String,
    pub quantity: Option<String>,
    pub landmarks: Vec<Landmark>,
    /// Least-squares factor against the reference, for comparison (None without a usable reference).
    pub fitted_factor: Option<f64>,
    pub options: Vec<ScaleOption>,
    /// Landmarks on the wrong side of the rest state for the leading option (a misunderstood step?).
    pub warnings: Vec<String>,
    pub hint: String,
}

/// Raw values of the field per frame (signed per the spec) with frame times in seconds.
fn raw_series(trace: &Trace, key: u32, spec: &FieldSpec) -> Result<(Vec<f64>, Vec<f64>), String> {
    let g = trace.group(key).ok_or("the ID is not in this recording")?;
    let ex = spec.extractor(g.width).ok_or("the field does not fit the payload")?;
    let mut t = vec![];
    let mut v = vec![];
    for i in 0..g.len() {
        if let Some(x) = ex.value(g.row(i)) {
            t.push(g.t[i]);
            v.push(x);
        }
    }
    if v.len() < 5 {
        return Err("too few frames".into());
    }
    Ok((t, v))
}

/// The value a hold settled at: the window runs from the step mark to the end of the hold (the
/// next gap in the continuous reference, else `hold_s`); the settled part is the longest tail of
/// the window that stays within `tol` of its final value. A person still moving when the
/// measured part began (late after a long move) only shortens that tail.
/// Returns (raw, settled seconds, settled at least 0.5 s).
fn settled_raw(t: &[f64], v: &[f64], from: f64, to: f64, tol: f64) -> Option<(f64, f64, bool)> {
    let idx: Vec<usize> = (0..t.len()).filter(|&i| t[i] >= from && t[i] <= to).collect();
    if idx.len() < 2 {
        return None;
    }
    let tail: Vec<f64> = idx[idx.len() - (idx.len() / 4).max(1)..].iter().map(|&i| v[i]).collect();
    let fin = median(&tail);
    let mut k = idx.len() - 1;
    while k > 0 && (v[idx[k - 1]] - fin).abs() <= tol {
        k -= 1;
    }
    let dur = t[idx[idx.len() - 1]] - t[idx[k]];
    let part: Vec<f64> = idx[k..].iter().map(|&i| v[i]).collect();
    Some((median(&part), dur, dur >= 0.5))
}

/// End of the hold that starts at `te`: the next gap (NaN value) in the continuous reference.
fn hold_end(trace: &Trace, te: f64, hold_s: f64) -> f64 {
    trace
        .reference
        .iter()
        .filter(|r| r.kind == RefKind::Value && !r.value.is_finite())
        .map(|r| r.t_us as f64 / 1e6)
        .find(|tg| *tg > te + 0.2 && *tg < te + 10.0)
        .unwrap_or(te + hold_s)
}

/// Landmarks of a steps / follow recording for a field (see `landmarks`).
pub fn field_landmarks(trace: &Trace, key: u32, spec: &FieldSpec) -> Result<Vec<Landmark>, String> {
    let (t, v) = raw_series(trace, key, spec)?;
    Ok(landmarks(trace, &t, &v, 2.0))
}

/// Landmarks from a steps recording: every step event ("step N: ...") with the anchor at the same
/// time, if any (a known value), read where the field settled during the hold. Without step
/// events: the low end, the high end and the most common raw value (a rest state) of the recording.
fn landmarks(trace: &Trace, t: &[f64], v: &[f64], hold_s: f64) -> Vec<Landmark> {
    let (lo, hi) = v.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), x| (a.min(*x), b.max(*x)));
    let tol = (0.01 * (hi - lo)).max(1.0);
    let anchors: Vec<(f64, f64)> = trace
        .reference
        .iter()
        .filter(|r| r.kind == RefKind::Anchor && r.value.is_finite())
        .map(|r| (r.t_us as f64 / 1e6, r.value))
        .collect();
    let mut out = vec![];
    for r in trace.reference.iter().filter(|r| r.kind == RefKind::Event) {
        let Some(label) = r.label.as_deref().filter(|l| l.starts_with("step ")) else { continue };
        let te = r.t_us as f64 / 1e6;
        let Some((raw, settled_s, settled)) = settled_raw(t, v, te, hold_end(trace, te, hold_s), tol) else { continue };
        let stated = label
            .rsplit_once(" = ")
            .and_then(|(_, x)| x.trim().parse::<f64>().ok());
        let expected = label
            .rsplit_once(" ~ ")
            .and_then(|(_, x)| x.trim().parse::<f64>().ok())
            .or(stated);
        let known = anchors.iter().any(|(ta, _)| (ta - te).abs() < 1.0);
        let name = label.split(" = ").next().unwrap_or(label).split(" ~ ").next().unwrap_or(label).trim().to_string();
        out.push(Landmark { label: name, raw, stated, known, expected, settled, settled_s: round_to(settled_s, 2) });
    }
    if out.is_empty() {
        let mut s = v.to_vec();
        s.sort_by(|a, b| a.total_cmp(b));
        let q = |p: f64| s[((s.len() - 1) as f64 * p).round() as usize];
        let mut counts = std::collections::BTreeMap::<i64, usize>::new();
        for x in v {
            *counts.entry(x.round() as i64).or_default() += 1;
        }
        let mode = counts.iter().max_by_key(|(_, c)| **c).map(|(k, _)| *k as f64).unwrap_or(0.0);
        out.push(Landmark { label: "low end (1%)".into(), raw: q(0.01), stated: None, known: false, expected: None, settled: true, settled_s: 0.0 });
        out.push(Landmark { label: "high end (99%)".into(), raw: q(0.99), stated: None, known: false, expected: None, settled: true, settled_s: 0.0 });
        out.push(Landmark { label: "most common value".into(), raw: mode, stated: None, known: false, expected: None, settled: true, settled_s: 0.0 });
    }
    out
}

fn nice_offset(o: f64, factor: f64) -> f64 {
    // offsets are multiples of the factor in practice, and usually round
    if o.abs() < factor * 0.5 {
        return 0.0;
    }
    let r = round_sig(o, 3);
    if ((r / factor).round() * factor - r).abs() < 1e-9 { r } else { (o / factor).round() * factor }
}

/// Proposes interpretations of a field. `rest` is the physical value of the rest landmark
/// (default: the prior's, else 0); landmarks whose stated value is known pin the offset.
pub fn propose(
    trace: &Trace,
    key: u32,
    spec: &FieldSpec,
    quantity: Option<&str>,
    unit: Option<&str>,
    fitted_factor: Option<f64>,
) -> Result<ScalesReport, String> {
    let (t, v) = raw_series(trace, key, spec)?;
    let lms = landmarks(trace, &t, &v, 2.0);
    let prs = quantity.map(priors).unwrap_or_default();
    let unit = unit.map(str::to_string).or_else(|| prs.first().map(|p| p.1 .0.to_string())).unwrap_or_default();
    // the rest landmark: a known step stated at the rest value (centre 0, released 0), else the most common raw
    let rest_value = prs.first().map_or(0.0, |p| p.1 .1);
    let rest_raw = {
        let r: Vec<f64> = lms.iter().filter(|l| l.known && l.stated == Some(rest_value)).map(|l| l.raw).collect();
        if r.is_empty() {
            lms.iter().find(|l| l.label == "most common value").map(|l| l.raw)
                .unwrap_or_else(|| median(&v))
        } else {
            median(&r)
        }
    };
    let (lo, hi) = v.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), x| (a.min(*x), b.max(*x)));
    let n = spec.length as i32;
    let (fmin, fmax) = if spec.is_signed { (-(2f64.powi(n - 1)), 2f64.powi(n - 1) - 1.0) } else { (0.0, 2f64.powi(n) - 1.0) };

    let mut options = vec![];
    for &f in FACTORS {
        for sign in [1.0, -1.0] {
            let factor = f * sign;
            let span = (factor * (hi - lo)).abs();
            // nobody centres a wheel (or releases a pedal) better than ~1% of its range: a rest
            // that close to the raw zero means offset 0, not the centring error
            let raw_off = rest_value - factor * rest_raw;
            let offset = if (raw_off - rest_value).abs() <= 0.01 * span { rest_value } else { nice_offset(raw_off, f) };
            let read = |raw: f64| factor * raw + offset;
            let readings: Vec<(String, f64)> = lms.iter().map(|l| (l.label.clone(), round_sig(read(l.raw), 4))).collect();
            let seen = [round_sig(read(lo).min(read(hi)), 4), round_sig(read(lo).max(read(hi)), 4)];
            let mut why = vec![];
            // 1. plausibility of the extremes for the quantity
            let extreme = seen[0].abs().max(seen[1].abs());
            let mut as_quantity = None;
            let mut score = if prs.is_empty() {
                0.5
            } else {
                let mut best = (0.05, None, None);
                for (q, (_, _, typical, plausible)) in &prs {
                    let (sc, w) = if extreme >= typical[0] && extreme <= typical[1] {
                        (1.0, "typical")
                    } else if extreme >= plausible[0] && extreme <= plausible[1] {
                        (0.55, "possible")
                    } else {
                        continue;
                    };
                    if sc > best.0 {
                        best = (sc, Some(*q), Some(w));
                    }
                }
                if let (Some(q), Some(w)) = (best.1, best.2) {
                    as_quantity = Some(q.to_string());
                    why.push(format!("extremes ±{} {unit} are {w} for a {}", round_sig(extreme, 3), q.replace('_', " ")));
                }
                best.0
            };
            // 2. the reference's own scale (a person's estimate or a readout), if any
            if let Some(ff) = fitted_factor.filter(|x| x.is_finite() && *x != 0.0) {
                if ff.signum() != factor.signum() {
                    score *= 0.02;
                } else {
                    let d = (ff.abs().ln() - f.ln()).abs();
                    let c = (-d / 0.25).exp();
                    if d < 0.12 {
                        why.push(format!("within {:.0}% of the fitted factor {}", d * 100.0, round_sig(ff, 3)));
                    }
                    score *= 0.35 + 0.65 * c;
                }
            } else if sign < 0.0 {
                score *= 0.3; // without a reference, positive factors first
            }
            // 3. known landmarks must read their stated value
            for l in lms.iter().filter(|l| l.known) {
                if let Some(s) = l.stated {
                    let err = (read(l.raw) - s).abs();
                    let span = (seen[1] - seen[0]).abs().max(1e-9);
                    if err / span > 0.08 {
                        score *= 0.5;
                    } else if err / span < 0.02 {
                        why.push(format!("'{}' reads {}", l.label, round_sig(read(l.raw), 3)));
                    }
                }
            }
            if score < 0.01 {
                continue;
            }
            options.push(ScaleOption {
                factor,
                offset,
                unit: unit.clone(),
                readings,
                seen,
                field_range: [round_sig(read(fmin).min(read(fmax)), 6), round_sig(read(fmin).max(read(fmax)), 6)],
                score: round_to(score, 3),
                as_quantity,
                why,
            });
        }
    }
    options.sort_by(|a, b| b.score.total_cmp(&a.score));
    // keep the best option of each quantity reading among the shown ones
    let mut shown: Vec<ScaleOption> = vec![];
    for q in prs.iter().map(|p| Some(p.0.to_string())) {
        if let Some(o) = options.iter().find(|o| o.as_quantity == q) {
            shown.push(o.clone());
        }
    }
    for o in &options {
        if shown.len() >= 5 {
            break;
        }
        if !shown.iter().any(|x| x.factor == o.factor && x.offset == o.offset) {
            shown.push(o.clone());
        }
    }
    shown.sort_by(|a, b| b.score.total_cmp(&a.score));
    let options = shown;
    // landmarks on the wrong side of the rest state for the leading option
    let mut warnings = vec![];
    if let Some(o) = options.first() {
        for (l, (_, reading)) in lms.iter().zip(&o.readings) {
            if let Some(e) = l.expected {
                let (de, dr) = (e - rest_value, reading - rest_value);
                let tol = 0.03 * (o.seen[1] - o.seen[0]).abs();
                if de.abs() > tol && dr.abs() > tol && de.signum() != dr.signum() {
                    warnings.push(format!("'{}' reads {} {}, on the other side of the rest state than the script expected (~{}): a misunderstood step (e.g. 'a little right' done from the left lock)? Readings are unaffected, but check it.", l.label, round_sig(*reading, 3), o.unit, e));
                }
            }
        }
    }
    for l in lms.iter().filter(|l| !l.settled) {
        warnings.push(format!("'{}' never settled during its hold (still moving for all but {} s): its reading is where the control was at the end; hold longer or redo it.", l.label, l.settled_s));
    }
    let hint = if prs.is_empty() {
        "No quantity given: the options are ranked by the fitted factor only. Pass quantity (steering_angle = either wheel, steering_wheel_angle, road_wheel_angle, pedal_percent, vehicle_speed, engine_rpm, brake_pressure) for plausibility, and let the user pick the option whose readings make sense.".into()
    } else {
        "Show the options to the user (show=true puts them in the lab page) and register the one they pick with register_dbc_signal (factor, offset, unit). A steering angle can be the steering-wheel angle (locks ~±450-600 deg) or a road-wheel angle (~±35 deg): ask which one the car reports if both rank high.".into()
    };
    Ok(ScalesReport {
        recording: trace.name.clone(),
        id: String::new(),
        field: spec.describe(),
        quantity: quantity.map(str::to_string),
        landmarks: lms,
        fitted_factor: fitted_factor.map(|x| round_sig(x, 4)),
        options,
        warnings,
        hint,
    })
}

/// One check of `verify_landmarks`.
#[derive(Debug, Clone, Serialize)]
pub struct LandmarkCheck {
    pub check: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LandmarkVerify {
    pub verdict: &'static str,
    pub mode: &'static str,
    /// label, decoded physical value, settled
    pub decoded: Vec<(String, f64, bool)>,
    pub checks: Vec<LandmarkCheck>,
    pub reasons: Vec<String>,
}

/// Verifies a scaled field against a follow / steps recording whose positions are approximate
/// (a real car: no readout). It does not compare values with the script's numbers; it checks what
/// a correct decoding must show anyway:
/// - repeatability: the same mechanical limit (a lock, the floor) decodes the same every time
///   (within 2% of the decoded span), the same rest position within 20% (each ±10%: centring by eye);
/// - order: the decoded landmarks are in the script's order (Spearman >= 0.9) and on the script's
///   side of the rest state (at most one exception: a misread step);
/// - known: the known landmarks (rest states) decode within 10% of span of their stated value.
/// Landmarks that never settled are left out. PASS needs 4 settled landmarks and every check.
pub fn verify_landmarks(trace: &Trace, key: u32, spec: &FieldSpec, factor: f64, offset: f64) -> Result<LandmarkVerify, String> {
    let lms = field_landmarks(trace, key, spec)?;
    if !lms.iter().any(|l| l.expected.is_some()) {
        return Err("no landmark steps in this recording (record with reference=follow or steps)".into());
    }
    let dec = |l: &Landmark| factor * l.raw + offset;
    let decoded: Vec<(String, f64, bool)> = lms.iter().map(|l| (l.label.clone(), round_sig(dec(l), 5), l.settled)).collect();
    let use_: Vec<&Landmark> = lms.iter().filter(|l| l.settled && l.expected.is_some()).collect();
    let mut checks = vec![];
    let mut reasons = vec![];
    let unsettled: Vec<&str> = lms.iter().filter(|l| !l.settled).map(|l| l.label.as_str()).collect();
    if !unsettled.is_empty() {
        reasons.push(format!("left out, never settled: {}", unsettled.join(", ")));
    }
    if use_.len() < 4 {
        reasons.push(format!("only {} settled landmarks (need 4)", use_.len()));
        return Ok(LandmarkVerify { verdict: "UNCONFIRMED", mode: "landmarks", decoded, checks, reasons });
    }
    let vals: Vec<f64> = use_.iter().map(|l| dec(l)).collect();
    let span = vals.iter().cloned().fold(f64::NEG_INFINITY, f64::max) - vals.iter().cloned().fold(f64::INFINITY, f64::min);
    let span = span.max(1e-9);
    let exps: Vec<f64> = use_.iter().map(|l| l.expected.unwrap()).collect();
    let (emin, emax) = exps.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), x| (a.min(*x), b.max(*x)));
    let rest = use_.iter().find(|l| l.known).and_then(|l| l.stated).unwrap_or(0.0);
    // repeatability per script position
    let mut groups: std::collections::BTreeMap<i64, Vec<(f64, &Landmark)>> = Default::default();
    for (l, v) in use_.iter().zip(&vals) {
        groups.entry((l.expected.unwrap() * 1000.0).round() as i64).or_default().push((*v, l));
    }
    for (e, g) in &groups {
        if g.len() < 2 {
            continue;
        }
        let e = *e as f64 / 1000.0;
        let (kind, frac) = if e == emin || e == emax {
            ("limit", 0.02)
        } else if g.iter().all(|(_, l)| l.known) {
            ("rest", 0.20) // each within ±10% (the rest check), so two may differ by 20%
        } else {
            continue; // "a little left" is not meant to repeat exactly
        };
        let lo = g.iter().map(|x| x.0).fold(f64::INFINITY, f64::min);
        let hi = g.iter().map(|x| x.0).fold(f64::NEG_INFINITY, f64::max);
        let ok = hi - lo <= frac * span;
        checks.push(LandmarkCheck {
            check: format!("repeat {kind} '{}'", g[0].1.label.trim_start_matches(|c: char| c != ':').trim_start_matches(':').trim()),
            ok,
            detail: format!("{} times, spread {} (allowed {:.0}% of span = {})", g.len(), round_sig(hi - lo, 3), frac * 100.0, round_sig(frac * span, 3)),
        });
    }
    // order and sides
    let rho = super::stats::spearman(&exps, &vals);
    let rho = if factor < 0.0 { -rho } else { rho };
    checks.push(LandmarkCheck { check: "order".into(), ok: rho >= 0.9, detail: format!("Spearman script vs decoded {:.3} (need 0.9)", rho) });
    let wrong: Vec<String> = use_
        .iter()
        .zip(&vals)
        .filter(|(l, v)| {
            let (de, dv) = (l.expected.unwrap() - rest, **v - rest);
            de.abs() > 0.03 * (emax - emin) && dv.abs() > 0.03 * span && de.signum() != dv.signum()
        })
        .map(|(l, v)| format!("{} reads {}", l.label, round_sig(*v, 3)))
        .collect();
    checks.push(LandmarkCheck {
        check: "sides".into(),
        ok: wrong.len() <= 1,
        detail: if wrong.is_empty() { "every landmark on the script's side of the rest state".into() } else { format!("on the other side: {}", wrong.join("; ")) },
    });
    // rest
    for (l, v) in use_.iter().zip(&vals).filter(|(l, _)| l.known) {
        let s = l.stated.unwrap_or(rest);
        checks.push(LandmarkCheck {
            check: format!("known '{}'", l.label),
            ok: (v - s).abs() <= 0.10 * span,
            detail: format!("decodes {} for {} (allowed ±{})", round_sig(*v, 3), s, round_sig(0.10 * span, 3)),
        });
    }
    for c in checks.iter().filter(|c| !c.ok) {
        reasons.push(format!("{}: {}", c.check, c.detail));
    }
    let pass = checks.iter().all(|c| c.ok);
    Ok(LandmarkVerify { verdict: if pass { "PASS" } else { "UNCONFIRMED" }, mode: "landmarks", decoded, checks, reasons })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::key_of;
    use crate::re::trace::RefSample;

    /// Steering int16 0.1 deg/bit, locks at +/-45 deg on the bench (raw +/-450), with step events.
    fn steps_trace() -> Trace {
        let mut t = Trace::new("steps");
        let plan = [(0.0, "step 1: Centre", Some(0.0)), (45.0, "step 2: Right lock", None), (0.0, "step 3: Centre", Some(0.0)),
            (-45.0, "step 4: Left lock", None), (-23.6, "step 5: Left to -20", Some(-20.0))];
        let mut ts = 0.0;
        for (deg, label, known) in plan {
            let raw = ((deg * 10.0) as i16).to_le_bytes();
            for k in 0..150u64 {
                t.push(((ts + k as f64 * 0.02) * 1e6) as u64, key_of(0x2E4, false, 0), &[raw[0], raw[1], 0, 0, 0, 0, 0, 0]);
            }
            let te = ((ts + 0.5) * 1e6) as u64;
            let lab = match known { Some(v) => format!("{label} = {v}"), None => label.to_string() };
            t.add_reference(RefSample { t_us: te, kind: RefKind::Event, value: f64::NAN, label: Some(lab) });
            if let Some(v) = known {
                t.add_reference(RefSample { t_us: te + 300_000, kind: RefKind::Anchor, value: v, label: None });
            }
            ts += 3.0;
        }
        t
    }

    #[test]
    fn steering_options_offer_both_readings() {
        let t = steps_trace();
        let spec = FieldSpec::little(0, 16, true);
        // as a steering-wheel angle, 1 deg/bit (+/-450) is the plausible reading
        let r = propose(&t, key_of(0x2E4, false, 0), &spec, Some("steering_wheel_angle"), None, None).unwrap();
        assert_eq!(r.options[0].factor, 1.0, "{r:#?}");
        assert_eq!(r.options[0].offset, 0.0);
        // as a road-wheel angle, 0.1 deg/bit (+/-45)
        let r = propose(&t, key_of(0x2E4, false, 0), &spec, Some("road_wheel_angle"), None, None).unwrap();
        assert_eq!(r.options[0].factor, 0.1, "{r:#?}");
        let lock = r.options[0].readings.iter().find(|(l, _)| l.contains("Right lock")).unwrap().1;
        assert!((lock - 45.0).abs() < 1e-9);
        // with a reference fit near 0.0833 (a person's -20 that was really -23.6) and no quantity: 0.1 still leads
        let r = propose(&t, key_of(0x2E4, false, 0), &spec, None, Some("deg"), Some(0.0833)).unwrap();
        assert!([0.1, 0.0625].contains(&r.options[0].factor), "{r:#?}");
        assert!(r.options.iter().any(|o| o.factor == 0.1));
        // "steering_angle": both readings are offered, each labelled
        let r = propose(&t, key_of(0x2E4, false, 0), &spec, Some("steering_angle"), None, None).unwrap();
        let q: Vec<_> = r.options.iter().filter_map(|o| o.as_quantity.as_deref()).collect();
        assert!(q.contains(&"steering_wheel_angle") && q.contains(&"road_wheel_angle"), "{r:#?}");
        // a centre held 1 raw off zero still gives offset 0 (see also the settling test)
        assert!(r.options.iter().all(|o| o.offset == 0.0), "{r:#?}");
    }

    /// A follow run: marks at the start of each measured part, gaps at its end; the person is late
    /// on one step (still moving for the first second) and centres by eye (+/-5 deg).
    fn follow_trace(late_on: usize) -> Trace {
        let mut t = Trace::new("follow");
        let key = key_of(0x2E4, false, 0);
        let plan: [(&str, f64, bool, f64); 8] = [("Centre", 0.0, true, 0.0), ("RIGHT to the lock", 45.0, false, 45.0), ("Back to the centre", 0.0, true, -4.6),
            ("A little LEFT of centre", -12.0, false, -24.0), ("RIGHT to the lock", 45.0, false, 45.0), ("LEFT to the lock", -45.0, false, -45.0),
            ("A little RIGHT of centre", 15.0, false, 9.0), ("Back to the centre", 0.0, true, 6.8)];
        let mut ts = 0.0;
        let mut prev = 0.0;
        for (n, (say, exp, known, actual)) in plan.iter().enumerate() {
            // 2.5 s of move/settle before the mark, then the 2.5 s measured part
            for k in 0..250 {
                let tt = ts + k as f64 * 0.02;
                let mut deg = if tt - ts < 1.0 { prev + (actual - prev) * (tt - ts) } else { *actual };
                if n == late_on && tt - ts < 3.5 {
                    deg = prev + (actual - prev) * ((tt - ts) / 3.5);
                }
                let raw = ((deg * 10.0).round() as i16).to_le_bytes();
                t.push((tt * 1e6) as u64, key, &[raw[0], raw[1], 0, 0, 0, 0, 0, 0]);
            }
            let te = ((ts + 2.5) * 1e6) as u64;
            let lab = if *known { format!("step {}: {say} = {exp}", n + 1) } else { format!("step {}: {say} ~ {exp}", n + 1) };
            t.add_reference(RefSample { t_us: te, kind: RefKind::Event, value: f64::NAN, label: Some(lab) });
            t.add_reference(RefSample { t_us: te, kind: RefKind::Value, value: *exp, label: None });
            if *known {
                t.add_reference(RefSample { t_us: te, kind: RefKind::Anchor, value: *exp, label: None });
            }
            t.add_reference(RefSample { t_us: te + 2_500_000, kind: RefKind::Value, value: f64::NAN, label: None });
            prev = *actual;
            ts += 5.0;
        }
        t
    }

    #[test]
    fn landmarks_read_where_the_field_settled() {
        let t = follow_trace(6);
        let l = field_landmarks(&t, key_of(0x2E4, false, 0), &FieldSpec::little(0, 16, true)).unwrap();
        // step 7 was still moving for the first second of its measured part: read where it settled
        assert_eq!(l[6].raw, 90.0, "{l:#?}");
        assert!(l[6].settled && l[6].settled_s < 1.6, "{l:#?}");
        assert!(l.iter().all(|x| x.settled));
    }

    #[test]
    fn landmark_verification_accepts_the_right_scale_only() {
        let t = follow_trace(99);
        let key = key_of(0x2E4, false, 0);
        let spec = FieldSpec::little(0, 16, true);
        let ok = verify_landmarks(&t, key, &spec, 0.1, 0.0).unwrap();
        assert_eq!(ok.verdict, "PASS", "{ok:#?}");
        // the same scale with the wrong sign: order and sides fail
        let bad = verify_landmarks(&t, key, &spec, -0.1, 0.0).unwrap();
        assert_eq!(bad.verdict, "UNCONFIRMED", "{bad:#?}");
        // a wrong offset: the rest landmarks fail
        let off = verify_landmarks(&t, key, &spec, 0.1, 20.0).unwrap();
        assert_eq!(off.verdict, "UNCONFIRMED", "{off:#?}");
    }
}
