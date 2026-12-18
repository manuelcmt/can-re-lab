//! Small robust-statistics toolkit for the reverse-engineering pipeline.

/// Indices where both series are finite.
pub fn finite_pairs(a: &[f64], b: &[f64]) -> (Vec<f64>, Vec<f64>) {
    let mut x = Vec::with_capacity(a.len());
    let mut y = Vec::with_capacity(a.len());
    for (p, q) in a.iter().zip(b) {
        if p.is_finite() && q.is_finite() {
            x.push(*p);
            y.push(*q);
        }
    }
    (x, y)
}

pub fn mean(v: &[f64]) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.iter().sum::<f64>() / v.len() as f64
}

pub fn median(v: &[f64]) -> f64 {
    let mut s: Vec<f64> = v.iter().copied().filter(|x| x.is_finite()).collect();
    if s.is_empty() {
        return f64::NAN;
    }
    s.sort_by(|a, b| a.total_cmp(b));
    let n = s.len();
    if n % 2 == 1 {
        s[n / 2]
    } else {
        (s[n / 2 - 1] + s[n / 2]) / 2.0
    }
}

pub fn min_max(v: &[f64]) -> (f64, f64) {
    v.iter()
        .filter(|x| x.is_finite())
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), x| {
            (lo.min(*x), hi.max(*x))
        })
}

pub fn ptp(v: &[f64]) -> f64 {
    let (lo, hi) = min_max(v);
    if lo.is_finite() {
        hi - lo
    } else {
        0.0
    }
}

/// Fractional ranks (ties get the average rank).
pub fn ranks(v: &[f64]) -> Vec<f64> {
    let mut idx: Vec<usize> = (0..v.len()).collect();
    idx.sort_by(|a, b| v[*a].total_cmp(&v[*b]));
    let mut out = vec![0.0; v.len()];
    let mut i = 0;
    while i < idx.len() {
        let mut j = i;
        while j + 1 < idx.len() && v[idx[j + 1]] == v[idx[i]] {
            j += 1;
        }
        let r = (i + j) as f64 / 2.0;
        for k in &idx[i..=j] {
            out[*k] = r;
        }
        i = j + 1;
    }
    out
}

/// Pearson correlation of two equally long, finite series (0 when degenerate).
pub fn pearson(x: &[f64], y: &[f64]) -> f64 {
    let n = x.len().min(y.len());
    if n < 3 {
        return 0.0;
    }
    let (mx, my) = (mean(&x[..n]), mean(&y[..n]));
    let (mut sxy, mut sxx, mut syy) = (0.0, 0.0, 0.0);
    for i in 0..n {
        let (dx, dy) = (x[i] - mx, y[i] - my);
        sxy += dx * dy;
        sxx += dx * dx;
        syy += dy * dy;
    }
    if sxx <= 0.0 || syy <= 0.0 {
        return 0.0;
    }
    (sxy / (sxx * syy).sqrt()).clamp(-1.0, 1.0)
}

/// Spearman rank correlation over the finite pairs.
pub fn spearman(a: &[f64], b: &[f64]) -> f64 {
    let (x, y) = finite_pairs(a, b);
    if x.len() < 5 {
        return 0.0;
    }
    pearson(&ranks(&x), &ranks(&y))
}

/// Median of per-window Spearman over `n` contiguous windows (robust to local glitches).
pub fn windowed_spearman(a: &[f64], b: &[f64], n: usize) -> f64 {
    let (x, y) = finite_pairs(a, b);
    let len = x.len();
    if len < 5 {
        return 0.0;
    }
    let n = n.clamp(1, (len / 8).max(1));
    let mut vals = vec![];
    for w in 0..n {
        let (s, e) = (w * len / n, (w + 1) * len / n);
        let (xs, ys) = (&x[s..e], &y[s..e]);
        if ptp(xs) > 0.0 && ptp(ys) > 0.0 {
            vals.push(pearson(&ranks(xs), &ranks(ys)));
        }
    }
    if vals.is_empty() {
        return spearman(&x, &y);
    }
    median(&vals)
}

