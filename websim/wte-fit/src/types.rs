//! Data model + catalogs + quantization.
//!
//! 1:1 Rust port of the web-editor data model:
//!   * `websim/app/src/lib/editor/types.ts` — WaveConfig/SourceConfig/WarpItem,
//!     SOURCE_TYPES, WARP_TYPES, WAVESHAPE_MODES, CZ_WINDOWS, WARP_META,
//!     COMBINE_MODES, SOURCE_PARAM_SPECS.
//!   * `websim/app/src/lib/editor/wte_compress.ts` — the quantization grid
//!     (q8 harmonic/phase/gain/bias, q12 warp params, `wteParamRange`), which
//!     mirrors `platform/nts-1_mkii/drone-osc/osc_wte_wire.h`
//!     (q8_harmonic_quant / q12_param_quant / wte_param_range).
//!
//! JSON field names must stay identical to types.ts — the UI agent consumes
//! this exact contract.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Number of waves (morph frames) in an editor document.
pub const WAVE_COUNT: usize = 16;
/// Number of source slots per wave (fixed).
pub const SOURCES_PER_WAVE: usize = 8;
/// Points per frame (the wavetable resolution).
pub const EDITOR_POINTS: usize = 256;

// ---------------------------------------------------------------------------
// JSON value types
// ---------------------------------------------------------------------------

/// A warp parameter value: plain number, or a string enum member
/// (Waveshape `Mode` = one of WAVESHAPE_MODES, CZ Reso `Window` = one of
/// CZ_WINDOWS, Math `F` = formula string).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(untagged)]
pub enum ParamValue {
    Number(f64),
    Enum(String),
}

impl ParamValue {
    /// Numeric value (enums / strings read as 0.0).
    pub fn as_f64(&self) -> f64 {
        match self {
            ParamValue::Number(x) => *x,
            ParamValue::Enum(_) => 0.0,
        }
    }
}

// ---------------------------------------------------------------------------
// Document model (mirrors types.ts)
// ---------------------------------------------------------------------------

/// One source slot of a wave (mirrors `SourceConfig`).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SourceConfig {
    pub enabled: bool,
    #[serde(rename = "type")]
    pub type_name: String,
    /// Dominant partial / repetition factor (1-based; 0.25 = f/4 sub-octave).
    pub harmonic: f64,
    /// Phase offset in [0, 1).
    pub phase: f64,
    /// Amplitude multiplier (0..2).
    pub gain: f64,
    /// Vertical DC offset (-1..1, added before the combine step).
    pub bias: f64,
    /// The peak bank — ONLY present on `type == "Teeth"` sources (wire v4,
    /// REPORT §25): 8 fixed slots, amp 0 = peak off. Absent on every classic
    /// shape (the wire carries no extra bits for them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub teeth: Option<Vec<TeethPeak>>,
}

/// The two boolean modifiers on the combined signal (mirrors `CombineModifiers`).
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct CombineModifiers {
    pub invert: bool,
    pub mirror: bool,
}

/// A warp instance (mirrors `WarpItem`). `params` is keyed by the param names
/// from WARP_META; numeric params are JSON numbers, enum params are strings.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct WarpItem {
    pub id: String,
    #[serde(rename = "type")]
    pub type_name: String,
    pub enabled: bool,
    pub params: BTreeMap<String, ParamValue>,
}

/// One wave = one recipe (mirrors `WaveConfig`).
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct WaveConfig {
    pub name: String,
    /// 1..=SOURCES_PER_WAVE sources (stage 2: the fitter's output is always
    /// packed — enabled sources only, in slots 0..k-1; legacy 4-slot files
    /// with disabled tails still deserialize).
    pub sources: Vec<SourceConfig>,
    /// One of COMBINE_MODES.
    pub combine: String,
    pub modifiers: CombineModifiers,
    /// One warp list per source slot (parallel to `sources`).
    #[serde(rename = "perSourceWarp")]
    pub per_source_warp: Vec<Vec<WarpItem>>,
    /// Warp stack applied after combine + modifiers.
    pub output_warp: Vec<WarpItem>,
}

