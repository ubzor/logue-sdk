//! Mechanism: rendering + quantized rendering + metrics.
//!
//! `render()` is a line-for-line f64 port of
//! `websim/app/src/lib/wavetable/render.ts::renderWave` (the golden semantics
//! — read that file in full; this is its Rust mirror). Every formula,
//! operation order, and JS-specific quirk is preserved:
//!   * `frac(x) = x - floor(x)` (positive for negative x, like JS)
//!   * `js_round` = Math.round (half toward +∞) — see types::js_round
//!   * Noise: mulberry32 with the EXACT JS seed chain
//!     `seed = frameIndex * 7919 + harmonic * 131; rng(seed + floor(t*256))`
//!   * `Math.sign`, `Math.pow`, clip, mirror (full row reversal) — same as JS
//!
//! The C++ renderer (osc_wte_render.h) is the same mechanism with float32 +
//! fast helpers (LUT sine, fast atan/pow) — it is NOT bit-identical to this
//! f64 port (that difference is the P0/P1 LUT tolerance, ~7.5e-5).

use crate::types::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const TAU: f64 = std::f64::consts::PI * 2.0; // == JS `Math.PI * 2`

#[inline]
pub fn frac(x: f64) -> f64 {
    x - x.floor()
}

#[inline]
pub fn tri(t: f64) -> f64 {
    1.0 - 4.0 * (frac(t) - 0.5).abs()
}

/// One mulberry32 step (bit-identical to the JS implementation in render.ts:
/// `a=(a+0x6d2b79f5)|0; t=imul(a^(a>>>15),1|a); t=(t+imul(t^(t>>>7),61|t))^t;
/// return ((t^(t>>>14))>>>0)/2^32`).
#[inline]
pub fn mulberry32(seed: u32) -> f64 {
    let a = seed.wrapping_add(0x6d2b79f5);
    let t = a ^ (a >> 15);
    let t = t.wrapping_mul(1 | a); // Math.imul — 32-bit multiply
    let t = (t.wrapping_add((t ^ (t >> 7)).wrapping_mul(61 | t))) ^ t;
    let t = t ^ (t >> 14);
    t as f64 / 4294967296.0
}

