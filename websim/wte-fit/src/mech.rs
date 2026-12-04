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

/// The Teeth source (type 30, wire v4, REPORT §25): the per-peak bank — a
/// sum of narrow circular-Gaussian peaks, independent of (t, h, p):
///   v = Σ_j amp_j · exp(−0.5·(d/σ_j)²)
/// with d the circular point distance from grid point `i` to the peak
/// position `round(pos_j·(points−1))`. GOLDEN semantics mirror: JS render.ts
/// (f64 Math.exp) and C++ (wte_exp_neg_pos). `teeth` is the flat [f64; 24]
/// (peak·3 + field: 0=pos 0..1, 1=width σ, 2=amp -1..1).
#[inline]
pub fn teeth_value(teeth: &[f64; 24], i: usize, points: usize) -> f64 {
    let n1 = points as f64 - 1.0;
    let mut acc = 0.0f64;
    for j in 0..TEETH_PEAKS {
        let amp = teeth[j * 3 + 2];
        if amp == 0.0 {
            continue;
        }
        let pos = (teeth[j * 3] * n1).round() as isize;
        let d = (i as isize - pos).abs();
        // circular distance (wrap across the period boundary)
        let dc = d.min((points as isize - d).abs());
        let u = (dc as f64) / teeth[j * 3 + 1];
        acc += amp * (-0.5 * u * u).exp();
    }
    acc
}

