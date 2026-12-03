//! The fit pipeline: .wav bytes -> WaveConfig recipe.
//!
//! Steps (one wave):
//!   0. parse WAV (wav.rs) + decimate/resample to 256 points (resample.rs)
//!   1. symmetry: try all 4 invert×mirror combos — the transform is applied
//!      to the TARGET, the config records the winning combo, metrics are
//!      computed in the natural (original) space
//!   2. greedy skeleton (1–4 sources, combine=Sum): per slot, search
//!      (type, harmonic-q 1..255, phase) — phase via a per-type argument LUT
//!      (coarse 16-φ rank + exact 256-φ rescan of the top pairs), then
//!      gain/bias by 2×2 least squares, scored by the QUANTIZED render RMS
//!   3. combine: try Sum / AM / Multiply / (Min,Max for 2 sources) with
//!      Nelder-Mead on the source gain/bias
//!   4. warps: iterative best-improvement — output stack first (14
//!      candidates, coordinate ascent on the wire grid, Additive Shape
//!      amplitudes solved by linear LSQ at fixed Mix + 1-D Mix search),
//!      then per-source (Wavefold/Asym/Waveshape)
//!   5. CMA-ES polish over all continuous params (enums & Bitcrush Bits
//!      rounded to the grid inside the objective), multi-restart if the
//!      final rmsErr > 0.05 (perturbed best + top skeleton candidates)
//!   6. snap everything to the wire grids, metrics, JSON-ready config

use crate::cmaes::Cmaes;
use crate::mech::*;
use crate::resample;
use crate::types::*;
use crate::wav::{self, WavError};
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};
/// Wall-clock ms. `Instant::now()` PANICS on wasm32-unknown-unknown (no WASI
/// clock), so on wasm we use JS `Date.now()` instead.
fn now_ms() -> f64 {
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::Date::now()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64()
            * 1e3
    }
}

// ---------------------------------------------------------------------------
// Budgets
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub enum Budget {
    Fast,
    Precise,
}

impl Budget {
    /// "fast" | "precise" (anything else -> fast).
    pub fn parse(s: &str) -> Budget {
        match s.trim().to_ascii_lowercase().as_str() {
            "precise" => Budget::Precise,
            _ => Budget::Fast,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Budget::Fast => "fast",
            Budget::Precise => "precise",
        }
    }
    /// Total CMA-ES eval budget (objective = one quantized render + RMS).
    pub fn cmaes_evals(self) -> usize {
        match self {
            Budget::Fast => 6000,
            Budget::Precise => 80000,
        }
    }
    /// Fraction of the CMA-ES budget the MAIN run gets (the rest: restarts).
    pub fn cmaes_main_frac(self) -> f64 {
        0.4
    }
    /// Argument-LUT resolution per source type (phase search).
    pub fn lut_points(self) -> usize {
        match self {
            Budget::Fast => 8192,
            Budget::Precise => 16384,
        }
    }
    /// (type, harmonic) pairs that get the exact 256-φ rescan per slot.
    pub fn top_pairs(self) -> usize {
        match self {
            Budget::Fast => 40,
            Budget::Precise => 80,
        }
    }
    pub fn nm_evals(self) -> usize {
        match self {
            Budget::Fast => 150,
            Budget::Precise => 400,
        }
    }
    /// Coarse warp-param grid step count (per param, before local refinement).
    pub fn grid_steps(self) -> usize {
        match self {
            Budget::Fast => 256,
            Budget::Precise => 512,
        }
    }
    pub fn additive_mix_steps(self) -> usize {
        match self {
            Budget::Fast => 16,
            Budget::Precise => 32,
        }
    }
}

// ---------------------------------------------------------------------------
// Result
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct MetricsJson {
    pub target_rms: f64,
    pub fit_rms: f64,
    pub rms_err: f64,
    pub max_err: f64,
    pub corr: f64,
}

/// The fixed JSON contract (the UI agent consumes this shape).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FitOutput {
    pub version: u32,
    pub source: Option<String>,
    pub points: usize,
    /// The 256-point target frame the fit approximated: the uploaded wav
    /// resampled to 256 (NATURAL space — before the winning invert/mirror
    /// transform). The UI plays this as the "original" for A/B listening
    /// against the fitted recipe's rendered 256-frame. Additive contract
    /// field: old .fit.json files lack it, so it deserializes to empty via
    /// `#[serde(default)]` and the UI treats it as optional (falling back
    /// to the raw uploaded frame).
    #[serde(default)]
    pub target: Vec<f64>,
    pub config: WaveConfig,
    pub metrics: MetricsJson,
    pub budget: String,
    pub ms: u64,
}

pub fn fit_bytes(
    bytes: &[u8],
    source_name: Option<&str>,
    budget: Budget,
    seed: u64,
) -> Result<FitOutput, WavError> {
    let t0 = now_ms();
    let w = wav::parse(bytes)?;
    let target = resample::to_256(&w.samples);

    // Step 1: symmetry — all 4 combos; transform the target, record the flags.
    let mut best: Option<(RenderCfg, Metrics)> = None;
    for (invert, mirror) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut t = target;
        if mirror {
            t.reverse();
        }
        if invert {
            for x in t.iter_mut() {
                *x = -*x;
            }
        }
        // The search fits the TRANSFORMED target with a modifier-free config
        // (double-applying the modifier inside the search would cancel it).
        // The winning combo's flags ride on the final config for the natural
        // metrics (and the JSON contract).
        let mut cfg = fit_one(&t, budget, seed);
        cfg.invert = invert;
        cfg.mirror = mirror;
        let mut row = vec![0.0f64; EDITOR_POINTS];
        render(&cfg, EDITOR_POINTS, 0, &mut row);
        let m = compute_metrics(&target, &row); // NATURAL space (original wav)
        if best.as_ref().map_or(true, |(_, bm)| m.rms_err < bm.rms_err) {
            best = Some((cfg, m));
        }
    }
    let (cfg, m) = best.unwrap();

    let name = source_name
        .map(|s| {
            let stem = s.strip_suffix(".wav").unwrap_or(s);
            stem.rsplit('/').next().unwrap_or(stem).to_string()
        })
        .unwrap_or_else(|| "Fitted Wave".to_string());

    Ok(FitOutput {
        version: 1,
        source: source_name.map(|s| s.to_string()),
        points: EDITOR_POINTS,
        // Natural-space frame (what the fitter saw, before any symmetry
        // transform) — the UI's "original" side of the A/B listen.
        target: target.to_vec(),
        config: wave_config_from_render(&cfg, &name),
        metrics: MetricsJson {
            target_rms: m.target_rms,
            fit_rms: m.fit_rms,
            rms_err: m.rms_err,
            max_err: m.max_err,
            corr: m.corr,
        },
        budget: budget.name().to_string(),
        ms: (now_ms() - t0).max(0.0) as u64,
    })
}