/// Least-squares `y = offset + scale * x` over finite pairs -> (scale, offset, r2).
pub fn linear_fit(a: &[f64], b: &[f64]) -> (f64, f64, f64) {
    let (x, y) = finite_pairs(a, b);
    if x.len() < 5 || ptp(&x) == 0.0 {
        return (0.0, 0.0, 0.0);
    }
    let (mx, my) = (mean(&x), mean(&y));
    let (mut sxy, mut sxx, mut syy) = (0.0, 0.0, 0.0);
    for i in 0..x.len() {
        let (dx, dy) = (x[i] - mx, y[i] - my);
        sxy += dx * dy;
        sxx += dx * dx;
        syy += dy * dy;
    }
    let scale = sxy / sxx;
    let offset = my - scale * mx;
    let r2 = if syy > 0.0 {
        (sxy * sxy / (sxx * syy)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (scale, offset, r2)
}

/// Theil-Sen slope (median of pairwise slopes; evenly subsampled to keep it O(k^2) with k <= 1200),
/// then offset = median(y - slope * x). Robust to wrong human inputs.
pub fn theil_sen(a: &[f64], b: &[f64]) -> Option<(f64, f64)> {
    let (x, y) = finite_pairs(a, b);
    if x.len() < 3 || ptp(&x) == 0.0 {
        return None;
    }
    let step = x.len().div_ceil(1200);
    let xs: Vec<f64> = x.iter().step_by(step).copied().collect();
    let ys: Vec<f64> = y.iter().step_by(step).copied().collect();
    let mut slopes = Vec::with_capacity(xs.len() * xs.len() / 2);
    for i in 0..xs.len() {
        for j in i + 1..xs.len() {
            let dx = xs[j] - xs[i];
            if dx != 0.0 {
                slopes.push((ys[j] - ys[i]) / dx);
            }
        }
    }
    if slopes.is_empty() {
        return None;
    }
    let slope = median(&slopes);
    let resid: Vec<f64> = x.iter().zip(&y).map(|(xi, yi)| yi - slope * xi).collect();
    Some((slope, median(&resid)))
}

/// Sample-and-hold lookup: last value at or before each query time (NaN before the first sample).
/// `times` must be sorted ascending.
pub fn sample_hold(times: &[f64], values: &[f64], q: f64) -> f64 {
    let i = times.partition_point(|t| *t <= q);
    if i == 0 {
        f64::NAN
    } else {
        values[i - 1]
    }
}

pub fn round_to(v: f64, digits: i32) -> f64 {
    let p = 10f64.powi(digits);
    (v * p).round() / p
}

/// Rounds to `sig` significant digits (for reporting scales like 0.000123).
pub fn round_sig(v: f64, sig: i32) -> f64 {
    if v == 0.0 || !v.is_finite() {
        return v;
    }
    let d = sig - 1 - v.abs().log10().floor() as i32;
    round_to(v, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basics() {
        assert_eq!(ranks(&[3.0, 1.0, 3.0, 2.0]), vec![2.5, 0.0, 2.5, 1.0]);
        assert_eq!(median(&[5.0, 1.0, 3.0]), 3.0);
        let x: Vec<f64> = (0..50).map(|i| i as f64).collect();
        let y: Vec<f64> = x.iter().map(|v| 0.5 * v + 2.0).collect();
        let (s, o, r2) = linear_fit(&x, &y);
        assert!((s - 0.5).abs() < 1e-9 && (o - 2.0).abs() < 1e-9 && r2 > 0.999);
        let mut y2 = y.clone();
        y2[10] = 1000.0; // one wrong human input
        let (s, o) = theil_sen(&x, &y2).unwrap();
        assert!((s - 0.5).abs() < 1e-9 && (o - 2.0).abs() < 1e-9);
        assert!((spearman(&x, &y2) - 0.94).abs() < 0.06);
        assert!(windowed_spearman(&x, &y2, 6) > 0.99);
        assert!(sample_hold(&[1.0, 2.0], &[10.0, 20.0], 0.5).is_nan());
        assert_eq!(sample_hold(&[1.0, 2.0], &[10.0, 20.0], 1.5), 10.0);
        assert_eq!(round_sig(0.0012345, 3), 0.00123);
    }
}