/// The 30 source shapes (mirror of SOURCE_FNS in render.ts, index == type id).
/// `frame` is only used by Noise (seed = frame*7919 + h*131 + floor(t*256)).
#[inline]
pub fn shape(type_idx: u8, t: f64, h: f64, p: f64, frame: u32) -> f64 {
    let x = h * t + p; // the common phase argument (same order as JS: h*t + p)
    match type_idx {
        0 => (TAU * x).sin(),                                        // Sine
        1 => tri(x),                                                 // Triangle
        2 => 2.0 * frac(x) - 1.0,                                    // Saw
        3 => {
            let s = (TAU * x).sin();
            if s >= 0.0 { 1.0 } else { -1.0 }                        // Square
        }
        4 => {
            if frac(x) < 0.5 { 1.0 } else { -1.0 }                   // Pulse
        }
        5 => (TAU * x).sin().max(0.0) - 0.5,                         // Half Sine
        6 => {
            let u = frac(x) - 0.5;
            1.0 - 8.0 * u * u                                        // Parabola
        }
        7 => {
            let v = 2.0 * frac(x) - 1.0;
            1.0 - v * v                                              // Bell
        }
        8 => {
            let u = frac(x);
            (2.0 / std::f64::consts::PI) * (2.0 * (std::f64::consts::PI * (u - 0.5)).tan()).atan()
                                                                     // S-Curve
        }
        9 => {
            let u = frac(x);
            if u < 0.25 { u * 4.0 - 1.0 }
            else if u < 0.75 { 1.0 }
            else { 2.0 - u * 4.0 }                                   // Trapezoid
        }
        10 => js_round(4.0 * frac(x) - 0.5) * 0.5,                   // Stairs
        11 => {
            let s = (TAU * x).sin();
            s * s - 0.5                                              // Sine²
        }
        12 => (TAU * x + 0.5 * (2.0 * TAU * x).sin()).sin(),          // FM Sine
        13 => {
            let xx = 2.0 * x - 1.0;                                  // Sinc
            if xx.abs() < 1e-6 { 1.0 } else { (std::f64::consts::PI * xx).sin() / (std::f64::consts::PI * xx) }
        }
        14 => (TAU * (x + 0.5 * x * x)).sin(),                        // Chirp (x is NOT frac'd before x²)
        15 => (-8.0 * (t - 0.5) * (t - 0.5)).exp() * (TAU * x).sin(), // Wave Pkt
        16 => {
            let u = frac(x);
            (2.0 / std::f64::consts::PI) * (8.0 * (std::f64::consts::PI * (u - 0.5)).tan()).atan()
                                                                     // Smooth Sq
        }
        17 => {
            let u = frac(x);                                          // Sharkfin
            if u < 0.5 { (u * 2.0).powf(0.3) * 0.5 - 0.5 } else { ((1.0 - u) * 2.0).powf(3.0) * 0.5 - 0.5 }
        }
        18 => 1.0 - (2.0 * frac(x) - 1.0).abs().powf(8.0),            // Spike
        19 => {
            // Noise — overridden with the seeded version (JS: mulberry32
            // seed = frameIndex*7919 + harmonic*131; rng(seed + floor(t*256)))
            let seed = frame as f64 * 7919.0 + h * 131.0;
            let s = seed + (t * 256.0).floor();
            // JS `>>> 0` (ToUint32): truncate toward zero, mod 2^32.
            let a = (s.trunc() as i64).wrapping_rem(1 << 32);
            mulberry32(a as u32) * 2.0 - 1.0
        }
        20 => {
            let v = (TAU * x).sin();                                  // Cubed
            v.signum() * v.abs().powf(3.0)
        }
        21 => {
            let u = frac(x);                                          // Two Bumps
            (-32.0 * (u - 0.25) * (u - 0.25)).exp()
                + (-32.0 * (u - 0.75) * (u - 0.75)).exp()
                - 0.5
        }
        22 => 1.0 - (2.0 * frac(x) - 1.0).abs(),                      // Folded
        23 => {
            let u = frac(x);                                          // Asym Tri
            if u < 0.3 { (u / 0.3) * 2.0 - 1.0 } else { ((0.7 - u) / 0.7) * 2.0 - 1.0 }
        }
        24 => {
            let v = (TAU * x).sin();                                  // Pinch
            v.signum() * v.abs().sqrt()
        }
        25 => {
            let v = (TAU * x).sin();                                  // PD Sine
            (TAU * x + 0.3 * v).sin()
        }
        26 => {
            // Organ
            let s1 = (TAU * x).sin();
            let s2 = (2.0 * TAU * x).sin();
            let s3 = (3.0 * TAU * x).sin();
            (s1 + 0.5 * s2 + 0.33 * s3) / 1.83
        }
        27 => (2.0 * frac(2.0 * x) - 1.0) - (2.0 * frac(x) - 1.0),    // Sync Saw
        28 => {
            let v = (TAU * x).sin();                                  // Bit Crush
            js_round(v * 8.0) / 8.0
        }
        29 => (TAU * x).sin() * (3.0 * TAU * x).sin(),                // Ring Sine
        _ => 0.0,
    }
}