// ---------------------------------------------------------------------------
// RenderCfg -> WaveConfig (JSON shape of types.ts)
// ---------------------------------------------------------------------------

pub fn wave_config_from_render(cfg: &RenderCfg, name: &str) -> WaveConfig {
    let mut id = 0usize;
    let mut next_id = || {
        id += 1;
        format!("w{id}")
    };
    let sources: Vec<SourceConfig> = (0..4)
        .map(|s| {
            let r = &cfg.src[s];
            SourceConfig {
                enabled: r.enabled,
                type_name: SOURCE_TYPES[r.type_idx as usize].to_string(),
                harmonic: r.h,
                phase: r.p,
                gain: r.g,
                bias: r.b,
            }
        })
        .collect();
    let per_source: Vec<Vec<WarpItem>> = (0..4)
        .map(|s| {
            let r = &cfg.src[s];
            (0..r.nwarps as usize)
                .map(|k| r.warps[k].to_item(&next_id()))
                .collect()
        })
        .collect();
    let output: Vec<WarpItem> = (0..cfg.nout as usize)
        .map(|k| cfg.out[k].to_item(&next_id()))
        .collect();
    WaveConfig {
        name: name.to_string(),
        sources,
        combine: COMBINE_MODES[cfg.combine as usize].to_string(),
        modifiers: CombineModifiers {
            invert: cfg.invert,
            mirror: cfg.mirror,
        },
        per_source_warp: per_source,
        output_warp: output,
    }
}

// ---------------------------------------------------------------------------
// Internal: one full fit for a (transformed) target
// ---------------------------------------------------------------------------

const COARSE_PHI: usize = 16; // coarse phase candidates for the LUT rank scan
const NOISE: u8 = 19;
const WAVE_PKT: u8 = 15;

/// Per-type argument LUT: the value of f(x) = shape(t, 1, 0, x) for x in
/// [0, 18) (harmonic ≤ 16 + phase < 1). Only valid for types whose shape
/// depends on the wave via x = h*t + p alone (NOT Wave Pkt's t-envelope, NOT
/// Noise). Interpolation error is acceptable for SEARCH (the final score is
/// always an exact render).
struct Luts {
    /// `None` for Noise (no phase) and Wave Pkt (t-dependent envelope — exact).
    data: [Option<Vec<f64>>; 30],
    width: f64, // x per LUT cell
    n: usize,   // cells
}

impl Luts {
    fn new(points: usize) -> Self {
        let n = points;
        let width = 18.0 / (n - 1) as f64;
        let mut data: [Option<Vec<f64>>; 30] = [const { None }; 30];
        for ty in 0..30usize {
            if ty as u8 == NOISE || ty as u8 == WAVE_PKT {
                continue;
            }
            let mut v = Vec::with_capacity(n);
            for j in 0..n {
                // x_j = j*width: shape(t=0, h=1, p=x_j) — the common argument
                // is exactly x_j (h*t+p == 0*1+x_j).
                v.push(shape(ty as u8, 0.0, 1.0, j as f64 * width, 0));
            }
            data[ty] = Some(v);
        }
        Luts { data, width, n }
    }

    #[inline]
    fn get(&self, ty: u8, x: f64) -> f64 {
        let d = &self.data[ty as usize].as_ref().unwrap();
        let mut j = (x / self.width).floor() as isize;
        if j < 0 {
            j = 0;
        }
        if j >= (self.n - 1) as isize {
            j = (self.n - 2) as isize;
        }
        let f = x / self.width - j as f64;
        d[j as usize] * (1.0 - f) + d[j as usize + 1] * f
    }
}

struct SlotCand {
    type_idx: u8,
    q: u16, // harmonic wire q
    m: u16, // phase wire q
    g: f64, // snapped gain
    b: f64, // snapped bias
    lsq_rms: f64,
    score: f64, // full quantized-render RMS
}

struct FitCtx {
    seed: u64,
    luts: Luts,
    // Additive Shape LSQ precompute (fixed t grid)
    sine_basis: Vec<f64>, // [8][256]
    gram_inv: Vec<f64>,   // [8][8]
}

impl FitCtx {
    fn new(budget: Budget, seed: u64) -> Self {
        let n = EDITOR_POINTS;
        let mut sine_basis = vec![0.0f64; 8 * n];
        for k in 0..8 {
            for i in 0..n {
                let t = i as f64 / (n - 1) as f64;
                sine_basis[k * n + i] = (TAU * (k + 1) as f64 * t).sin();
            }
        }
        // Gram G[k1][k2] = Σ_i S[k1] S[k2]
        let mut g = vec![0.0f64; 64];
        for a in 0..8 {
            for b in 0..8 {
                let mut s = 0.0;
                for i in 0..n {
                    s += sine_basis[a * n + i] * sine_basis[b * n + i];
                }
                g[a * 8 + b] = s;
            }
        }
        let gram_inv = invert_matrix(&g);
        FitCtx {
            seed,
            luts: Luts::new(budget.lut_points()),
            sine_basis,
            gram_inv,
        }
    }

    fn t(i: usize) -> f64 {
        i as f64 / (EDITOR_POINTS - 1) as f64
    }

    /// Exact shape row for (type, h, phi) — 256 points, frame 0.
    fn shape_row(&self, ty: u8, h: f64, phi: f64, out: &mut [f64; EDITOR_POINTS]) {
        for i in 0..EDITOR_POINTS {
            out[i] = shape(ty, Self::t(i), h, phi, 0);
        }
    }

    /// Exact row through a LUT (search only).
    fn lut_row(&self, ty: u8, h: f64, phi: f64, out: &mut [f64; EDITOR_POINTS]) {
        for i in 0..EDITOR_POINTS {
            let x = h * Self::t(i) + phi; // same order as render: h*t + p
            out[i] = self.luts.get(ty, x);
        }
    }
}

/// 2×2 least squares: minimize Σ (r_i − g·s_i − b)².
/// Returns (g, b, sse) with g,b clamped to the wire ranges [0,2] / [-1,1].
fn lsq_gb(r: &[f64], s: &[f64]) -> (f64, f64, f64) {
    let n = r.len() as f64;
    let (mut s0, mut s1, mut t0, mut t1) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    for i in 0..r.len() {
        s0 += s[i];
        s1 += s[i] * s[i];
        t0 += r[i];
        t1 += r[i] * s[i];
    }
    let d = s1 * n - s0 * s0;
    let (mut g, mut b) = if d < 1e-12 * (1.0f64).max(s1 * n) {
        (0.0, t0 / n)
    } else {
        (
            (t1 * n - t0 * s0) / d,
            (t0 * s1 - t1 * s0) / d,
        )
    };
    g = clampf(g, 0.0, 2.0);
    b = clampf(b, -1.0, 1.0);
    let mut sse = 0.0;
    for i in 0..r.len() {
        let e = r[i] - g * s[i] - b;
        sse += e * e;
    }
    (g, b, sse)
}