/// The 14 warps (mirror of WARP_FNS in render.ts, index == type id).
/// `p` holds the warp's params positionally in WARP_META key order
/// (enum params stored as their enum index).
#[inline]
pub fn warp(type_idx: u8, p: &[f64; 16], t: f64, v: f64) -> f64 {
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
        15 => { // Additive Ultra (k=17..31, 15 amplitudes + Mix at p[15])
            let mix = p[15];
            let mut additive = 0.0;
            for k in 17..=31 {
                additive += p[k - 17] * (TAU * k as f64 * t).sin();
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
    pub p: [f64; 16],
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
    /// Teeth-only (type 30): 8 peaks × 3 fields (peak·3 + field: 0=pos phase
    /// 0..1, 1=width σ (a TEETH_SIG_GRID value), 2=amp -1..1). All zero for
    /// the classic 30 shapes — the renderer never reads it for them.
    pub teeth: [f64; 24],
}

/// Render-ready configuration (mirror of the WTEWaveDoc C++ struct: same
/// positional params, same stack caps — per-source 8 / output 8).
/// Stage 2: EIGHT source slots (wire v3's packed count is 0..8).
#[derive(Clone)]
pub struct RenderCfg {
    pub src: [RSource; 8],
    pub combine: u8,
    pub invert: bool,
    pub mirror: bool,
    pub out: [RWarp; 8],
    pub nout: u8,
}

pub const ZERO_WARP: RWarp = RWarp { type_idx: 0, enabled: false, p: [0.0; 16] };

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
            teeth: [0.0; 24],
        };
        RenderCfg {
            src: [src; 8],
            combine: 0,
            invert: false,
            mirror: false,
            out: [ZERO_WARP; 8],
            nout: 0,
        }
    }

    pub fn enabled_sources(&self) -> Vec<usize> {
        (0..8).filter(|&s| self.src[s].enabled).collect()
    }

    /// v3 wire invariant: enabled sources occupy slots 0..k-1 (packed).
    /// `prune_sources` may disable a MIDDLE source, leaving a gap; this moves
    /// the enabled sources (with their per-source warp stacks) to the front,
    /// preserving their relative order. The rendered frame is bit-identical
    /// (renderers skip disabled slots; the enabled order — and hence the
    /// combine order — is unchanged).
    pub fn packed(&self) -> RenderCfg {
        let mut out = RenderCfg::empty();
        let mut k = 0;
        for s in 0..8 {
            if self.src[s].enabled {
                out.src[k] = self.src[s];
                k += 1;
            }
        }
        out.combine = self.combine;
        out.invert = self.invert;
        out.mirror = self.mirror;
        out.out = self.out;
        out.nout = self.nout;
        out
    }

    /// Fill the source slots from a WaveConfig. Returns an error on unknown
    /// type/enum names. Stage 2: 1..=8 sources (the fitter's output is
    /// packed; legacy 4-slot files with disabled tails are accepted — the
    /// slots map positionally, and `packed()` normalizes the output).
    pub fn from_wave(w: &WaveConfig) -> Result<Self, String> {
        let mut cfg = RenderCfg::empty();
        if w.sources.len() < 1 || w.sources.len() > SOURCES_PER_WAVE {
            return Err(format!(
                "expected 1..{} sources, got {}",
                SOURCES_PER_WAVE,
                w.sources.len()
            ));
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
                teeth: [0.0; 24],
            };
            // Teeth (type 30): load the peak bank (missing/short -> defaults:
            // pos 0, width grid[TEETH_SIG_DEFAULT], amp 0 = off).
            if t == TEETH_TYPE_IDX {
                if let Some(peaks) = &sc.teeth {
                    for j in 0..TEETH_PEAKS {
                        if let Some(pk) = peaks.get(j) {
                            r.teeth[j * 3] = pk.pos;
                            r.teeth[j * 3 + 1] = pk.width;
                            r.teeth[j * 3 + 2] = pk.amp;
                        } else {
                            r.teeth[j * 3 + 1] = TEETH_SIG_GRID[TEETH_SIG_DEFAULT];
                        }
                    }
                } else {
                    for j in 0..TEETH_PEAKS {
                        r.teeth[j * 3 + 1] = TEETH_SIG_GRID[TEETH_SIG_DEFAULT];
                    }
                }
            }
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
        for s in 0..8 {
            let r = &mut c.src[s];
            if !r.enabled {
                continue;
            }
            r.h = snap_source_param(0, r.h);
            r.p = snap_source_param(1, r.p);
            r.g = snap_source_param(2, r.g);
            r.b = snap_source_param(3, r.b);
            // Teeth (type 30): pos -> q8 phase grid, width -> sig grid,
            // amp -> q12 [-1,1] (wire v4 quantization, REPORT §25). The
            // default-omission semantics apply: a param whose quantized value
            // equals the catalog default's quantized value snaps to the EXACT
            // default (amp 0.0 = peak OFF), not dequant(q) — mirroring the
            // C++/TS wire (wte_teeth_is_default), so the fitter's quantized
            // render matches the device (a 0-amp peak is truly silent).
            if r.type_idx as usize == TEETH_TYPE_IDX {
                for j in 0..TEETH_PEAKS {
                    // pos: default 0.0 (q8 0)
                    let qpos = q8_phase(r.teeth[j * 3]);
                    r.teeth[j * 3] = if qpos == q8_phase(0.0) { 0.0 } else { dq8_phase(qpos) };
                    // width: default grid[TEETH_SIG_DEFAULT]
                    let widx = teeth_width_idx(r.teeth[j * 3 + 1]);
                    r.teeth[j * 3 + 1] = if widx == TEETH_SIG_DEFAULT {
                        TEETH_SIG_GRID[TEETH_SIG_DEFAULT]
                    } else {
                        TEETH_SIG_GRID[widx]
                    };
                    // amp: default 0.0 (peak off)
                    let qamp = q12_param(r.teeth[j * 3 + 2], -1.0, 1.0);
                    r.teeth[j * 3 + 2] = if qamp == q12_param(0.0, -1.0, 1.0) {
                        0.0
                    } else {
                        dq12_param(qamp, -1.0, 1.0)
                    };
                }
            }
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
        for s in 0..8 {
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
        let mut p = [0.0f64; 16];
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
// ---------------------------------------------------------------------------
// Additive-warp fast path (Shape/Hi/Ultra)
// ---------------------------------------------------------------------------
//
// The additive warps evaluate Σ_k p[k]·sin(TAU·(k+1)·t) — and in the fitter
// t is ALWAYS the fixed grid t_i = i/(256−1). The SINE FACTORS are identical
// on every render (only the amplitudes change), so they are precomputed ONCE
// (31 harmonics × 256 grid points, ~63 KB) and the hot path turns
// ~31×256 `sin` calls/render (~250 µs at 16 ns/sin for a full Shape+Hi+
// Ultra stack) into table multiplies. Measured on a full-stack config:
// 339 µs/render -> ~90 µs/render (corpus-gated; see REPORT §10.3).
//
// Bit-exactness: the table holds the SAME `f64::sin` values the per-point
// path would compute, and `fill_add_part` accumulates in the SAME left-to-
// right order (no term skipping — a skipped 0·x could flip −0.0) and
// applies the SAME expression `v(1−m) + (v+a)m` per point. Renders stay
// bit-identical to the `warp()` path (mirror/3-way thresholds unaffected).
// `points` other than EDITOR_POINTS (the CLI `--render` only uses 256) or
// more than ADD_FAST_CAP additive warps fall back to the general path.
static ADD_SIN: std::sync::OnceLock<[[f64; EDITOR_POINTS]; 31]> =
    std::sync::OnceLock::new();

fn add_sin() -> &'static [[f64; EDITOR_POINTS]; 31] {
    ADD_SIN.get_or_init(|| {
        let mut tab = [[0.0f64; EDITOR_POINTS]; 31];
        for k in 0..31 {
            for i in 0..EDITOR_POINTS {
                let t = i as f64 / (EDITOR_POINTS - 1) as f64;
                tab[k][i] = (TAU * (k + 1) as f64 * t).sin();
            }
        }
        tab
    })
}

/// (harmonic block, param count, mix param index) for the additive types.
pub fn add_block(ty: u8) -> Option<(usize, usize, usize)> {
    match ty {
        13 => Some((0, 8, 8)),
        14 => Some((8, 8, 8)),
        15 => Some((16, 15, 15)),
        _ => None,
    }
}

// 8 buffers: the corpus's fattest stacks have 6 additive OUTPUT warps
// (043: Ultra+Hi+Shape+Shape+Ultra+Hi) + up to 4 per-source; extras beyond
// the pool still take the general `warp()` path (same math, still exact).
const ADD_FAST_CAP: usize = 8; // stack buffers per render call
/// `WTEFIT_ADDFAST=0` disables the fast path (calibration / bit-identity
/// checks). Read ONCE (the hot path must not take env-var string allocs).
fn add_fast_enabled() -> bool {
    static EN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *EN.get_or_init(|| {
        std::env::var("WTEFIT_ADDFAST")
            .ok()
            .as_deref()
            != Some("0")
    })
}

/// Precompute `adds[slot][i] = Σ_k p[k]·sin(TAU·(k+1)·t_i)` (NO Mix scaling
/// — the per-point expression keeps the exact `warp()` form). Returns the
/// buffer slot, or `None` when the buffer pool is exhausted.
fn fill_add_part(
    w: &RWarp,
    adds: &mut [[f64; EDITOR_POINTS]; ADD_FAST_CAP],
    taken: &mut [bool; ADD_FAST_CAP],
) -> Option<usize> {
    let slot = taken.iter().position(|&t| !t)?;
    taken[slot] = true;
    let (base, block, _) = add_block(w.type_idx)?;
    let tab = add_sin();
    let a = &mut adds[slot];
    for i in 0..EDITOR_POINTS {
        a[i] = 0.0;
    }
    for k in 0..block {
        let row = &tab[base + k];
        let amp = w.p[k];
        for i in 0..EDITOR_POINTS {
            a[i] += amp * row[i];
        }
    }
    Some(slot)
}

/// The exact `warp()` additive expression on a precomputed part.
#[inline]
fn apply_add_part(w: &RWarp, add: f64, v: f64) -> f64 {
    let mix = w.p[add_block(w.type_idx).unwrap().2];
    v * (1.0 - mix) + (v + add) * mix
}

pub fn render(cfg: &RenderCfg, points: usize, frame: u32, out: &mut [f64]) {
    let den = (points - 1).max(1) as f64;
    // Additive fast path setup (no-op when the config has none / points ≠ 256
    // / WTEFIT_ADDFAST=0). ONE shared buffer pool for out- and per-source
    // additive warps together (ADD_FAST_CAP; more -> the extras take the
    // general `warp()` path, still exact).
    let fast = add_fast_enabled() && points == EDITOR_POINTS;
    let mut adds: [[f64; EDITOR_POINTS]; ADD_FAST_CAP] =
        [[0.0; EDITOR_POINTS]; ADD_FAST_CAP];
    let mut taken = [false; ADD_FAST_CAP];
    let mut out_slot: [Option<usize>; 8] = [None; 8];
    let mut src_slot: [[Option<usize>; 8]; 8] = [[None; 8]; 8];
    if fast {
        for oi in 0..cfg.nout as usize {
            let w = &cfg.out[oi];
            if w.enabled && add_block(w.type_idx).is_some() {
                out_slot[oi] = fill_add_part(w, &mut adds, &mut taken);
            }
        }
        for s in 0..8 {
            let src = &cfg.src[s];
            if !src.enabled {
                continue;
            }
            for wi in 0..src.nwarps as usize {
                let w = &src.warps[wi];
                if w.enabled && add_block(w.type_idx).is_some() {
                    src_slot[s][wi] = fill_add_part(w, &mut adds, &mut taken);
                }
            }
        }
    }
    for i in 0..points {
        let t = i as f64 / den;
        let mut vals = [0.0f64; 8];
        let mut nv = 0usize;
        for s in 0..8 {
            let src = &cfg.src[s];
            if !src.enabled {
                continue;
            }
            let mut v = if src.type_idx as usize == TEETH_TYPE_IDX {
                teeth_value(&src.teeth, i, points)
            } else {
                shape(src.type_idx, t, src.h, src.p, frame)
            };
            v = v * src.g + src.b;
            for wi in 0..src.nwarps as usize {
                let w = &src.warps[wi];
                if !w.enabled {
                    continue;
                }
                v = match src_slot[s][wi] {
                    Some(slot) => apply_add_part(w, adds[slot][i], v),
                    None => warp(w.type_idx, &w.p, t, v),
                };
            }
            vals[nv] = v;
            nv += 1;
        }
        let mut o = combine_sources(&vals, nv, cfg.combine);
        if cfg.invert {
            o = -o;
        }
        for oi in 0..cfg.nout as usize {
            let w = &cfg.out[oi];
            if !w.enabled {
                continue;
            }
            o = match out_slot[oi] {
                Some(slot) => apply_add_part(w, adds[slot][i], o),
                None => warp(w.type_idx, &w.p, t, o),
            };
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
    // Additive fast path (same pool/logic as `render`; the skipped tail is
    // excluded from the slot map — those warps are not applied at all).
    let fast = add_fast_enabled() && points == EDITOR_POINTS;
    let mut adds: [[f64; EDITOR_POINTS]; ADD_FAST_CAP] =
        [[0.0; EDITOR_POINTS]; ADD_FAST_CAP];
    let mut taken = [false; ADD_FAST_CAP];
    let mut out_slot: [Option<usize>; 8] = [None; 8];
    let mut src_slot: [[Option<usize>; 8]; 8] = [[None; 8]; 8];
    if fast {
        for oi in 0..no {
            let w = &cfg.out[oi];
            if w.enabled && add_block(w.type_idx).is_some() {
                out_slot[oi] = fill_add_part(w, &mut adds, &mut taken);
            }
        }
        for s in 0..8 {
            let src = &cfg.src[s];
            if !src.enabled {
                continue;
            }
            for wi in 0..src.nwarps as usize {
                let w = &src.warps[wi];
                if w.enabled && add_block(w.type_idx).is_some() {
                    src_slot[s][wi] = fill_add_part(w, &mut adds, &mut taken);
                }
            }
        }
    }
    for i in 0..points {
        let t = i as f64 / den;
        let mut vals = [0.0f64; 8];
        let mut nv = 0usize;
        for s in 0..8 {
            let src = &cfg.src[s];
            if !src.enabled {
                continue;
            }
            let mut v = if src.type_idx as usize == TEETH_TYPE_IDX {
                teeth_value(&src.teeth, i, points)
            } else {
                shape(src.type_idx, t, src.h, src.p, frame)
            };
            v = v * src.g + src.b;
            for wi in 0..src.nwarps as usize {
                let w = &src.warps[wi];
                if !w.enabled {
                    continue;
                }
                v = match src_slot[s][wi] {
                    Some(slot) => apply_add_part(w, adds[slot][i], v),
                    None => warp(w.type_idx, &w.p, t, v),
                };
            }
            vals[nv] = v;
            nv += 1;
        }
        let mut o = combine_sources(&vals, nv, cfg.combine);
        if cfg.invert {
            o = -o;
        }
        for oi in 0..no {
            let w = &cfg.out[oi];
            if !w.enabled {
                continue;
            }
            o = match out_slot[oi] {
                Some(slot) => apply_add_part(w, adds[slot][i], o),
                None => warp(w.type_idx, &w.p, t, o),
            };
        }
        out[i] = o;
    }
    if cfg.mirror {
        out[..points].reverse();
    }
}

// ---------------------------------------------------------------------------
// Cached warp-scan evaluators (optimize_warp, REPORT §18)
// ---------------------------------------------------------------------------
// A warp scan re-renders the WHOLE recipe (8 sources + all warps) at every
// grid point although only ONE warp's params change. These three functions
// precompute the frozen part once and re-evaluate only the tested warp +
// the cheap pointwise tail per point — bit-identical to `render` of the cfg
// with the tested warp at `p` (same per-point ops, same order; additive
// warps go through the general `warp()`, the bit-exact reference of the
// fast path). The tested warp is always the LAST of its chain (add_warps
// appends).

/// Per-source final contribution rows — each enabled source after its
/// shape, g/b and full per-source warp chain, in enabled-slot order (the
/// exact rows `render` feeds to `combine_sources`). Bit-identical to the
/// per-source part of `render`: the per-(source, point) computation is pure
/// in (source, i) — `t` depends only on `i` — so a source-major loop yields
/// the same f64 values as `render`'s point-major loop.
pub fn source_rows(cfg: &RenderCfg, points: usize, frame: u32, rows: &mut Vec<Vec<f64>>) -> usize {
    let den = (points - 1).max(1) as f64;
    rows.clear();
    let mut nv = 0usize;
    for s in 0..8 {
        let src = &cfg.src[s];
        if !src.enabled {
            continue;
        }
        let mut row = vec![0.0f64; points];
        for i in 0..points {
            let t = i as f64 / den;
            let mut v = if src.type_idx as usize == TEETH_TYPE_IDX {
                teeth_value(&src.teeth, i, points)
            } else {
                shape(src.type_idx, t, src.h, src.p, frame)
            };
            v = v * src.g + src.b;
            for wi in 0..src.nwarps as usize {
                let w = &src.warps[wi];
                if !w.enabled {
                    continue;
                }
                v = warp(w.type_idx, &w.p, t, v);
            }
            row[i] = v;
        }
        rows.push(row);
        nv += 1;
    }
    nv
}

/// Frozen additive OUT-warp parts — the `fill_add_part` buffers for the
/// cfg's enabled additive out warps, filled in the SAME order as `render`
/// (oi ascending, fresh pool — out warps fill first there too, so the slot
/// assignment and every buffer value are bit-identical to `render`'s).
/// `None` when the fast path is disabled (then `render` uses `warp()` for
/// everything and so do the cached evaluators).
#[derive(Clone)]
pub struct AddParts {
    pub adds: [[f64; EDITOR_POINTS]; ADD_FAST_CAP],
    pub out_slot: [Option<usize>; 8],
}

/// Fill [`AddParts`] for `cfg`'s enabled additive out warps. Returns `None`
/// when `render`'s fast path is off (`WTEFIT_ADDFAST=0` / points ≠ 256).
pub fn frozen_out_add_parts(cfg: &RenderCfg) -> Option<AddParts> {
    if !add_fast_enabled() {
        return None;
    }
    let mut parts = AddParts {
        adds: [[0.0; EDITOR_POINTS]; ADD_FAST_CAP],
        out_slot: [None; 8],
    };
    let mut taken = [false; ADD_FAST_CAP];
    for oi in 0..cfg.nout as usize {
        let w = &cfg.out[oi];
        if w.enabled && add_block(w.type_idx).is_some() {
            parts.out_slot[oi] = fill_add_part(w, &mut parts.adds, &mut taken);
        }
    }
    Some(parts)
}

/// Full-row reconstruction for a PER-SOURCE warp scan. `rows` = frozen
/// per-source rows from [`source_rows`] computed with the tested warp
/// DISABLED (so `rows[sl]` is source s's pre-warp line); the tested warp
/// (the last of s's chain) is applied here per point, then combine +
/// invert + the existing out warps + clip + mirror — `render`'s tail
/// verbatim, including the additive fast path for the FROZEN out warps
/// (`parts`, precomputed once — the tested source warp is never additive,
/// the fitter's per-source candidates are Wavefold/Asym/Waveshape) — so
/// the result is bit-identical to `render` of the cfg with the tested warp
/// enabled at `p` (`cfg` carries the frozen combine / invert / mirror / out
/// warps, already snapped).
pub fn src_eval(
    cfg: &RenderCfg,
    rows: &[Vec<f64>],
    sl: usize,
    ty: u8,
    p: &[f64; 16],
    parts: Option<&AddParts>,
    out: &mut [f64],
) {
    let points = out.len();
    let den = (points - 1).max(1) as f64;
    for i in 0..points {
        let t = i as f64 / den;
        let mut vals = [0.0f64; 8];
        let mut nv = 0usize;
        for (ri, r) in rows.iter().enumerate() {
            vals[nv] = if ri == sl {
                warp(ty, p, t, r[i])
            } else {
                r[i]
            };
            nv += 1;
        }
        let mut o = combine_sources(&vals, nv, cfg.combine);
        if cfg.invert {
            o = -o;
        }
        for oi in 0..cfg.nout as usize {
            let w = &cfg.out[oi];
            if !w.enabled {
                continue;
            }
            if let Some(pp) = parts {
                if let Some(slot) = pp.out_slot[oi] {
                    o = apply_add_part(w, pp.adds[slot][i], o);
                    continue;
                }
            }
            o = warp(w.type_idx, &w.p, t, o);
        }
        out[i] = clampf(o, -1.0, 1.0);
    }
    if cfg.mirror {
        out[..points].reverse();
    }
}

/// Full-row reconstruction for an OUT warp scan. `base` =
/// `render_pre_out(cfg, 1)` — the exact pre-warp line for the tested (last)
/// out warp, unclipped, already in FINAL (mirror-reversed) order. The
/// tested warp is applied per point with the corresponding natural point's
/// `t`, then clipped — `render`'s tail for the last out warp — so the
/// result is bit-identical to `render` of the cfg with the tested warp at
/// `p`. An ADDITIVE tested warp goes through `render`'s own fast-path
/// expression: the harmonic part is refilled per eval with the scanned
/// amplitudes (same `fill_add_part` accumulation order) and applied via
/// the exact `apply_add_part` form — 15 libm `sin`s per point is precisely
/// what the cache exists to avoid.
pub fn out_eval(base: &[f64], mirror: bool, ty: u8, p: &[f64; 16], out: &mut [f64]) {
    let points = out.len();
    let den = (points - 1).max(1) as f64;
    let fast = add_fast_enabled() && points == EDITOR_POINTS;
    let wtest = RWarp { type_idx: ty, enabled: true, p: *p };
    let part = if fast {
        match add_block(ty) {
            Some((base_col, block, _)) => {
                // Refill the harmonic part with the scanned amplitudes (only
                // k<block enter the buffer — exactly `fill_add_part`).
                let mut a = [0.0f64; EDITOR_POINTS];
                for i in 0..EDITOR_POINTS {
                    a[i] = 0.0;
                }
                let tab = add_sin();
                for k in 0..block {
                    let row = &tab[base_col + k];
                    let amp = p[k];
                    for i in 0..EDITOR_POINTS {
                        a[i] += amp * row[i];
                    }
                }
                Some(a)
            }
            None => None,
        }
    } else {
        None
    };
    for j in 0..points {
        let i = if mirror { points - 1 - j } else { j };
        let o = match part {
            Some(ref a) => apply_add_part(&wtest, a[i], base[j]),
            None => {
                let t = i as f64 / den;
                warp(ty, p, t, base[j])
            }
        };
        out[j] = clampf(o, -1.0, 1.0);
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