/// The 14 warps (mirror of WARP_FNS in render.ts, index == type id).
/// `p` holds the warp's params positionally in WARP_META key order
/// (enum params stored as their enum index).
#[inline]
pub fn warp(type_idx: u8, p: &[f64; 9], t: f64, v: f64) -> f64 {
    match type_idx {
        0 => { // Wavefold
            let (gain, bias) = (p[0], p[1]);
            1.0 - (2.0 * frac((v * gain + bias + 1.0) / 2.0) - 1.0).abs()
        }
        1 => (TAU * p[0] * t).sin(),                                  // Hard Sync (v unused)
        2 => (TAU * (t + p[1] * (TAU * p[0] * t).sin())).sin(),       // FM (v unused)
        3 => { // Waveshape
            let mode = js_round(p[0]) as i64;
            let drive = p[1];
            match mode {
                0 => (drive * v).tanh(),                              // Tahn
                1 => (2.0 / std::f64::consts::PI) * (drive * v).atan(), // Atan
                2 => v * (1.0 - (v * v) / 3.0),                       // Cubic
                3 => (std::f64::consts::PI / 2.0 * v).sin(),          // Sin
                _ => v,
            }
        }
        4 => { // Bitcrush
            let bits = js_round(p[0]);
            // JS `1 << (bits - 1)`: shift count ToInt32 then & 31.
            let sh = (bits as i64 - 1) & 31;
            let levels = (1i64 << sh) as f64;
            if levels > 0.0 { js_round(v * levels) / levels } else { v }
        }
        5 => v.signum() * v.abs().powf(p[0]),                         // Exponent
        6 => v * (1.0 - p[0] * 0.5),                                  // CZ Reso (Window unused)
        7 => (TAU * (t + p[0] * (TAU * t).sin() * 0.25)).sin(),       // Bend (v unused)
        8 => {
            if frac(t) < p[0] { v } else { -v }                       // PWM
        }
        9 => { // Asym
            let amount = p[0];
            let scaled = if v > 0.0 { v * (1.0 + amount) } else { v * (1.0 - amount) };
            scaled / (1.0 + amount).max(1.0 - amount)
        }
        10 => v * (1.0 + p[0] * 0.5),                                 // Formant
        11 => { // Spectral Tilt
            let (tilt, mix) = (p[0], p[1]);
            v * (1.0 - mix) + v * (1.0 - tilt * 0.5) * mix
        }
        12 => { // Ring Mod
            let (freq, depth) = (p[0], p[1]);
            v * (1.0 - depth + depth * (TAU * freq * t).sin())
        }
        13 => { // Additive Shape
            let mix = p[8];
            let mut additive = 0.0;
            for k in 1..=8 {
                additive += p[k - 1] * (TAU * k as f64 * t).sin();
            }
            v * (1.0 - mix) + (v + additive) * mix
        }
        14 => { // Additive Hi
            let mix = p[8];
            let mut additive = 0.0;
            for k in 9..=16 {
                additive += p[k - 9] * (TAU * k as f64 * t).sin();
            }
            v * (1.0 - mix) + (v + additive) * mix
        }
        _ => v,                                                       // unknown warp — passthrough
    }
}

// ---------------------------------------------------------------------------
// Fast render configuration (positional params — the hot path uses no maps)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct RWarp {
    pub type_idx: u8,
    pub enabled: bool,
    pub p: [f64; 9],
}

#[derive(Clone, Copy)]
pub struct RSource {
    pub enabled: bool,
    pub type_idx: u8,
    pub h: f64,
    pub p: f64,
    pub g: f64,
    pub b: f64,
    pub warps: [RWarp; 8],
    pub nwarps: u8,
}

/// Render-ready configuration (mirror of the WTEWaveDoc C++ struct: same
/// positional params, same stack caps — per-source 8 / output 8).
#[derive(Clone)]
pub struct RenderCfg {
    pub src: [RSource; 4],
    pub combine: u8,
    pub invert: bool,
    pub mirror: bool,
    pub out: [RWarp; 8],
    pub nout: u8,
}

pub const ZERO_WARP: RWarp = RWarp { type_idx: 0, enabled: false, p: [0.0; 9] };

impl RenderCfg {
    pub fn empty() -> Self {
        let src = RSource {
            enabled: false,
            type_idx: 0,
            h: 1.0,
            p: 0.0,
            g: 1.0,
            b: 0.0,
            warps: [ZERO_WARP; 8],
            nwarps: 0,
        };
        RenderCfg {
            src: [src; 4],
            combine: 0,
            invert: false,
            mirror: false,
            out: [ZERO_WARP; 8],
            nout: 0,
        }
    }