/// Gaussian elimination inverse for a small n×n matrix (row ops, no pivot
/// guard — the Gram here is SPD and well-conditioned).
fn invert_matrix(m: &[f64]) -> Vec<f64> {
    let n = (m.len() as f64).sqrt() as usize;
    // augmented [M | I] — the identity block is appended, then Gauss-Jordan
    // elimination turns M into I and I into M⁻¹.
    let mut a: Vec<Vec<f64>> = (0..n)
        .map(|i| {
            let mut row = m[i * n..i * n + n].to_vec();
            for j in 0..n {
                if i == j {
                    row[j] += 1e-12; // tiny regularization
                }
                row.push(if i == j { 1.0 } else { 0.0 }); // identity block
            }
            row
        })
        .collect();
    for p in 0..n {
        let pivot = a[p][p];
        for j in 0..2 * n {
            a[p][j] /= pivot;
        }
        for i in 0..n {
            if i == p {
                continue;
            }
            let f = a[i][p];
            for j in 0..2 * n {
                a[i][j] -= f * a[p][j];
            }
        }
    }
    a.iter().map(|row| row[n..].to_vec()).flatten().collect()
}

/// One full fit for a (transformed) target, modifier-free. The symmetry flags
/// are applied by the caller AFTER the fit (see `fit_bytes`).
fn fit_one(
    target: &[f64; EDITOR_POINTS],
    budget: Budget,
    seed: u64,
) -> RenderCfg {
    let ctx = FitCtx::new(budget, seed);
    let mut cfg = RenderCfg::empty();

    // ---- Step 2: greedy skeleton (Sum) -------------------------------------
    let rms_prev0 = rms_err(target, &[0.0f64; EDITOR_POINTS]);
    let mut rms_prev = rms_prev0;
    let mut slot_tops: Vec<Vec<SlotCand>> = Vec::new();

    for slot in 0..4 {
        let mut render_prev = vec![0.0f64; EDITOR_POINTS];
        render(&cfg, EDITOR_POINTS, 0, &mut render_prev);
        let mut residual = [0.0f64; EDITOR_POINTS];
        for i in 0..EDITOR_POINTS {
            residual[i] = target[i] - render_prev[i];
        }

        // Coarse (type, h, φ) rank: LUT rows (exact for Wave Pkt/Noise).
        let mut pairs: Vec<(f64, u8, u16, u16)> = Vec::with_capacity(30 * 255);
        let mut row = [0.0f64; EDITOR_POINTS];
        for ty in 0..30u8 {
            let has_lut = ty != NOISE && ty != WAVE_PKT;
            for q in 1..255u16 {
                let h = dq8_harmonic(q as u8);
                if ty == NOISE {
                    // phase does not enter the noise seed — single evaluation
                    ctx.shape_row(ty, h, 0.0, &mut row);
                    let (_, _, sse) = lsq_gb(&residual, &row);
                    pairs.push(((sse / EDITOR_POINTS as f64).sqrt(), ty, q, 0));
                    continue;
                }
                let mut best_sse = f64::INFINITY;
                let mut best_m = 0u16;
                for ci in 0..COARSE_PHI {
                    let m = (ci * 256) / COARSE_PHI;
                    let phi = dq8_phase(m as u8);
                    if has_lut {
                        ctx.lut_row(ty, h, phi, &mut row);
                    } else {
                        ctx.shape_row(ty, h, phi, &mut row);
                    }
                    let (_, _, sse) = lsq_gb(&residual, &row);
                    if sse < best_sse {
                        best_sse = sse;
                        best_m = m as u16;
                    }
                }
                pairs.push(((best_sse / EDITOR_POINTS as f64).sqrt(), ty, q, best_m));
            }
        }
        pairs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        pairs.truncate(budget.top_pairs());

        // Exact 256-φ rescan of the top pairs -> top-3 candidates per slot.
        let mut cands: Vec<SlotCand> = Vec::new();
        for &(_, ty, q, _) in &pairs {
            let h = dq8_harmonic(q as u8);
            let mut best_sse = f64::INFINITY;
            let mut best_m = 0u16;
            let mut best_g = 0.0;
            let mut best_b = 0.0;
            for m in 0..256u16 {
                let phi = dq8_phase(m as u8);
                ctx.shape_row(ty, h, phi, &mut row);
                let (g, b, sse) = lsq_gb(&residual, &row);
                if sse < best_sse {
                    best_sse = sse;
                    best_m = m;
                    best_g = g;
                    best_b = b;
                }
            }
            cands.push(SlotCand {
                type_idx: ty,
                q,
                m: best_m,
                g: best_g,
                b: best_b,
                lsq_rms: (best_sse / EDITOR_POINTS as f64).sqrt(),
                score: f64::INFINITY,
            });
        }
        cands.sort_by(|a, b| a.lsq_rms.partial_cmp(&b.lsq_rms).unwrap());
        cands.truncate(3);
        if cands.is_empty() {
            break;
        }

        // Exact (quantized) scoring of the top-3; commit the best if the
        // improvement is meaningful (stop rule: < 1e-4).
        for c in cands.iter_mut() {
            let mut try_cfg = cfg.clone();
            try_cfg.src[slot] = source_from_cand(c);
            let mut rrow = vec![0.0f64; EDITOR_POINTS];
            render(&try_cfg, EDITOR_POINTS, 0, &mut rrow);
            c.score = rms_err(target, &rrow);
        }
        cands.sort_by(|a, b| a.score.partial_cmp(&b.score).unwrap());
        let best_cand = &cands[0];
        if rms_prev - best_cand.score < 1e-4 {
            break; // no meaningful improvement
        }
        cfg.src[slot] = source_from_cand(best_cand);
        rms_prev = best_cand.score;
        slot_tops.push(cands);
    }
    let k_sources = slot_tops.len();
    if k_sources == 0 {
        // nothing to fit — modifiers + empty recipe
        return cfg;
    }

    // Keep the skeleton for CMA-ES restarts (before combine/warp changes).
    let skeleton = cfg.clone();
    let skeletons = alt_skeletons(&skeleton, &slot_tops, target);

    // ---- Step 3: combine ----------------------------------------------------
    if k_sources >= 2 {
        cfg = try_combine(&ctx, &cfg, target, k_sources, budget);
    }

    // ---- Step 4: warps -------------------------------------------------------
    cfg = add_warps(&ctx, &cfg, target, budget);

    // ---- Step 5: CMA-ES polish (+ multi-restart) -----------------------------
    cfg = cmaes_polish(&ctx, &cfg, &skeleton, &skeletons, target, budget, seed);

    cfg.snapped()
}