impl WaveConfig {
    /// An empty wave: 4 disabled default sources, Sum, no modifiers/warps
    /// (mirrors `newSource`/`createDefaultWave` defaults: Sine h=1 p=0 g=1 b=0).
    pub fn empty(name: &str) -> Self {
        let src = SourceConfig {
            enabled: false,
            type_name: "Sine".into(),
            harmonic: 1.0,
            phase: 0.0,
            gain: 1.0,
            bias: 0.0,
            teeth: None,
        };
        WaveConfig {
            name: name.into(),
            sources: vec![src; SOURCES_PER_WAVE],
            combine: "Sum".into(),
            modifiers: CombineModifiers::default(),
            per_source_warp: vec![Vec::new(); SOURCES_PER_WAVE],
            output_warp: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Catalogs (mirror types.ts — order == C++ type id, keep in sync)
// ---------------------------------------------------------------------------

/// The 31 usable source shapes (index == type id; 30 = Teeth, wire v4).
pub const SOURCE_TYPES: [&str; 31] = [
    "Sine", "Triangle", "Saw", "Square", "Pulse", "Half Sine", "Parabola", "Bell",
    "S-Curve", "Trapezoid", "Stairs", "Sine²", "FM Sine", "Sinc", "Chirp", "Wave Pkt",
    "Smooth Sq", "Sharkfin", "Spike", "Noise", "Cubed", "Two Bumps", "Folded",
    "Asym Tri", "Pinch", "PD Sine", "Organ", "Sync Saw", "Bit Crush", "Ring Sine",
    "Teeth",
];

// ---------------------------------------------------------------------------
// Teeth source (type 30, wire v4) — MIRROR of types.ts / osc_wte_doc.h.
// A bank of N narrow circular-Gaussian peaks; per-peak (pos q8, width 3-bit
// sig-grid index, amp q12 [-1,1]); amp 0 = peak off.
// ---------------------------------------------------------------------------
pub const TEETH_TYPE_IDX: usize = 30;
pub const TEETH_PEAKS: usize = 8;
/// The width grid (σ in render-grid points). v4 FORMAT CONSTANT.
pub const TEETH_SIG_GRID: [f64; 9] = [0.3, 0.5, 0.75, 1.0, 1.5, 2.2, 3.5, 5.6, 9.0];
/// The catalog default width index (σ = 1.0) — the default-omission anchor.
pub const TEETH_SIG_DEFAULT: usize = 3;

/// Index of the FIRST grid value >= sig (exact grid values map to themselves;
/// midpoints round up; below -> 0, above -> last). Mirrors wte_teeth_width_idx
/// (C++) / teethWidthIdx (TS) 1:1.
pub fn teeth_width_idx(sig: f64) -> usize {
    for i in 0..TEETH_SIG_GRID.len() {
        if sig <= TEETH_SIG_GRID[i] {
            return i;
        }
    }
    TEETH_SIG_GRID.len() - 1
}

/// One peak of a Teeth source (mirrors TS `TeethPeak`).
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct TeethPeak {
    /// Position, phase 0..1 (wire: q8 grid).
    pub pos: f64,
    /// Width σ (a TEETH_SIG_GRID value; wire: 3-bit grid index).
    pub width: f64,
    /// Amplitude -1..1 (wire: q12 grid; 0 = peak off).
    pub amp: f64,
}

/// The 15 warp types (index == type id).
pub const WARP_TYPES: [&str; 16] = [
    "Wavefold", "Hard Sync", "FM", "Waveshape", "Bitcrush", "Exponent", "CZ Reso",
    "Bend", "PWM", "Asym", "Formant", "Spectral Tilt", "Ring Mod", "Additive Shape",
    "Additive Hi", "Additive Ultra",
];

/// Waveshape `Mode` enum (index == stored value).
pub const WAVESHAPE_MODES: [&str; 4] = ["Tahn", "Atan", "Cubic", "Sin"];

/// CZ Reso `Window` enum (index == stored value).
pub const CZ_WINDOWS: [&str; 3] = ["Saw", "Tri", "Trap"];

/// Combine method names (index == wire value).
pub const COMBINE_MODES: [&str; 6] = ["Sum", "Multiply", "Min", "Max", "AM", "Wrap"];

pub fn source_type_idx(name: &str) -> Option<usize> {
    SOURCE_TYPES.iter().position(|s| *s == name)
}
pub fn warp_type_idx(name: &str) -> Option<usize> {
    WARP_TYPES.iter().position(|s| *s == name)
}
pub fn combine_idx(name: &str) -> Option<usize> {
    COMBINE_MODES.iter().position(|s| *s == name)
}
pub fn waveshape_mode_idx(name: &str) -> Option<usize> {
    WAVESHAPE_MODES.iter().position(|s| *s == name)
}
pub fn cz_window_idx(name: &str) -> Option<usize> {
    CZ_WINDOWS.iter().position(|s| *s == name)
}

/// Param spec: name, kind (number / enum / math-string), default, and the
/// [lo, hi) quantization range (mirror of WARP_META in types.ts +
/// wteParamRange in wte_compress.ts / wte_param_range in osc_wte_wire.h).
#[derive(Clone, Copy)]
pub struct WarpParamMeta {
    pub key: &'static str,
    /// false = number, true = string enum (Waveshape Mode / CZ Reso Window).
    pub is_enum: bool,
    /// Enum range for quantization (Waveshape Mode [0,4), CZ Reso Window [0,2));
    /// for numbers the param's [lo, hi).
    pub lo: f64,
    pub hi: f64,
    pub def: f64,
}

#[derive(Clone, Copy)]
pub struct WarpTypeMeta {
    pub name: &'static str,
    pub params: &'static [WarpParamMeta],
}

const NUM: f64 = 0.0; // placeholder to keep const arrays uniform (def)

// Param tables (key order == types.ts WARP_META == wte_warp_meta in osc_wte_doc.h).
const P_WAVEFOLD: [WarpParamMeta; 2] = [
    WarpParamMeta { key: "Gain", is_enum: false, lo: 0.0, hi: 4.0, def: 1.0 },
    WarpParamMeta { key: "Bias", is_enum: false, lo: -1.0, hi: 1.0, def: 0.0 },
];
const P_HARD_SYNC: [WarpParamMeta; 1] =
    [WarpParamMeta { key: "Ratio", is_enum: false, lo: 0.0, hi: 4.0, def: 1.0 }];
const P_FM: [WarpParamMeta; 2] = [
    WarpParamMeta { key: "Ratio", is_enum: false, lo: 0.0, hi: 8.0, def: 1.0 },
    WarpParamMeta { key: "Index", is_enum: false, lo: 0.0, hi: 4.0, def: 0.5 },
];
const P_WAVESHAPE: [WarpParamMeta; 2] = [
    // Mode: enum index in WAVESHAPE_MODES; quant range [0,4) per spec.
    WarpParamMeta { key: "Mode", is_enum: true, lo: 0.0, hi: 4.0, def: 0.0 },
    WarpParamMeta { key: "Drive", is_enum: false, lo: 0.0, hi: 4.0, def: 1.0 },
];
const P_BITCRUSH: [WarpParamMeta; 2] = [
    // Bits: integer 1..16 (snap = rounding, NOT the q12 grid).
    WarpParamMeta { key: "Bits", is_enum: false, lo: 1.0, hi: 16.0, def: 8.0 },
    // Rate: unused by the renderer, but snaps on the [0,1] grid.
    WarpParamMeta { key: "Rate", is_enum: false, lo: 0.0, hi: 1.0, def: 1.0 },
];
const P_EXPONENT: [WarpParamMeta; 1] =
    [WarpParamMeta { key: "Power", is_enum: false, lo: 0.1, hi: 8.0, def: 1.0 }];
const P_CZ_RESO: [WarpParamMeta; 2] = [
    WarpParamMeta { key: "Reso", is_enum: false, lo: 0.0, hi: 1.0, def: 0.5 },
    // Window: enum index in CZ_WINDOWS; quant range [0,2) per spec.
    WarpParamMeta { key: "Window", is_enum: true, lo: 0.0, hi: 2.0, def: 0.0 },
];
const P_BEND: [WarpParamMeta; 1] =
    [WarpParamMeta { key: "Amount", is_enum: false, lo: -1.0, hi: 1.0, def: 0.0 }];
const P_PWM: [WarpParamMeta; 1] =
    [WarpParamMeta { key: "Width", is_enum: false, lo: 0.0, hi: 1.0, def: 0.5 }];
const P_ASYM: [WarpParamMeta; 1] =
    [WarpParamMeta { key: "Amount", is_enum: false, lo: -1.0, hi: 1.0, def: 0.0 }];
const P_FORMANT: [WarpParamMeta; 1] =
    [WarpParamMeta { key: "Shift", is_enum: false, lo: -1.0, hi: 1.0, def: 0.0 }];
const P_SPECTRAL_TILT: [WarpParamMeta; 2] = [
    WarpParamMeta { key: "Tilt", is_enum: false, lo: 0.0, hi: 2.0, def: 0.5 },
    WarpParamMeta { key: "Mix", is_enum: false, lo: 0.0, hi: 1.0, def: 1.0 },
];
const P_RING_MOD: [WarpParamMeta; 2] = [
    WarpParamMeta { key: "Freq", is_enum: false, lo: 0.0, hi: 8.0, def: 1.0 },
    WarpParamMeta { key: "Depth", is_enum: false, lo: 0.0, hi: 1.0, def: 1.0 },
];
const P_ADDITIVE_SHAPE: [WarpParamMeta; 9] = [
    WarpParamMeta { key: "1", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "2", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "3", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "4", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "5", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "6", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "7", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "8", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "Mix", is_enum: false, lo: 0.0, hi: 1.0, def: 0.5 },
];
const P_ADDITIVE_HI: [WarpParamMeta; 9] = [
    WarpParamMeta { key: "9", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "10", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "11", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "12", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "13", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "14", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "15", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "16", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "Mix", is_enum: false, lo: 0.0, hi: 1.0, def: 0.5 },
];
const P_ADDITIVE_ULTRA: [WarpParamMeta; 16] = [
    WarpParamMeta { key: "17", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "18", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "19", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "20", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "21", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "22", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "23", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "24", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "25", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "26", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "27", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "28", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "29", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "30", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "31", is_enum: false, lo: -1.0, hi: 1.0, def: NUM },
    WarpParamMeta { key: "Mix", is_enum: false, lo: 0.0, hi: 1.0, def: 0.5 },
];

/// Full catalog of the 16 warps (mirror of WARP_META in types.ts).
pub static WARP_META: [WarpTypeMeta; 16] = [
    WarpTypeMeta { name: "Wavefold", params: &P_WAVEFOLD },
    WarpTypeMeta { name: "Hard Sync", params: &P_HARD_SYNC },
    WarpTypeMeta { name: "FM", params: &P_FM },
    WarpTypeMeta { name: "Waveshape", params: &P_WAVESHAPE },
    WarpTypeMeta { name: "Bitcrush", params: &P_BITCRUSH },
    WarpTypeMeta { name: "Exponent", params: &P_EXPONENT },
    WarpTypeMeta { name: "CZ Reso", params: &P_CZ_RESO },
    WarpTypeMeta { name: "Bend", params: &P_BEND },
    WarpTypeMeta { name: "PWM", params: &P_PWM },
    WarpTypeMeta { name: "Asym", params: &P_ASYM },
    WarpTypeMeta { name: "Formant", params: &P_FORMANT },
    WarpTypeMeta { name: "Spectral Tilt", params: &P_SPECTRAL_TILT },
    WarpTypeMeta { name: "Ring Mod", params: &P_RING_MOD },
    WarpTypeMeta { name: "Additive Shape", params: &P_ADDITIVE_SHAPE },
    WarpTypeMeta { name: "Additive Hi", params: &P_ADDITIVE_HI },
    WarpTypeMeta { name: "Additive Ultra", params: &P_ADDITIVE_ULTRA },
];

/// [lo, hi) for one warp param (mirror of `wteParamRange` in wte_compress.ts
/// and `wte_param_range` in osc_wte_wire.h).
pub fn wte_param_range(type_idx: usize, key: usize) -> (f64, f64) {
    let meta = WARP_META[type_idx];
    if key >= meta.params.len() {
        return (0.0, 1.0);
    }
    let p = meta.params[key];
    (p.lo, p.hi)
}

// ---------------------------------------------------------------------------
// Quantization (mirror of wte_compress.ts / osc_wte_wire.h — the wire grids)
// ---------------------------------------------------------------------------

/// JS `Math.round`: round half toward +∞ (Math.round(-0.5) == -0).
/// Rust's `f64::round` rounds half away from zero and would DIFFER at exactly
/// x.5 for negative x (used by Stairs / Bitcrush / Bit Crush shapes).
#[inline]
pub fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

#[inline]
pub fn clampf(x: f64, lo: f64, hi: f64) -> f64 {
    if x < lo { lo } else if x > hi { hi } else { x }
}

/// harmonic 0..16, 256 levels, step 16/255.
#[inline]
pub fn q8_harmonic(v: f64) -> u8 {
    (clampf(v, 0.0, 16.0) * (255.0 / 16.0) + 0.5).floor() as u8
}
#[inline]
pub fn dq8_harmonic(q: u8) -> f64 {
    q as f64 * (16.0 / 255.0)
}

/// phase 0..1, 256 levels.
#[inline]
pub fn q8_phase(v: f64) -> u8 {
    (clampf(v, 0.0, 1.0) * 255.0 + 0.5).floor() as u8
}
#[inline]
pub fn dq8_phase(q: u8) -> f64 {
    q as f64 * (1.0 / 255.0)
}

/// gain 0..2, 256 levels.
#[inline]
pub fn q8_gain(v: f64) -> u8 {
    (clampf(v, 0.0, 2.0) * (255.0 / 2.0) + 0.5).floor() as u8
}
#[inline]
pub fn dq8_gain(q: u8) -> f64 {
    q as f64 * (2.0 / 255.0)
}

/// bias -1..1, 256 levels with 127.5 offset (zero is NOT on the grid).
#[inline]
pub fn q8_bias(v: f64) -> u8 {
    (clampf(v, -1.0, 1.0) * (255.0 / 2.0) + 127.5 + 0.5).floor() as u8
}
#[inline]
pub fn dq8_bias(q: u8) -> f64 {
    (q as f64 - 127.5) * (2.0 / 255.0)
}

/// warp param, 4096 levels in [lo, hi).
#[inline]
pub fn q12_param(v: f64, lo: f64, hi: f64) -> u16 {
    let mut t = if hi > lo { (v - lo) / (hi - lo) } else { 0.0 };
    t = clampf(t, 0.0, 1.0);
    (t * 4095.0 + 0.5).floor() as u16
}
#[inline]
pub fn dq12_param(q: u16, lo: f64, hi: f64) -> f64 {
    lo + (q as f64 / 4095.0) * (hi - lo)
}

/// Snap one source param to its wire value (quant then dequant).
pub fn snap_source_param(kind: u8, v: f64) -> f64 {
    match kind {
        0 => dq8_harmonic(q8_harmonic(v)),
        1 => dq8_phase(q8_phase(v)),
        2 => dq8_gain(q8_gain(v)),
        _ => dq8_bias(q8_bias(v)),
    }
}

/// Snap one warp param to its wire value (quant then dequant).
///  * Waveshape `Mode` / CZ Reso `Window`: round to the enum index.
///  * Bitcrush `Bits`: round to an integer in 1..16 (NOT the q12 grid).
///  * everything else: q12 grid in `wte_param_range`.
pub fn snap_warp_param(type_idx: usize, key: usize, v: f64) -> f64 {
    let meta = WARP_META[type_idx];
    if key >= meta.params.len() {
        return v;
    }
    let p = meta.params[key];
    if p.is_enum {
        let n = if p.hi > 2.5 { WAVESHAPE_MODES.len() } else { CZ_WINDOWS.len() };
        js_round(clampf(v, 0.0, (n - 1) as f64))
    } else if type_idx == 4 && key == 0 {
        // Bitcrush Bits
        clampf(js_round(v), 1.0, 16.0)
    } else {
        dq12_param(q12_param(v, p.lo, p.hi), p.lo, p.hi)
    }
}