    pub fn enabled_sources(&self) -> Vec<usize> {
        (0..4).filter(|&s| self.src[s].enabled).collect()
    }

    /// Fill the source slots from a WaveConfig. Returns an error on unknown
    /// type/enum names.
    pub fn from_wave(w: &WaveConfig) -> Result<Self, String> {
        let mut cfg = RenderCfg::empty();
        if w.sources.len() != SOURCES_PER_WAVE {
            return Err(format!("expected {} sources, got {}", SOURCES_PER_WAVE, w.sources.len()));
        }
        for (s, sc) in w.sources.iter().enumerate() {
            let Some(t) = source_type_idx(&sc.type_name) else {
                return Err(format!("unknown source type '{}'", sc.type_name));
            };
            let mut r = RSource {
                enabled: sc.enabled,
                type_idx: t as u8,
                h: sc.harmonic,
                p: sc.phase,
                g: sc.gain,
                b: sc.bias,
                warps: [ZERO_WARP; 8],
                nwarps: 0,
            };
            if sc.enabled {
                if let Some(list) = w.per_source_warp.get(s) {
                    if list.len() > 8 {
                        return Err("per-source warp stack exceeds 8".into());
                    }
                    for witem in list {
                        r.warps[r.nwarps as usize] = RWarp::from_item(witem)?;
                        r.nwarps += 1;
                    }
                }
            }
            cfg.src[s] = r;
        }
        cfg.combine = match combine_idx(&w.combine) {
            Some(c) => c as u8,
            None => return Err(format!("unknown combine '{}'", w.combine)),
        };
        cfg.invert = w.modifiers.invert;
        cfg.mirror = w.modifiers.mirror;
        if w.output_warp.len() > 8 {
            return Err("output warp stack exceeds 8".into());
        }
        for witem in &w.output_warp {
            cfg.out[cfg.nout as usize] = RWarp::from_item(witem)?;
            cfg.nout += 1;
        }
        Ok(cfg)
    }

    /// Snap every parameter to the wire grids (the "quantized config").
    pub fn snapped(&self) -> RenderCfg {
        let mut c = self.clone();
        for s in 0..4 {
            let r = &mut c.src[s];
            if !r.enabled {
                continue;
            }
            r.h = snap_source_param(0, r.h);
            r.p = snap_source_param(1, r.p);
            r.g = snap_source_param(2, r.g);
            r.b = snap_source_param(3, r.b);
        }
        let snap_warp = |w: &mut RWarp| {
            let meta = WARP_META[w.type_idx as usize];
            for k in 0..meta.params.len() {
                w.p[k] = snap_warp_param(w.type_idx as usize, k, w.p[k]);
            }
        };
        for w in &mut c.out[..c.nout as usize] {
            snap_warp(w);
        }
        for s in 0..4 {
            for w in &mut c.src[s].warps[..c.src[s].nwarps as usize] {
                snap_warp(w);
            }
        }
        c
    }
}

impl RWarp {
    /// Build a positional-param warp from a JSON WarpItem (missing params take
    /// the catalog default, enum names become indices).
    pub fn from_item(item: &WarpItem) -> Result<Self, String> {
        let Some(t) = warp_type_idx(&item.type_name) else {
            return Err(format!("unknown warp type '{}'", item.type_name));
        };
        let meta = WARP_META[t];
        let mut p = [0.0f64; 9];
        for (k, pm) in meta.params.iter().enumerate() {
            let v = match item.params.get(pm.key) {
                Some(ParamValue::Number(x)) => *x,
                Some(ParamValue::Enum(s)) if pm.is_enum => {
                    // enum member -> index
                    let n: &[&str] = if pm.hi > 2.5 { &WAVESHAPE_MODES } else { &CZ_WINDOWS };
                    match n.iter().position(|m| *m == s.as_str()) {
                        Some(i) => i as f64,
                        None => return Err(format!("unknown {} value '{}'", pm.key, s)),
                    }
                }
                Some(ParamValue::Enum(s)) => return Err(format!("{} must be numeric, got '{}'", pm.key, s)),
                None => pm.def,
            };
            p[k] = v;
        }
        Ok(RWarp { type_idx: t as u8, enabled: item.enabled, p })
    }