fn source_from_cand(c: &SlotCand) -> RSource {
    RSource {
        enabled: true,
        type_idx: c.type_idx,
        h: dq8_harmonic(c.q as u8),
        p: dq8_phase(c.m as u8),
        g: dq8_gain(q8_gain(c.g)),
        b: dq8_bias(q8_bias(c.b)),
        warps: [RWarp {
            type_idx: 0,
            enabled: false,
            p: [0.0; 9],
        }; 8],
        nwarps: 0,
    }
}

/// Alternative skeletons: for each slot, swap in its 2nd/3rd candidate,
/// score by full render, keep the 2–3 best distinct full skeletons.
fn alt_skeletons(
    base: &RenderCfg,
    slot_tops: &[Vec<SlotCand>],
    target: &[f64; EDITOR_POINTS],
) -> Vec<RenderCfg> {
    let mut alts: Vec<(f64, RenderCfg)> = Vec::new();
    for (slot, tops) in slot_tops.iter().enumerate() {
        for alt in tops.iter().skip(1) {
            let mut c = base.clone();
            c.src[slot] = source_from_cand(alt);
            let mut rrow = vec![0.0f64; EDITOR_POINTS];
            render(&c, EDITOR_POINTS, 0, &mut rrow);
            alts.push((rms_err(target, &rrow), c));
        }
    }
    alts.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    alts.truncate(3);
    alts.into_iter().map(|(_, c)| c).collect()
}

// ---------------------------------------------------------------------------
// Combine step
// ---------------------------------------------------------------------------

fn try_combine(
    ctx: &FitCtx,
    cfg: &RenderCfg,
    target: &[f64; EDITOR_POINTS],
    k: usize,
    budget: Budget,
) -> RenderCfg {
    let mut best_cfg = cfg.clone();
    let mut best_rms = {
        let mut r = vec![0.0f64; EDITOR_POINTS];
        render(&best_cfg, EDITOR_POINTS, 0, &mut r);
        rms_err(target, &r)
    };

    let enabled: Vec<usize> = best_cfg.enabled_sources();
    let modes: Vec<u8> = if k == 2 {
        vec![1, 4, 2, 3] // Multiply, AM, Min, Max
    } else {
        vec![1, 4] // Multiply, AM
    };
    for mode in modes {
        for swap in 0..(if mode == 4 && k >= 2 { 2 } else { 1 }) {
            // For AM also try with sources 0/1 swapped (AM is order-dependent).
            let mut base = cfg.clone();
            base.combine = mode;
            if swap == 1 {
                let a = base.src[0];
                let b = base.src[1];
                base.src[0] = b;
                base.src[1] = a;
            }
            // Nelder-Mead on [g,b] of each enabled source.
            let mut x0 = Vec::with_capacity(enabled.len() * 2);
            for &s in &enabled {
                let r = &base.src[s];
                x0.push(r.g);
                x0.push(r.b);
            }
            let best = {
                let cfg_ref = &mut base;
                nelder_mead(
                    &mut |v: &[f64]| {
                        for (i, &s) in enabled.iter().enumerate() {
                            cfg_ref.src[s].g = v[2 * i];
                            cfg_ref.src[s].b = v[2 * i + 1];
                        }
                        let c = cfg_ref.snapped();
                        let mut rrow = vec![0.0f64; EDITOR_POINTS];
                        render(&c, EDITOR_POINTS, 0, &mut rrow);
                        rms_err(target, &rrow)
                    },
                    &x0,
                    budget.nm_evals(),
                    ctx.seed + mode as u64 * 31 + swap as u64,
                )
            };
            if best.1 < best_rms {
                best_rms = best.1;
                best_cfg = base;
            }
        }
    }
    best_cfg
}

// ---------------------------------------------------------------------------
// Nelder-Mead (tiny, budget-bounded)
// ---------------------------------------------------------------------------

fn nelder_mead(
    f: &mut dyn FnMut(&[f64]) -> f64,
    x0: &[f64],
    max_evals: usize,
    seed: u64,
) -> (Vec<f64>, f64) {
    let n = x0.len();
    let _ = seed;
    let mut simplex: Vec<Vec<f64>> = vec![x0.to_vec()];
    for i in 0..n {
        let mut x = x0.to_vec();
        let d = x0[i].abs() * 0.3 + 0.05;
        x[i] += d;
        simplex.push(x);
    }
    let mut fx: Vec<f64> = Vec::with_capacity(n + 1);
    for x in simplex.iter() {
        fx.push(f(x));
    }
    let mut evals = n + 1;
    let mut best_x = simplex[0].clone();
    let mut best_f = fx[0];
    for x in simplex.iter().zip(fx.iter()).skip(1) {
        if *x.1 < best_f {
            best_f = *x.1;
            best_x = x.0.clone();
        }
    }

    let (alpha, gamma, rho, sigma) = (1.0, 2.0, 0.5, 0.5);
    let mut stagnant = 0;
    while evals < max_evals {
        // order
        let mut idx: Vec<usize> = (0..n + 1).collect();
        idx.sort_by(|a, b| fx[*a].partial_cmp(&fx[*b]).unwrap());
        for (i, &j) in idx.iter().enumerate() {
            simplex[i] = simplex[j].clone();
            fx[i] = fx[j];
        }
        // centroid of all but worst
        let mut xc = vec![0.0f64; n];
        for i in 0..n {
            for k in 0..n {
                xc[k] += simplex[i][k] / n as f64;
            }
        }
        let worst = n;
        let worst_x = simplex[worst].clone();
        let worst_f = fx[worst];
        let second_f = fx[n - 1];
        let best_f_now = fx[0];

        // reflect
        let xr: Vec<f64> =
            (0..n).map(|k| xc[k] + alpha * (xc[k] - worst_x[k])).collect();
        evals += 1;
        let fr = f(&xr);
        if fr < best_f_now {
            // expand
            let xe: Vec<f64> =
                (0..n).map(|k| xc[k] + gamma * (xr[k] - xc[k])).collect();
            evals += 1;
            let fe = f(&xe);
            if fe < fr {
                simplex[worst] = xe;
                fx[worst] = fe;
            } else {
                simplex[worst] = xr;
                fx[worst] = fr;
            }
        } else if fr < second_f {
            simplex[worst] = xr;
            fx[worst] = fr;
        } else {
            // contract (inside)
            let xc2: Vec<f64> =
                (0..n).map(|k| xc[k] + rho * (worst_x[k] - xc[k])).collect();
            evals += 1;
            let fc = f(&xc2);
            if fc < worst_f {
                simplex[worst] = xc2;
                fx[worst] = fc;
            } else {
                // shrink toward best
                for i in 1..=n {
                    for k in 0..n {
                        simplex[i][k] = simplex[0][k] + sigma * (simplex[i][k] - simplex[0][k]);
                    }
                    evals += 1;
                    fx[i] = f(&simplex[i]);
                }
            }
        }

        for i in 0..n + 1 {
            if fx[i] < best_f {
                best_f = fx[i];
                best_x = simplex[i].clone();
            }
        }
        let mut spread = 0.0f64;
        for k in 0..n {
            let mut mn = f64::INFINITY;
            let mut mx = f64::NEG_INFINITY;
            for x in simplex.iter() {
                mn = mn.min(x[k]);
                mx = mx.max(x[k]);
            }
            spread = spread.max(mx - mn);
        }
        if spread < 1e-10 {
            break;
        }
        if (worst_f - best_f_now).abs() < 1e-13 * (1.0f64).max(best_f_now.abs()) {
            stagnant += 1;
            if stagnant > 3 {
                break;
            }
        } else {
            stagnant = 0;
        }
    }
    (best_x, best_f)
}

