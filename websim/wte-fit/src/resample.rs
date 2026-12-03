//! Decimation / resampling of the loaded wav to the 256-point frame.
//!
//!   * main case (N == 512): windowed-sinc FIR lowpass (31 taps, cutoff
//!     ~0.45 cycles/sample, Blackman window) + take every 2nd sample.
//!   * general case (N != 512): first linear-interpolate (circular — the wav
//!     is one period of a wave, so wrap the ends) to 512 positions, then the
//!     SAME filter + decimation to 256.
//!
//! The decimated row is the FIT TARGET: metrics and the whole fitter work in
//! this 256-point space. The filter choice only affects fit quality (the
//! target is what it is), not Rust/JS/C++ render parity.

use crate::types::clampf;

const TAPS: usize = 31;
const CUTOFF: f64 = 0.45;

/// FIR lowpass coefficients (windowed-sinc, Blackman, DC-normalized).
pub fn fir_taps() -> Vec<f64> {
    let c = (TAPS - 1) / 2;
    let mut h = Vec::with_capacity(TAPS);
    let mut sum = 0.0;
    for n in 0..TAPS {
        let m = (n as f64 - c as f64) * (2.0 * CUTOFF);
        let sinc = if m.abs() < 1e-12 { 1.0 } else { (std::f64::consts::PI * m).sin() / (std::f64::consts::PI * m) };
        let w = 0.42
            - 0.5 * (2.0 * std::f64::consts::PI * n as f64 / (TAPS - 1) as f64).cos()
            + 0.08 * (4.0 * std::f64::consts::PI * n as f64 / (TAPS - 1) as f64).cos();
        let v = 2.0 * CUTOFF * sinc * w;
        sum += v;
        h.push(v);
    }
    for v in h.iter_mut() {
        *v /= sum; // exact unity DC gain
    }
    h
}

/// Resample `samples` (an even count, one period) to exactly 256 points.
pub fn to_256(samples: &[f64]) -> [f64; 256] {
    let n = samples.len();
    debug_assert!(n >= 2);
    let taps = fir_taps();
    let c = (TAPS - 1) / 2;

    // Stage 1: get a 512-point intermediate (circular linear interp unless
    // already 512).
    let x: Vec<f64> = if n == 512 {
        samples.to_vec()
    } else {
        (0..512)
            .map(|i| {
                let pos = ((i as f64 + 0.5) * n as f64 / 512.0) % n as f64;
                let i0 = pos.floor() as usize;
                let i1 = (i0 + 1) % n;
                let f = pos - pos.floor();
                samples[i0] * (1.0 - f) + samples[i1] * f
            })
            .collect()
    };

    // Stage 2: circular FIR lowpass over the 512-point intermediate.
    let mut filtered = vec![0.0f64; 512];
    for i in 0..512 {
        let mut acc = 0.0;
        for (k, &t) in taps.iter().enumerate() {
            let idx = (i as isize - c as isize + k as isize).rem_euclid(512) as usize;
            acc += t * x[idx];
        }
        filtered[i] = acc;
    }

    // Stage 3: take every 2nd sample.
    let mut out = [0.0f64; 256];
    for k in 0..256 {
        out[k] = clampf(filtered[2 * k], -1.0, 1.0);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sine_roundtrip_shape() {
        // A 512-sample sine at 1 period decimates to a 256-sample sine with
        // only filter-transition error (small).
        let x: Vec<f64> = (0..512)
            .map(|i| (std::f64::consts::PI * 2.0 * i as f64 / 512.0).sin())
            .collect();
        let y = to_256(&x);
        // out[k] = filtered[2k] -> phase 2k/512 = k/256 (256-periodic grid,
        // NOT the editor's t = i/255 grid).
        let mut max_dev: f64 = 0.0;
        for i in 0..256 {
            let refv = (std::f64::consts::PI * 2.0 * i as f64 / 256.0).sin();
            max_dev = max_dev.max((y[i] - refv).abs());
        }
        assert!(max_dev < 0.02, "decimated sine deviates too much: {max_dev}");
    }

    #[test]
    fn dc_passthrough() {
        let x = vec![0.5f64; 512];
        let y = to_256(&x);
        assert!(y.iter().all(|&v| (v - 0.5).abs() < 1e-9));
    }

    #[test]
    fn odd_length_general_path() {
        // 300 samples (even, not 512) must work through the interp path.
        let x: Vec<f64> = (0..300)
            .map(|i| (std::f64::consts::PI * 2.0 * 3.0 * i as f64 / 300.0).sin())
            .collect();
        let y = to_256(&x);
        assert!(y.iter().all(|v| v.is_finite() && *v >= -1.0 && *v <= 1.0));
    }
}