    /// JSON WarpItem back from a positional warp (all catalog params emitted;
    /// enums as their names).
    pub fn to_item(&self, id: &str) -> WarpItem {
        let meta = WARP_META[self.type_idx as usize];
        let mut params = BTreeMap::new();
        for (k, pm) in meta.params.iter().enumerate() {
            if pm.is_enum {
                let n: &[&str] = if pm.hi > 2.5 { &WAVESHAPE_MODES } else { &CZ_WINDOWS };
                let i = js_round(clampf(p_safe(self.p[k]), 0.0, (n.len() - 1) as f64)) as usize;
                params.insert(pm.key.to_string(), ParamValue::Enum(n[i].to_string()));
            } else {
                params.insert(pm.key.to_string(), ParamValue::Number(self.p[k]));
            }
        }
        WarpItem {
            id: id.to_string(),
            type_name: meta.name.to_string(),
            enabled: self.enabled,
            params,
        }
    }
}

fn p_safe(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

// ---------------------------------------------------------------------------
// The renderer (render.ts parity)
// ---------------------------------------------------------------------------

fn combine_sources(vals: &[f64], nv: usize, mode: u8) -> f64 {
    if nv == 0 {
        return 0.0;
    }
    if nv == 1 {
        return vals[0];
    }
    match mode {
        0 => {
            let mut s = 0.0; // values.reduce((a,b) => a+b, 0)
            for v in &vals[..nv] {
                s += v;
            }
            s
        }
        1 => {
            let mut s = 1.0; // values.reduce((a,b) => a*b, 1)
            for v in &vals[..nv] {
                s *= v;
            }
            s
        }
        2 => vals[..nv].iter().cloned().fold(f64::INFINITY, f64::min), // Min
        3 => vals[..nv].iter().cloned().fold(f64::NEG_INFINITY, f64::max), // Max
        4 => vals[0] * (0.5 + 0.5 * vals[1]),                          // AM
        _ => {
            let mut s = 0.0;
            for v in &vals[..nv] {
                s += v;
            }
            2.0 * frac(s) - 1.0                                       // Wrap
        }
    }
}

/// Render ONE wave into `out` (len == points) — the render.ts mirror.
pub fn render(cfg: &RenderCfg, points: usize, frame: u32, out: &mut [f64]) {
    let den = (points - 1).max(1) as f64;
    for i in 0..points {
        let t = i as f64 / den;
        let mut vals = [0.0f64; 4];
        let mut nv = 0usize;
        for s in 0..4 {
            let src = &cfg.src[s];
            if !src.enabled {
                continue;
            }
            let mut v = shape(src.type_idx, t, src.h, src.p, frame);
            v = v * src.g + src.b;
            for w in &src.warps[..src.nwarps as usize] {
                if w.enabled {
                    v = warp(w.type_idx, &w.p, t, v);
                }
            }
            vals[nv] = v;
            nv += 1;
        }
        let mut o = combine_sources(&vals, nv, cfg.combine);
        if cfg.invert {
            o = -o;
        }
        for w in &cfg.out[..cfg.nout as usize] {
            if w.enabled {
                o = warp(w.type_idx, &w.p, t, o);
            }
        }
        out[i] = clampf(o, -1.0, 1.0);
    }
    if cfg.mirror {
        out[..points].reverse();
    }
}

/// Render like `render` but WITHOUT the final clip and without applying the
/// last `skip_out` output warps (used by the Additive Shape LSQ to observe the
/// pre-warp signal). No clip = the exact pre-warp line.
pub fn render_pre_out(cfg: &RenderCfg, points: usize, frame: u32, skip_out: usize, out: &mut [f64]) {
    let den = (points - 1).max(1) as f64;
    let no = (cfg.nout as usize).saturating_sub(skip_out);
    for i in 0..points {
        let t = i as f64 / den;
        let mut vals = [0.0f64; 4];
        let mut nv = 0usize;
        for s in 0..4 {
            let src = &cfg.src[s];
            if !src.enabled {
                continue;
            }
            let mut v = shape(src.type_idx, t, src.h, src.p, frame);
            v = v * src.g + src.b;
            for w in &src.warps[..src.nwarps as usize] {
                if w.enabled {
                    v = warp(w.type_idx, &w.p, t, v);
                }
            }
            vals[nv] = v;
            nv += 1;
        }
        let mut o = combine_sources(&vals, nv, cfg.combine);
        if cfg.invert {
            o = -o;
        }
        for w in &cfg.out[..no] {
            if w.enabled {
                o = warp(w.type_idx, &w.p, t, o);
            }
        }
        out[i] = o;
    }
    if cfg.mirror {
        out[..points].reverse();
    }
}

// ---------------------------------------------------------------------------
// Metrics (computed in the NATURAL space of the source wav)
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Metrics {
    pub target_rms: f64,
    pub fit_rms: f64,
    pub rms_err: f64,
    pub max_err: f64,
    /// Index of the first point achieving `max_err` (0 for empty input).
    pub max_err_idx: usize,
    pub corr: f64,
    /// % of points with |x| ≥ 0.999 (mentor point 4: clip diagnostics — a
    /// clipped TARGET means the mechanism must reproduce hard rails; a
    /// clipped FIT means the optimizer is punching peaks past the rail).
    #[serde(default)]
    pub target_clipped_pct: f64,
    #[serde(default)]
    pub fit_clipped_pct: f64,
}

#[inline]
pub fn rms(x: &[f64]) -> f64 {
    let s: f64 = x.iter().map(|v| v * v).sum();
    (s / x.len().max(1) as f64).sqrt()
}

/// RMS error between two equal-length rows.
pub fn rms_err(a: &[f64], b: &[f64]) -> f64 {
    let s: f64 = a.iter().zip(b).map(|(x, y)| {
        let d = x - y;
        d * d
    }).sum();
    (s / a.len().max(1) as f64).sqrt()
}

#[inline]
pub fn max_err(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| (x - y).abs()).fold(0.0f64, f64::max)
}