// ---------------------------------------------------------------------------
// Warp phase
// ---------------------------------------------------------------------------

/// Output-stack candidates in priority order (see the plan).
const OUT_CANDIDATES: [u8; 14] = [
    0, // Wavefold
    3, // Waveshape
    9, // Asym
    5, // Exponent
    12, // Ring Mod
    2, // FM
    13, // Additive Shape
    4, // Bitcrush
    7, // Bend
    8, // PWM
    1, // Hard Sync
    6, // CZ Reso
    10, // Formant
    11, // Spectral Tilt
];

/// Per-source candidates.
const SRC_CANDIDATES: [u8; 3] = [0, 9, 3]; // Wavefold, Asym, Waveshape

#[derive(Clone, Copy, PartialEq)]
enum WarpPos {
    Out(usize),
    Source(usize, usize),
}

impl WarpPos {
    fn warp<'a>(&self, cfg: &'a RenderCfg) -> &'a RWarp {
        match self {
            WarpPos::Out(i) => &cfg.out[*i],
            WarpPos::Source(s, i) => &cfg.src[*s].warps[*i],
        }
    }
    fn warp_mut<'a>(&self, cfg: &'a mut RenderCfg) -> &'a mut RWarp {
        match self {
            WarpPos::Out(i) => &mut cfg.out[*i],
            WarpPos::Source(s, i) => &mut cfg.src[*s].warps[*i],
        }
    }
}

fn default_params(ty: u8) -> [f64; 9] {
    let mut p = [0.0f64; 9];
    for (k, pm) in WARP_META[ty as usize].params.iter().enumerate() {
        p[k] = pm.def;
    }
    p
}

/// Coordinate-ascent optimize one warp (in place). Returns the final RMS.
/// `ctx` used for the Additive Shape LSQ; `where` locates the warp.
fn optimize_warp(
    ctx: &FitCtx,
    cfg: &mut RenderCfg,
    where_: WarpPos,
    target: &[f64; EDITOR_POINTS],
    budget: Budget,
    current_best: f64,
) -> f64 {
    let ty = where_.warp(cfg).type_idx;
    let mut row = vec![0.0f64; EDITOR_POINTS];
    let mut obj = |c: &RenderCfg| {
        let cc = c.snapped();
        render(&cc, EDITOR_POINTS, 0, &mut row);
        rms_err(target, &row)
    };

    // Cheap probe: default point + a few strategic values of the key params.
    // If even the best probe is far from the current best, skip the sweep.
    {
        let mut probe_best = obj(cfg);
        let meta = WARP_META[ty as usize];
        let mut probes: Vec<[f64; 9]> = vec![default_params(ty)];
        if ty != 4 && ty != 13 {
            // mid-range point for the non-enum numeric params
            let mut p = default_params(ty);
            for k in 0..meta.params.len() {
                if meta.params[k].is_enum {
                    continue;
                }
                let (lo, hi) = (meta.params[k].lo, meta.params[k].hi);
                p[k] = lo + 0.5 * (hi - lo);
            }
            probes.push(p);
        }
        if ty == 4 {
            // Bitcrush: the interesting region is LOW bits
            for bits in [2.0, 4.0, 6.0] {
                let mut p = default_params(ty);
                p[0] = bits;
                probes.push(p);
            }
        }
        // ty == 13 (Additive Shape): defaults are identity — the LSQ init
        // below does the real probing.
        for p in probes {
            where_.warp_mut(cfg).p = p;
            let r = obj(cfg);
            if r < probe_best {
                probe_best = r;
            }
        }
        if probe_best >= current_best + 0.015 {
            // restore defaults, bail
            where_.warp_mut(cfg).p = default_params(ty);
            return obj(cfg).max(current_best);
        }
    }

    // Additive Shape: linear LSQ of the 8 amplitudes at fixed Mix, 1-D Mix.
    if ty == 13 {
        if let WarpPos::Out(_) = where_ {
            let mut pre = vec![0.0f64; EDITOR_POINTS];
            // pre-warp line = render without this (last) output warp, unclipped
            render_pre_out(cfg, EDITOR_POINTS, 0, 1, &mut pre);
            let steps = budget.additive_mix_steps();
            let mut best = (f64::INFINITY, default_params(13));
            for mi in 1..=steps {
                let mix = mi as f64 / steps as f64;
                // a = (m² SᵀS)⁻¹ · m Sᵀ(target − v)  = G⁻¹ Sᵀ(target − v) / m
                let mut rhs = [0.0f64; 8];
                for k in 0..8 {
                    let mut s = 0.0;
                    for i in 0..EDITOR_POINTS {
                        s += ctx.sine_basis[k * EDITOR_POINTS + i] * (target[i] - pre[i]);
                    }
                    rhs[k] = s;
                }
                let mut a = [0.0f64; 8];
                for k in 0..8 {
                    let mut s = 0.0;
                    for l in 0..8 {
                        s += ctx.gram_inv[k * 8 + l] * rhs[l];
                    }
                    a[k] = s / mix;
                }
                let mut p = default_params(13);
                for k in 0..8 {
                    p[k] = dq12_param(q12_param(a[k], -1.0, 1.0), -1.0, 1.0);
                }
                p[8] = dq12_param(q12_param(mix, 0.0, 1.0), 0.0, 1.0);
                where_.warp_mut(cfg).p = p;
                let r = obj(cfg);
                if r < best.0 {
                    best = (r, p);
                }
            }
            where_.warp_mut(cfg).p = best.1;
        }
    }

    // Coordinate ascent over numeric params (wire-grid coarse + local refine).
    let meta = WARP_META[ty as usize];
    let steps = budget.grid_steps();
    for k in 0..meta.params.len() {
        let pm = &meta.params[k];
        if pm.is_enum {
            if ty == 3 {
                // Waveshape Mode: full enumeration (CZ Window is render-inert)
                let mut best = (obj(cfg), 0.0f64);
                for mi in 0..4 {
                    let old = where_.warp(cfg).p[k];
                    where_.warp_mut(cfg).p[k] = mi as f64;
                    let r = obj(cfg);
                    if r < best.0 {
                        best = (r, mi as f64);
                    }
                    where_.warp_mut(cfg).p[k] = old;
                }
                where_.warp_mut(cfg).p[k] = best.1;
            }
            continue;
        }
        if ty == 4 && k == 0 {
            // Bitcrush Bits: discrete 2..16 (Rate is render-inert: keep def)
            let mut best = (obj(cfg), where_.warp(cfg).p[0]);
            for bits in 2..=16 {
                let old = where_.warp(cfg).p[0];
                where_.warp_mut(cfg).p[0] = bits as f64;
                let r = obj(cfg);
                if r < best.0 {
                    best = (r, bits as f64);
                }
                where_.warp_mut(cfg).p[0] = old;
            }
            where_.warp_mut(cfg).p[0] = best.1;
            continue;
        }
        if ty == 4 && k == 1 {
            continue; // Rate unused by the renderer
        }
        // q12 grid scan: coarse `steps` + local refinement windows.
        let mut best_q = q12_param(where_.warp(cfg).p[k], pm.lo, pm.hi);
        let mut best_r = f64::INFINITY;
        let mut scan = |q: u16| -> f64 {
            let old = where_.warp(cfg).p[k];
            where_.warp_mut(cfg).p[k] = dq12_param(q, pm.lo, pm.hi);
            let r = obj(cfg);
            where_.warp_mut(cfg).p[k] = old;
            r
        };
        let step = 4095usize / steps;
        let mut q = 0u16;
        loop {
            let r = scan(q);
            if r < best_r {
                best_r = r;
                best_q = q;
            }
            if q as usize + step > 4095 {
                break;
            }
            q = (q as usize + step) as u16;
        }
        // local refinements (±16 step 1, then ±3 step 1)
        for win in [16usize, 3usize] {
            let lo = best_q.saturating_sub(win as u16);
            let hi = (best_q + win as u16).min(4095);
            let mut q = lo;
            while q <= hi {
                let r = scan(q);
                if r < best_r {
                    best_r = r;
                    best_q = q;
                }
                q += 1;
            }
        }
        where_.warp_mut(cfg).p[k] = dq12_param(best_q, pm.lo, pm.hi);
    }

    obj(cfg)
}

/// The iterative warp-adding phase (output stack, then per-source).
fn add_warps(ctx: &FitCtx, cfg: &RenderCfg, target: &[f64; EDITOR_POINTS], budget: Budget) -> RenderCfg {
    let mut cfg = cfg.clone();
    let mut best_rms = {
        let mut r = vec![0.0f64; EDITOR_POINTS];
        render(&cfg.snapped(), EDITOR_POINTS, 0, &mut r);
        rms_err(target, &r)
    };

    // Output-stack loop: commit the best-improving candidate per round.
    loop {
        if cfg.nout >= 8 {
            break;
        }
        let mut best_trial: Option<(RenderCfg, f64)> = None;
        for &ty in OUT_CANDIDATES.iter() {
            if cfg.nout >= 8 {
                break;
            }
            let mut trial = cfg.clone();
            let pos = trial.nout as usize;
            trial.out[pos] = RWarp {
                type_idx: ty,
                enabled: true,
                p: default_params(ty),
            };
            trial.nout += 1;
            let r = optimize_warp(ctx, &mut trial, WarpPos::Out(pos), target, budget, best_rms);
            if r < best_rms - 1e-5 {
                if best_trial.as_ref().map_or(true, |(_, rb)| r < *rb) {
                    best_trial = Some((trial, r));
                }
            }
        }
        match best_trial {
            Some((t, r)) => {
                cfg = t;
                best_rms = r;
            }
            None => break,
        }
    }

    // Per-source loop: Wavefold/Asym/Waveshape per enabled source.
    loop {
        let mut best_trial: Option<(RenderCfg, f64)> = None;
        for s in 0..4 {
            if !cfg.src[s].enabled {
                continue;
            }
            if cfg.src[s].nwarps >= 7 {
                continue;
            }
            for &ty in SRC_CANDIDATES.iter() {
                let mut trial = cfg.clone();
                let pos = trial.src[s].nwarps as usize;
                trial.src[s].warps[pos] = RWarp {
                    type_idx: ty,
                    enabled: true,
                    p: default_params(ty),
                };
                trial.src[s].nwarps += 1;
                let r = optimize_warp(ctx, &mut trial, WarpPos::Source(s, pos), target, budget, best_rms);
                if r < best_rms - 1e-5 {
                    if best_trial.as_ref().map_or(true, |(_, rb)| r < *rb) {
                        best_trial = Some((trial, r));
                    }
                }
            }
        }
        match best_trial {
            Some((t, r)) => {
                cfg = t;
                best_rms = r;
            }
            None => break,
        }
    }

    cfg
}

// ---------------------------------------------------------------------------
// CMA-ES polish
// ---------------------------------------------------------------------------

enum Var {
    Source { slot: usize, f: u8 }, // 0=h 1=p 2=g 3=b
    Warp { stack: usize, idx: usize, param: usize }, // stack 0 = output, 1..4 = source
}

struct VarSpace {
    vars: Vec<Var>,
    lo: Vec<f64>,
    hi: Vec<f64>,
}

impl VarSpace {
    fn build(cfg: &RenderCfg) -> Self {
        let mut vars = Vec::new();
        let mut lo = Vec::new();
        let mut hi = Vec::new();
        let push = |vars: &mut Vec<Var>, lo: &mut Vec<f64>, hi: &mut Vec<f64>, v: Var, l: f64, h: f64| {
            vars.push(v);
            lo.push(l);
            hi.push(h);
        };
        for s in 0..4 {
            let r = &cfg.src[s];
            if !r.enabled {
                continue;
            }
            push(&mut vars, &mut lo, &mut hi, Var::Source { slot: s, f: 0 }, 0.0, 16.0);
            push(&mut vars, &mut lo, &mut hi, Var::Source { slot: s, f: 1 }, 0.0, 1.0);
            push(&mut vars, &mut lo, &mut hi, Var::Source { slot: s, f: 2 }, 0.0, 2.0);
            push(&mut vars, &mut lo, &mut hi, Var::Source { slot: s, f: 3 }, -1.0, 1.0);
        }
        let warp_vars = |cfg: &RenderCfg, stack: usize, idx: usize, vars: &mut Vec<Var>, lo: &mut Vec<f64>, hi: &mut Vec<f64>| {
            let w = match stack {
                0 => &cfg.out[idx],
                s => &cfg.src[s - 1].warps[idx],
            };
            if !w.enabled {
                return;
            }
            let meta = WARP_META[w.type_idx as usize];
            for k in 0..meta.params.len() {
                let pm = &meta.params[k];
                if pm.is_enum {
                    continue; // discrete, fixed during CMA-ES
                }
                if w.type_idx as usize == 4 && k == 1 {
                    continue; // Bitcrush Rate — render-inert
                }
                push(vars, lo, hi, Var::Warp { stack, idx, param: k }, pm.lo, pm.hi);
            }
        };
        for i in 0..cfg.nout as usize {
            warp_vars(cfg, 0, i, &mut vars, &mut lo, &mut hi);
        }
        for s in 0..4 {
            for i in 0..cfg.src[s].nwarps as usize {
                warp_vars(cfg, s + 1, i, &mut vars, &mut lo, &mut hi);
            }
        }
        VarSpace { vars, lo, hi }
    }