/// Index of the first point achieving `max_err` (0 for empty input).
pub fn max_err_idx(a: &[f64], b: &[f64]) -> usize {
    let mut bi = 0usize;
    let mut bv = 0.0f64;
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        let d = (x - y).abs();
        if d > bv {
            bv = d;
            bi = i;
        }
    }
    bi
}

/// Pearson correlation of two rows (0 on degenerate zero-variance inputs).
pub fn corr(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len() as f64;
    let ma = a.iter().sum::<f64>() / n;
    let mb = b.iter().sum::<f64>() / n;
    let (mut cov, mut va, mut vb) = (0.0, 0.0, 0.0);
    for i in 0..a.len() {
        let da = a[i] - ma;
        let db = b[i] - mb;
        cov += da * db;
        va += da * da;
        vb += db * db;
    }
    if va < 1e-24 || vb < 1e-24 {
        return 0.0;
    }
    cov / (va.sqrt() * vb.sqrt())
}

/// % of points at (or beyond) the rail: |x| ≥ 0.999.
pub fn clip_pct(x: &[f64]) -> f64 {
    let c = x.iter().filter(|&&v| v.abs() >= 0.999).count();
    100.0 * c as f64 / x.len().max(1) as f64
}

pub fn compute_metrics(target: &[f64], fit: &[f64]) -> Metrics {
    Metrics {
        target_rms: rms(target),
        fit_rms: rms(fit),
        rms_err: rms_err(target, fit),
        max_err: max_err(target, fit),
        max_err_idx: max_err_idx(target, fit),
        corr: corr(target, fit),
        target_clipped_pct: clip_pct(target),
        fit_clipped_pct: clip_pct(fit),
    }
}