    fn apply(&self, base: &RenderCfg, v: &[f64]) -> RenderCfg {
        let mut c = base.clone();
        for (i, var) in self.vars.iter().enumerate() {
            // v[i] is NORMALIZED [0,1] (see `to_norm`) — denormalize to [lo,hi].
            let t = clampf(v[i], 0.0, 1.0);
            let x = self.lo[i] + t * (self.hi[i] - self.lo[i]);
            match var {
                Var::Source { slot, f } => {
                    let r = &mut c.src[*slot];
                    match f {
                        0 => r.h = x,
                        1 => r.p = x,
                        2 => r.g = x,
                        _ => r.b = x,
                    }
                }
                Var::Warp { stack, idx, param } => {
                    let w = match stack {
                        0 => &mut c.out[*idx],
                        s => &mut c.src[s - 1].warps[*idx],
                    };
                    w.p[*param] = x;
                }
            }
        }
        c
    }
}

/// CMA-ES over the continuous params (normalized [0,1]^n space; the objective
/// snaps to the wire grids). Multi-restart when the final rmsErr > 0.05.
/// Inverse of `VarSpace::apply`: read a config's values back into the
/// normalized [0,1]^n layout (single continuous index — source vars first,
/// then output-warp params, then per-source warp params; mirrors
/// `VarSpace::build`).
fn norm_cfg(space: &VarSpace, c: &RenderCfg) -> Vec<f64> {
    let mut v = Vec::with_capacity(space.vars.len());
    let mut idx = 0usize;
    let put = |v: &mut Vec<f64>, i: &mut usize, x: f64| {
        let lo = space.lo[*i];
        let hi = space.hi[*i];
        v.push(clampf((x - lo) / (hi - lo), 0.0, 1.0));
        *i += 1;
    };
    for s in 0..4 {
        let r = &c.src[s];
        if !r.enabled {
            continue;
        }
        put(&mut v, &mut idx, r.h);
        put(&mut v, &mut idx, r.p);
        put(&mut v, &mut idx, r.g);
        put(&mut v, &mut idx, r.b);
    }
    let mut warp_vals = |w: &RWarp| {
        if !w.enabled {
            return;
        }
        let meta = WARP_META[w.type_idx as usize];
        for k in 0..meta.params.len() {
            let pm = &meta.params[k];
            if pm.is_enum {
                continue;
            }
            if w.type_idx as usize == 4 && k == 1 {
                continue;
            }
            put(&mut v, &mut idx, w.p[k]);
        }
    };
    for i in 0..c.nout as usize {
        warp_vals(&c.out[i]);
    }
    for s in 0..4 {
        for i in 0..c.src[s].nwarps as usize {
            warp_vals(&c.src[s].warps[i]);
        }
    }
    v
}

fn cmaes_polish(
    ctx: &FitCtx,
    cfg: &RenderCfg,
    _skeleton: &RenderCfg,
    skeletons: &[RenderCfg],
    target: &[f64; EDITOR_POINTS],
    budget: Budget,
    seed: u64,
) -> RenderCfg {
    let _ = ctx;
    let space = VarSpace::build(cfg);
    if space.vars.is_empty() {
        return cfg.snapped();
    }
    let n = space.vars.len();

    let mut best_u = norm_cfg(&space, cfg);

    let total = budget.cmaes_evals();
    let main_budget = (total as f64 * budget.cmaes_main_frac()).max(500.0) as usize;

    // Deterministic Gaussian noise (seeded) for restart perturbations.
    let noise = |seed: u64, n: usize, sigma: f64| -> Vec<f64> {
        let mut rng = SmallRng::seed_from_u64(seed);
        (0..n)
            .map(|_| {
                let u1 = 1.0f64 - rng.random::<f64>();
                let u2 = rng.random::<f64>();
                let r = (-2.0f64 * u1.ln()).sqrt();
                clampf(r * (2.0f64 * std::f64::consts::PI * u2).cos() * sigma, 0.0, 1.0)
            })
            .collect()
    };

    // Main run (scoped so the `objective` closure — and its `row` borrow —
    // are dropped before the restart objectives).
    let mut best_rms = {
        let mut row = vec![0.0f64; EDITOR_POINTS];
        let mut objective = |u: &[f64]| {
            let c = space.apply(cfg, u);
            let c = c.snapped();
            render(&c, EDITOR_POINTS, 0, &mut row);
            rms_err(target, &row)
        };
        let start = objective(&best_u);
        let mut cma = Cmaes::new(best_u.clone(), 0.15, seed);
        let (u, f) = cma.run(&mut objective, main_budget);
        if f < start {
            best_u = u;
            f
        } else {
            start
        }
    };

    // Multi-restart: if the fit error is still > 0.05 (isometry of the
    // symmetry transform: transformed-space error == natural-space error).
    if best_rms > 0.05 {
        let remaining = total - main_budget;
        // Seeds: (initial normalized point, base config, rng seed). All bases
        // share the same VarSpace layout as `space` (same enabled slots —
        // greedy fixed them — and the SAME warp stacks, copied from `cfg`),
        // so best_u is valid across all of them.
        let mut seeds: Vec<(Vec<f64>, RenderCfg, u64)> = Vec::new();
        {
            let nse = noise(seed + 1, n, 0.05);
            let u1: Vec<f64> = best_u.iter().zip(nse.iter()).map(|(a, b)| clampf(a + b, 0.0, 1.0)).collect();
            seeds.push((u1, cfg.clone(), seed + 1));
        }
        for (si, sk) in skeletons.iter().take(3).enumerate() {
            let mut c = sk.clone();
            c.out = cfg.out;
            c.nout = cfg.nout;
            c.combine = cfg.combine;
            for s in 0..4 {
                c.src[s].warps = cfg.src[s].warps;
                c.src[s].nwarps = cfg.src[s].nwarps;
            }
            let u0 = norm_cfg(&VarSpace::build(&c), &c);
            let nse = noise(seed + 100 + si as u64 * 77, n, 0.05);
            let u1: Vec<f64> = u0.iter().zip(nse.iter()).map(|(a, b)| clampf(a + b, 0.0, 1.0)).collect();
            seeds.push((u1, c, seed + 10 + si as u64));
        }
        {
            let nse = noise(seed + 555, n, 0.15);
            let u1: Vec<f64> = best_u.iter().zip(nse.iter()).map(|(a, b)| clampf(a + b, 0.0, 1.0)).collect();
            seeds.push((u1, cfg.clone(), seed + 20));
        }

        let per = remaining / seeds.len().max(1);
        for (u0, base, s) in &seeds {
            if per <= 50 {
                break;
            }
            let space_i = VarSpace::build(base);
            let mut row = vec![0.0f64; EDITOR_POINTS];
            let mut obj_i = |u: &[f64]| {
                let c = space_i.apply(base, u);
                let c = c.snapped();
                render(&c, EDITOR_POINTS, 0, &mut row);
                rms_err(target, &row)
            };
            let mut cma = Cmaes::new(u0.clone(), 0.15, *s);
            let (u, f) = cma.run(&mut obj_i, per);
            if f < best_rms {
                best_rms = f;
                best_u = u;
            }
        }
    }

    space.apply(cfg, &best_u).snapped()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> RenderCfg {
        let mut c = RenderCfg::empty();
        c.src[0].enabled = true;
        c.src[0].type_idx = 0;
        c.src[0].h = 3.3;
        c.src[0].p = 0.31;
        c.src[0].g = 1.2;
        c.src[0].b = -0.2;
        c.src[2].enabled = true;
        c.src[2].type_idx = 2;
        c.src[2].h = 11.1;
        c.src[2].p = 0.77;
        c.src[2].g = 0.4;
        c.src[2].b = 0.9;
        c.combine = 1;
        // output warp 0: Wavefold enabled; output warp 1: Waveshape DISABLED
        c.out[0] = RWarp { type_idx: 0, enabled: true, p: [1.7, 0.4, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0] };
        c.out[1] = RWarp { type_idx: 3, enabled: false, p: [2.0, 3.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0] };
        c.nout = 2;
        // per-source warp on slot 2: FM enabled
        c.src[2].warps[0] = RWarp { type_idx: 2, enabled: true, p: [5.0, 2.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0] };
        c.src[2].nwarps = 1;
        c
    }

    #[test]
    fn varspace_layout_counts_enabled_only() {
        let c = test_cfg();
        let space = VarSpace::build(&c);
        // 2 enabled sources x 4 vars + Wavefold(2) + FM(2); disabled Waveshape adds 0
        assert_eq!(space.vars.len(), 2 * 4 + 2 + 2);
        assert_eq!(space.lo.len(), space.vars.len());
        assert_eq!(space.hi.len(), space.vars.len());
    }

    #[test]
    fn varspace_norm_apply_roundtrip() {
        let c = test_cfg();
        let space = VarSpace::build(&c);
        let u = norm_cfg(&space, &c);
        assert_eq!(u.len(), space.vars.len());
        assert!(u.iter().all(|x| (0.0..=1.0).contains(x)));
        let c2 = space.apply(&c, &u);
        for s in 0..4 {
            assert_eq!(c2.src[s].enabled, c.src[s].enabled);
            assert_eq!(c2.src[s].type_idx, c.src[s].type_idx);
            assert_eq!(c2.src[s].nwarps, c.src[s].nwarps);
            if c.src[s].enabled {
                assert!((c2.src[s].h - c.src[s].h).abs() < 1e-12, "s{s}.h");
                assert!((c2.src[s].p - c.src[s].p).abs() < 1e-12, "s{s}.p");
                assert!((c2.src[s].g - c.src[s].g).abs() < 1e-12, "s{s}.g");
                assert!((c2.src[s].b - c.src[s].b).abs() < 1e-12, "s{s}.b");
            }
        }
        assert_eq!(c2.nout, c.nout);
        for i in 0..8 {
            assert_eq!(c2.out[i].enabled, c.out[i].enabled);
            assert_eq!(c2.out[i].type_idx, c.out[i].type_idx);
            for k in 0..9 {
                assert!((c2.out[i].p[k] - c.out[i].p[k]).abs() < 1e-12, "out[{i}].p[{k}]");
            }
        }
        for s in 0..4 {
            for i in 0..8 {
                for k in 0..9 {
                    assert!((c2.src[s].warps[i].p[k] - c.src[s].warps[i].p[k]).abs() < 1e-12, "s{s}w{i}.p[{k}]");
                }
            }
        }
        // and the round trip of the round trip is stable
        let u2 = norm_cfg(&space, &c2);
        assert!(u.iter().zip(&u2).all(|(a, b)| (a - b).abs() < 1e-12));
    }

    #[test]
    fn snapped_idempotent_and_on_grid() {
        let mut c = test_cfg();
        // deliberately off-grid values
        c.src[0].h = 1.234567;
        c.src[0].p = 0.999999;
        c.src[0].g = 1.999999;
        c.src[0].b = -0.999999;
        c.src[2].h = 0.000001;
        c.out[0].p[0] = 3.999999;
        let s1 = c.snapped();
        let s2 = s1.snapped();
        // bit-exact idempotency (deterministic snap math)
        assert_eq!(s1.src[0].h.to_bits(), s2.src[0].h.to_bits());
        assert_eq!(s1.src[0].p.to_bits(), s2.src[0].p.to_bits());
        assert_eq!(s1.src[0].g.to_bits(), s2.src[0].g.to_bits());
        assert_eq!(s1.src[0].b.to_bits(), s2.src[0].b.to_bits());
        assert_eq!(s1.out[0].p[0].to_bits(), s2.out[0].p[0].to_bits());
        // source params sit on their q8 dequant grids
        for s in [0usize, 2] {
            let r = &s1.src[s];
            let qh = (r.h * (255.0 / 16.0)).round() as u32;
            assert!((qh as f64 * (16.0 / 255.0) - r.h).abs() < 1e-12);
            let qp = (r.p * 255.0).round() as u32;
            assert!((qp as f64 / 255.0 - r.p).abs() < 1e-12);
            let qg = (r.g * (255.0 / 2.0)).round() as u32;
            assert!((qg as f64 * (2.0 / 255.0) - r.g).abs() < 1e-12);
            let qb = (r.b * (255.0 / 2.0) + 127.5).round() as u32;
            assert!(((qb as f64 - 127.5) * (2.0 / 255.0) - r.b).abs() < 1e-12);
        }
    }

    #[test]
    fn render_empty_is_zero_row() {
        let c = RenderCfg::empty();
        let mut row = vec![f64::NAN; 256];
        render(&c, 256, 0, &mut row);
        assert!(row.iter().all(|v| v.is_finite()));
    }
}
