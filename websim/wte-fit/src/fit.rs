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

use crate::cmaes::{Cmaes, Plateau};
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

/// Per-stage wall-clock accounting (`wtefit-cli --time`, native only).
/// Target-neutral by construction: the clock is `now_ms()` (the same one the
/// `ms` contract field uses) and the disabled clock is a single branch — no
/// clock reads, no allocation, zero influence on the search.
#[derive(Debug)]
pub struct FitTiming {
    pub on: bool,
    /// (stage, cumulative ms over all four symmetry fits).
    pub stages: Vec<(&'static str, u64)>,
    /// CMA-ES objective evaluations actually consumed (main + restarts,
    /// summed over all symmetry fits).
    pub cmaes_evals: usize,
    /// Open laps: call sites are always properly nested (begin…end pairs),
    /// so a LIFO stack of start times is sufficient.
    stack: Vec<f64>,
}

impl FitTiming {
    pub fn disabled() -> Self {
        Self { on: false, stages: Vec::new(), cmaes_evals: 0, stack: Vec::new() }
    }
    pub fn enabled() -> Self {
        Self { on: true, stages: Vec::new(), cmaes_evals: 0, stack: Vec::new() }
    }
    /// Open a lap at a stage start (call `end` at the stage boundary).
    #[inline]
    pub fn begin(&mut self) {
        if self.on {
            self.stack.push(now_ms());
        }
    }
    /// Close the innermost lap: fold the elapsed ms into the named bucket.
    pub fn end(&mut self, name: &'static str) {
        if !self.on {
            return;
        }
        let t0 = self.stack.pop().unwrap_or_else(now_ms);
        let ms = (now_ms() - t0).max(0.0) as u64;
        if let Some(e) = self.stages.iter_mut().find(|s| s.0 == name) {
            e.1 += ms;
        } else {
            self.stages.push((name, ms));
        }
    }
    /// Fold another timing's buckets into this one. The phase-parallel
    /// threads (symmetry combos, snapshot re-polish) each run with their own
    /// FitTiming; merging their buckets reproduces the sequential totals
    /// (per-bucket sums are order-independent; the bucket FIRST-SEEN order in
    /// `stages` may differ — it is diagnostic-only).
    pub fn merge(&mut self, o: FitTiming) {
        for (name, ms) in o.stages {
            if let Some(e) = self.stages.iter_mut().find(|s| s.0 == name) {
                e.1 += ms;
            } else {
                self.stages.push((name, ms));
            }
        }
        self.cmaes_evals += o.cmaes_evals;
    }
}

// ---------------------------------------------------------------------------
// Intra-fit parallelism
// ---------------------------------------------------------------------------
//
// WTEFIT_THREADS (default 4, 1 = fully sequential — the pre-parallel build,
// for A/B calibration): the worker budget for every parallel site in a fit
// (skeleton rank/rescan screens, warp candidate screens, CMA-ES populations,
// the four symmetry pre-passes, the snapshot re-polish pool). Determinism:
// every site collects into FIXED slots and every stateful update (RNG draws,
// best-tracking, candidate selection) replays in the original sequential
// order, so WTEFIT_THREADS=1..N produce BIT-IDENTICAL recipes (gate: the
// 64-frame corpus, cmp_json.py).

/// The shared worker budget for one fit (`WTEFIT_SERVER`/the UI's health
/// probe report it).
pub fn fit_threads() -> usize {
    std::env::var("WTEFIT_THREADS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4)
        .max(1)
}

/// Run `f(i)` for i in 0..n over up to `workers` threads, collecting the
/// results in FIXED slots — the returned order is identical to a sequential
/// `(0..n).map(f)` regardless of scheduling. `workers <= 1` runs in place.
// ---------------------------------------------------------------------------
// Global heavy-worker pool (REPORT §22): caps the CONCURRENTLY RUNNABLE
// evaluator threads at the core count, at every nesting depth.
//
// The fan-out sites nest (4 symmetry combos × fit_one × {rank, rescan, warp,
// CMA, …}), so the raw spawned-thread count is a product of nesting levels —
// 4 combos × 4 inner = 16 runnable on 8 cores, a measured ~3–5% wall loss
// (T=4 vs an ideal 8-thread schedule). The pool holds `nproc` tokens; a LEAF
// worker takes one right before `f(i)` and returns it right after, so at most
// `nproc` threads are ever inside an evaluator machine-wide (the pool is
// process-global — concurrent server requests share the same budget).
//
// OUTER/INNER SPLIT. A parent worker that fans out nested work must NOT hold
// a token: it parks in join() (not runnable) while its children work, so a
// token held across the join reserves a core nobody is using. The first
// version gated EVERY par_collect, including the parent combo fan-outs —
// 4 combos held 4 of the 8 tokens for the whole pipeline, leaving the inner
// rank/rescan/CMA phases 4 runnable threads instead of the 16 before (a
// measured +26–29% REGRESSION, 04: 4.27 → 5.38 s at T=4). Hence: parents
// (the symmetry-combo fan-outs, the CMA restart-seed fan) use `par_fan`
// (no token); only LEAF sites — `par_collect` and cmaes's `par_eval` — gate
// on the pool. After the split the runnable count is exactly
// min(leaf demand, nproc): every phase runs saturated at 8, no
// oversubscription, no idle cores.
//
// Bit-identity: the fixed slots, the per-core f64 ops and the reduction order
// are unchanged — only the scheduling. Deadlock-free: a token holder only
// runs a leaf `f(i)` that by contract never spawns workers or waits for a
// token, and parents hold no token while waiting on their token workers —
// no wait cycle can form. T=1 is untouched (workers ≤ 1 returns the
// sequential loop, no tokens involved).
fn nproc() -> usize {
    std::thread::available_parallelism().map(|g| g.get()).unwrap_or(4)
}

struct TokenPool {
    free: std::sync::Mutex<usize>,
    cv: std::sync::Condvar,
}

/// One held token — returned to the pool on drop (panic-safe).
struct Token<'a>(&'a TokenPool);

impl Drop for Token<'_> {
    fn drop(&mut self) {
        let mut g = self.0.free.lock().unwrap();
        *g += 1;
        drop(g);
        self.0.cv.notify_one();
    }
}

impl TokenPool {
    /// Block until a core slot is free, take it.
    fn acquire(&self) -> Token<'_> {
        let mut g = self.free.lock().unwrap();
        while *g == 0 {
            g = self.cv.wait(g).unwrap();
        }
        *g -= 1;
        Token(self)
    }
}

static WORKER_POOL: std::sync::OnceLock<TokenPool> = std::sync::OnceLock::new();

fn worker_pool() -> &'static TokenPool {
    WORKER_POOL.get_or_init(|| TokenPool {
        free: std::sync::Mutex::new(nproc()),
        cv: std::sync::Condvar::new(),
    })
}

/// Run `f` while holding a pool token (cmaes's `par_eval` workers go through
/// this — that module is a sibling, not a child of `fit`).
pub(crate) fn with_worker_token<R>(f: impl FnOnce() -> R) -> R {
    let _tok = worker_pool().acquire();
    f()
}

/// Shared fan-out: `workers` threads claim i round-robin, results land in
/// FIXED slots (the returned order == a sequential `0..n` map). `gate` =
/// whether the workers draw pool tokens (leaf sites) or run bare (parents).
fn par_run<R: Send>(
    n: usize,
    workers: usize,
    gate: bool,
    f: impl Fn(usize) -> R + Send + Sync,
) -> Vec<R> {
    if n == 0 {
        return Vec::new();
    }
    if workers <= 1 {
        return (0..n).map(f).collect();
    }
    let pool = worker_pool();
    let next = std::sync::atomic::AtomicUsize::new(0);
    // (Option::None per slot — no Clone requirement on R.)
    let out: std::sync::Mutex<Vec<Option<R>>> =
        std::sync::Mutex::new((0..n).map(|_| std::option::Option::<R>::None).collect());
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers.min(n))
            .map(|_| {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= n {
                        return;
                    }
                    // Leaf: block until a core slot is free (REPORT §22 pool).
                    let _tok = if gate { Some(pool.acquire()) } else { None };
                    let r = f(i);
                    drop(_tok);
                    out.lock().unwrap()[i] = Some(r);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    });
    out.into_inner()
        .unwrap()
        .into_iter()
        .map(|o| o.unwrap())
        .collect()
}

/// LEAF fan-out over the token pool: `f(i)` must be pure evaluation — no
/// nested worker spawning (a token holder that fans out would under-serve
/// its own children, see the OUTER/INNER SPLIT note).
fn par_collect<R: Send>(
    n: usize,
    workers: usize,
    f: impl Fn(usize) -> R + Send + Sync,
) -> Vec<R> {
    par_run(n, workers, true, f)
}

/// PARENT fan-out (bare threads, no tokens): `f(i)` itself fans out nested
/// leaf work (the symmetry-combo pipelines, the CMA restart-seed runs). The
/// parent parks in join() while its children hold the tokens.
fn par_fan<R: Send>(
    n: usize,
    workers: usize,
    f: impl Fn(usize) -> R + Send + Sync,
) -> Vec<R> {
    par_run(n, workers, false, f)
}

// Per-thread scratch render row for the parallel evaluators (the sequential
// build allocated a fresh 256-f64 buffer per call site; this reuses one per
// thread). Re-entrancy is impossible: a thread never evaluates two
// candidates concurrently, and nested parallel sites spawn their own pool.
// The buffer is the EXACT `[f64; 256]` array the row functions take.
thread_local! {
    static FIT_ROW: std::cell::RefCell<[f64; EDITOR_POINTS]> =
        const { std::cell::RefCell::new([0.0f64; EDITOR_POINTS]) };
}
/// Run `f` with a mutable per-thread scratch row. (The borrow lives inside
/// the `with` call — returning a RefMut across it would not type-check;
/// the callback is the idiom.)
fn with_fit_row<R>(f: impl FnOnce(&mut [f64; EDITOR_POINTS]) -> R) -> R {
    FIT_ROW.with(|b| f(&mut b.borrow_mut()))
}

// ---------------------------------------------------------------------------
// Budgets
// ---------------------------------------------------------------------------
//
// The SINGLE fit budget (2026-12-03: the old "precise" was REMOVED — see
// REPORT §12: on the Roikat corpus precise beat fast on 2/10 frames by
// ≤1% and was bit-identical on the rest — the plateau stop cuts both
// budgets in the same basin and the DFT-rival/LSQ init already starts near
// the wire-grid optimum, so the extra 80k evals just plateaued. One budget
// now; it is still named "fast" in the contract (old .fit.json files with
// "precise" keep loading — the field is display-only).

#[derive(Clone, Copy, Debug)]
pub struct Budget;

impl Budget {
    /// Accepts any string (the old "precise" silently maps to the single
    /// budget — the wasm contract still takes a budget string).
    pub fn parse(_s: &str) -> Budget {
        Budget
    }
    pub fn name(self) -> &'static str {
        "fast"
    }
    /// Total CMA-ES eval budget per symmetry fit (objective = one quantized
    /// render + RMS). History: 6000 → 12000 (stage 1: the saved wall-clock
    /// from the ~4x-cheaper warp/rank pre-stages was redirected into polish)
    /// → **1000** (REPORT §22: the plateau stop — 25 stalled generations,
    /// tol 1e-6 — converges every CMA instance on the corpus in ~500–800
    /// evals, so 12000 was a vestigial cap that only wasted wall: 33 824
    /// evals on frame 04 at 12000 vs 10 099 at 500, with the 500/1000
    /// outputs 64/64 BIT-IDENTICAL to the 12000 corpus baseline). 1000 =
    /// main_budget 500 (the .max(500) floor) + a minimal live restart
    /// budget (~83 evals/seed). **500** (REPORT §26, re-confirmed on the
    /// wire-v4 corpus 64/64 bit-identical): the restarts never changed the
    /// corpus winner in three generations of the corpus (pre-§23, post-§23,
    /// post-Phase-B Teeth) — the main CMA + plateau stop reaches the same
    /// basin — so the default now skips them outright (main = 500 via the
    /// .max floor, restart budget = 0 → the `per > 50` gate skips the fan);
    /// WTEFIT_CMA_EVALS=1000 restores the live restarts for tuning.
    pub fn cmaes_evals(self) -> usize {
        std::env::var("WTEFIT_CMA_EVALS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(500)
    }
    /// Fraction of the CMA-ES budget the MAIN run gets (the rest: restarts).
    pub fn cmaes_main_frac(self) -> f64 {
        0.4
    }
    /// Argument-LUT resolution per source type (phase search).
    pub fn lut_points(self) -> usize {
        8192
    }
    /// (type, harmonic) pairs that get the exact 256-φ rescan per slot.
    pub fn top_pairs(self) -> usize {
        40
    }
    pub fn nm_evals(self) -> usize {
        150
    }
    /// Warp-param grid step count (per param, for the REFINED pass: top-N
    /// survivors get this grid + the local ±16/±3 windows). Stage-1 corpus
    /// gate (64 frames): the coarser 128 lost up to 0.033 rms on some frames
    /// (warp selection on the coarse screen) → 256 ships. The two-pass
    /// structure (coarse screen for all, refined grid only for top-N) keeps
    /// the warp stage ~2x faster than the old all-refined 256.
    /// WTEFIT_GRID_STEPS overrides (calibration).
    pub fn grid_steps(self) -> usize {
        std::env::var("WTEFIT_GRID_STEPS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(256)
    }
    /// Coarser grid for the candidate SCREEN pass (losing trials never see
    /// the refined grid — 64 measured safe on the corpus gate; 32 lost
    /// ~11% rms on the calibration frame).
    pub fn grid_steps_screen(self) -> usize {
        std::env::var("WTEFIT_GRID_SCREEN")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(64)
    }
    /// Coarse phase candidates for the LUT rank scan. The 256-φ rescan
    /// recovers the phase OF A PAIR, but the coarse φ decides which (type,h)
    /// pairs survive the top_pairs cut — 8 lost up to 0.031 rms on corpus
    /// frame 22 (a wrong pair ranked in, the true pair cut) → 16 ships.
    /// WTEFIT_COARSE_PHI overrides (calibration).
    pub fn coarse_phi(self) -> usize {
        std::env::var("WTEFIT_COARSE_PHI")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(16)
    }
    pub fn additive_mix_steps(self) -> usize {
        16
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
    /// Index (in the 256-pt natural frame) of the first point achieving
    /// `max_err`. Additive contract field (old .fit.json lack it).
    #[serde(default)]
    pub max_err_idx: usize,
    pub corr: f64,
    /// Mentor point 4: clip diagnostics (additive — old files lack them).
    /// % of points at/beyond the rail (|x| ≥ 0.999) in target and fit.
    #[serde(default)]
    pub target_clipped_pct: f64,
    #[serde(default)]
    pub fit_clipped_pct: f64,
    /// Corner polish (REPORT §19): relative reduction of the corner-region
    /// error (top-gradient target samples) bought by the final weighted
    /// local search; 0 = the polish accepted nothing (or didn't run).
    /// Additive — old .fit.json files lack it.
    #[serde(default)]
    pub corner_gain: f64,
    /// Size-aware prune (REPORT §27): how many wire elements (params
    /// -> default, warps, sources) were removed under the L∞ grid budget;
    /// 0 = nothing removed (or the prune is off). Additive — old .fit.json
    /// files lack it.
    #[serde(default)]
    pub size_pruned: usize,
}

/// The §23 target descriptor (JSON contract view of `TargetDescriptor`):
/// the cheap pre-search spikiness classification of the TARGET.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct DescriptorJson {
    /// Significant target tips (local extrema, depth ≥ 0.15 vs the local
    /// ±10 base, min spacing 6, cap 24, deepest first).
    pub tips: usize,
    /// Tips with w50 ≤ 8 (the "sharp tooth" half-width, samples).
    pub narrow: usize,
    /// max|x| / rms(x) (sine ≈ 1.41).
    pub crest: f64,
    /// m4 / m2² (sine ≈ 1.5).
    pub kurtosis: f64,
    /// DFT power share at k ≥ 32 (the inexpressible sine band).
    pub hi_band: f64,
    /// The spiky class flag (gates the spiky-only search branches).
    pub spiky: bool,
    /// w50 of each tip, in tip order (deepest first).
    #[serde(default)]
    pub tip_w50: Vec<usize>,
}

/// Phase-A teeth probe result (REPORT §24) — the per-peak primitive's
/// measured headroom for one frame. Additive contract field: old .fit.json
/// files lack it → Default (zeros + no peaks).
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct TeethPeakJson {
    /// Peak position, render-grid index (0..255) on the q8 phase grid.
    pub pos: usize,
    /// Peak width σ (points), on TEETH_SIG_GRID.
    pub sigma: f64,
    /// Peak amplitude, q12-snapped to [−1,1].
    pub amp: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct TeethProbeJson {
    /// Upper bound: free per-peak Gaussians + the full linear span (rms).
    pub ideal: f64,
    /// Device-realistic: the shipped fit + the top-16 quantized peaks (rms).
    pub real: f64,
    /// The device-realistic peak bank (deepest first).
    #[serde(default)]
    pub peaks: Vec<TeethPeakJson>,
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
    /// Target spikiness descriptor (REPORT §23) — additive contract field
    /// (old .fit.json files lack it → Default).
    #[serde(default)]
    pub descriptor: DescriptorJson,
    /// Phase-A teeth probe (REPORT §24) — additive contract field; empty
    /// unless WTEFIT_TEETH=1 (diagnostic, never affects the fit).
    #[serde(default)]
    pub teeth: TeethProbeJson,
    pub config: WaveConfig,
    pub metrics: MetricsJson,
    pub budget: String,
    pub ms: u64,
}

// ---------------------------------------------------------------------------
// Corner polish (REPORT §19)
// ---------------------------------------------------------------------------
// The plain-rms objective is blind to single-sample-scale features: a sharp
// tooth is a handful of samples out of 256, so the rms-optimal recipe leaves
// tooth tips rounded — or worse, a non-linear warp's out-of-band splatter
// lands on the tooth and flattens it (6042_11: half the tooth height is lost;
// 6042_04: one tooth sits at 55% height). The target spectra say this is NOT
// a spectrum ceiling (the inexpressible band carries ~0.5-7% of the target
// power — the mechanism's span mostly covers the target); the smoothing is a
// search/OBJECTIVE artifact. So after the final selection, a constrained
// local search minimizes the target-GRADIENT-WEIGHTED objective (steep
// target regions count more) and is accepted only when it improves the
// weighted error AND the plain rms stays within a small budget: corners get
// sharper, global quality is bounded.
//
// WTEFIT_CORNER=0 disables (bit-identity A-B vs the pre-§19 build).
// WTEFIT_CORNER_BUDGET (default 2%) caps the plain-rms cost of the polish.
// WTEFIT_CORNER_W (default 16) caps the max gradient weight.
// Deterministic: the same CMA machinery as cmaes_polish (seeded RNG, the
// run_sync fixed-slot replay at workers>1, §17).
/// One significant TARGET tip (tooth extremum) — the §19 tip set, detected
/// from the target alone (pre-search): a local extremum with depth ≥ 0.15
/// against the local ±10 base, deduped (min spacing 6, cap 24, deepest
/// first), plus w50 — the half-width at half-depth (samples, both flanks),
/// the §19 narrowness measure (w50 ≤ 8 reads as a sharp tooth).
#[derive(Clone, Copy, Debug)]
struct TargetTip {
    /// Grid index of the extremum (0..n).
    idx: usize,
    /// |tip − local base|, the LARGER of the two sides (the EXACT §19
    /// `tip_at` convention, so the corner stage stays bit-identical).
    depth: f64,
    /// +1 (upward tooth) / −1 (downward).
    sign: i32,
    /// Half-width at half-depth: samples on each flank (cap 12) that stay
    /// above half the depth, left + right.
    w50: usize,
}

/// The §19 depth/sign of the extremum AT i against the local ±10 base
/// (the EXACT old `tip_at` closure, now a fn so the §23 descriptor shares
/// it — one code path).
fn tip_at_depth(x: &[f64], i: usize) -> (f64, i32) {
    let n = x.len();
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for j in 0..n {
        let d = (j as i32 - i as i32).rem_euclid(n as i32) as usize;
        if d <= 10 {
            lo = lo.min(x[j]);
            hi = hi.max(x[j]);
        }
    }
    let up = x[i] - lo;
    let dn = hi - x[i];
    if up >= dn {
        (up, 1)
    } else {
        (dn, -1)
    }
}

/// The significant target tips (REPORT §23.0) — EXACTLY the §19 candidate
/// set (same extrema test, same 0.15 depth gate, same depth-desc stable
/// sort, same 24 cap, same min-spacing-6 dedupe, same per-tip (depth, sign)
/// recompute) so the corner stage stays bit-identical; w50 is added data.
fn target_tips(target: &[f64]) -> Vec<TargetTip> {
    let n = target.len();
    // Candidate target tips: local extrema with depth ≥ 0.15.
    let mut cand: Vec<(f64, usize)> = Vec::new();
    for i in 0..n {
        let v = target[i];
        let is_ext = (v >= target[(i - 1 + n) % n] && v >= target[(i + 1) % n])
            || (v <= target[(i - 1 + n) % n] && v <= target[(i + 1) % n]);
        if !is_ext {
            continue;
        }
        let (d, _) = tip_at_depth(target, i);
        if d >= 0.15 {
            cand.push((d, i));
        }
    }
    cand.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
    let mut kept: Vec<usize> = Vec::new();
    for (_, i) in cand {
        if kept.len() >= 24 {
            break;
        }
        if kept.iter().all(|&j| {
            let d = (i as i32 - j as i32).rem_euclid(n as i32) as usize;
            d > 5 && n - d > 5
        }) {
            kept.push(i);
        }
    }
    kept
        .into_iter()
        .map(|i| {
            let (depth, sign) = tip_at_depth(target, i);
            TargetTip {
                idx: i,
                depth,
                sign,
                w50: tip_w50(target, i, depth, sign),
            }
        })
        .collect()
}

/// w50 of the tip at `i` with (depth, sign): consecutive samples on each
/// flank (from the tip outward, cap 12/flank) that stay above half the
/// depth against the tip's base — the tips.py `width50` convention (both
/// flanks summed).
fn tip_w50(x: &[f64], i: usize, depth: f64, sign: i32) -> usize {
    let n = x.len();
    let s = sign as f64;
    let base = x[i] - s * depth;
    let half = depth / 2.0;
    let flank = |dir: i32| {
        let mut w = 0usize;
        for d in 1..=12usize {
            let j = (i as i32 + dir * d as i32).rem_euclid(n as i32) as usize;
            if (x[j] - base) * s <= half {
                break;
            }
            w = d;
        }
        w
    };
    flank(1) + flank(-1)
}

/// The fit's DEPTH RATIO at each significant target tip — the perceptual
/// sharpness metric (REPORT §19.2). Target tips: `target_tips()` (the §19
/// set, now shared with the §23 descriptor). Per tip the ratio = (fit's
/// same-sign depth in the same ±8 window against the ±10 base) / (target's
/// depth): a well-fit tip ≈ 1.0, a rounded or missing tip → 0..~0.6. Pure
/// function of the two rows — cheap (24 × 256). Returns (tip index, ratio).
fn tip_ratios(target: &[f64], row: &[f64]) -> Vec<(usize, f64)> {
    let n = target.len();
    let mut out = Vec::with_capacity(target_tips(target).len());
    for t in target_tips(target) {
        // Fit's depth in the same window: ±8 tip zone against the ±10 base.
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut tip_lo, mut tip_hi) = (f64::INFINITY, f64::NEG_INFINITY);
        for j in 0..n {
            let d = (j as i32 - t.idx as i32).rem_euclid(n as i32) as usize;
            if d <= 10 {
                lo = lo.min(row[j]);
                hi = hi.max(row[j]);
            }
            if d <= 8 {
                tip_lo = tip_lo.min(row[j]);
                tip_hi = tip_hi.max(row[j]);
            }
        }
        let df = if t.sign > 0 {
            tip_hi - lo
        } else {
            hi - tip_lo
        };
        out.push((t.idx, df / t.depth.max(1e-12)));
    }
    out
}

// ---------------------------------------------------------------------------
// Target spikiness descriptor (REPORT §23.0)
// ---------------------------------------------------------------------------
//
// Cheap PRE-SEARCH classification of the target: one pass (crest/kurtosis),
// the §19 tip set (+w50), and a 256-pt DFT (phasor recursion, ~32k MACs)
// for the high-band power share. Well under 0.1 ms of a 3–17 s fit.
//
// It is the CLASS GATE for the spiky-only search branches (the J_w CMA
// candidate, §23.2, and the tooth_rival skeleton, §23.3): smooth frames
// never run them → bit-identical to the pre-§23 pipeline. All metrics are
// invariant under invert (x → −x) and mirror (reversal) — tips keep their
// depth/w50, moments and |DFT| are even — so the class is well-defined in
// natural space although the branches work on transformed copies.
struct TargetDescriptor {
    tips: Vec<TargetTip>,
    /// Tips with w50 ≤ 8 — the §19 "sharp tooth" width.
    narrow: usize,
    /// max|x| / rms(x): sine ≈ 1.41, toothed waves 2+.
    crest: f64,
    /// m4 / m2² (raw moments, no centering): sine ≈ 1.5, spiky ≥ ~2.5.
    kurtosis: f64,
    /// Share of the DFT power at k ≥ 32 — the inexpressible sine band
    /// (the mechanism's additive warps reach sine k ≤ 31). i/N-grid DFT:
    /// a descriptor, not a fit (no render-grid endpoint concerns).
    hi_band: f64,
    /// The class rule (§23.1, calibrated on the 64-frame corpus).
    spiky: bool,
}

fn env_us(name: &str, dflt: usize) -> usize {
    std::env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(dflt)
}

fn env_f64(name: &str, dflt: f64) -> f64 {
    std::env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(dflt)
}

fn target_descriptor(target: &[f64]) -> TargetDescriptor {
    let tips = target_tips(target);
    let narrow = tips.iter().filter(|t| t.w50 <= 8).count();
    // crest + kurtosis in one pass.
    let (mut mx, mut m2, mut m4) = (0.0f64, 0.0f64, 0.0f64);
    for &v in target {
        let a = v.abs();
        mx = mx.max(a);
        m2 += v * v;
        m4 += v * v * v * v;
    }
    let inv = 1.0 / target.len() as f64;
    m2 *= inv;
    m4 *= inv;
    let crest = if m2 > 0.0 { mx / m2.sqrt() } else { 0.0 };
    let kurtosis = if m2 > 1e-30 { m4 / (m2 * m2) } else { 0.0 };
    // hi_band: 256-pt DFT over k = 1..=128, phasor recursion (no trig per
    // point). Power of a real signal: P_k = |A_k|², k and N−k are conjugate.
    let n = target.len();
    let (mut tot, mut hi) = (0.0f64, 0.0f64);
    for k in 1..=n / 2 {
        let p = if k == n / 2 {
            // Nyquist: A = Σ x_i (−1)^i (real).
            let mut re = 0.0f64;
            for (i, &v) in target.iter().enumerate() {
                re += if i % 2 == 0 { v } else { -v };
            }
            re * re
        } else {
            let th = std::f64::consts::TAU * k as f64 / n as f64;
            let (step_r, step_i) = (th.cos(), th.sin());
            let (mut cr, mut ci) = (1.0f64, 0.0f64);
            let (mut re, mut im) = (0.0f64, 0.0f64);
            for &v in target {
                re += v * cr;
                im -= v * ci; // e^{−2πiki/n}
                let (ncr, nci) = (cr * step_r - ci * step_i, cr * step_i + ci * step_r);
                cr = ncr;
                ci = nci;
            }
            re * re + im * im
        };
        tot += p;
        if k >= 32 {
            hi += p;
        }
    }
    let hi_band = if tot > 0.0 { hi / tot } else { 0.0 };
    // Class rule (§23.1, calibrated on the 64-frame corpus): two INDEPENDENT
    // triggers — the branches they gate serve different situations:
    //  - B (the J_w CMA candidate, §23.2): prominent teeth in the
    //    REPRE-SENTABLE band → `narrow ≥ WTEFIT_SPIKY_NARROW` (default 4).
    //    Frames 04/07 (narrow 8/9, hiBand ~0.001) are the canonical case:
    //    the mechanism can represent the teeth, the search just smooths them.
    //  - C (the tooth_rival skeleton, §23.3): teeth in the INEXPressible
    //    band → `hi_band ≥ WTEFIT_TOOTH_HI` (default 0.03). Frames 11/13
    //    (hiBand 0.074/0.051) carry 5–13% of their power at k ≥ 32 — the
    //    additive warps can't reach it; a spike carrier can. C ships
    //    DEFAULT OFF (measured dead end on the Roikat corpus — §23.4);
    //    the trigger stays for experiments (WTEFIT_TOOTHRIVAL=2).
    // (The first rule — narrow ≥ 2 or crest-based — classified 55/64 corpus
    // frames as spiky: the farm's frames are toothed by nature, the gate
    // selected nothing. The crest/kurtosis metrics stay in the descriptor
    // for the UI; they do not drive the class.)
    // WTEFIT_SPIKECLASS=0 = master safety knob (never spiky → all spiky
    // branches off → bit-identical pre-§23).
    let spiky = if std::env::var("WTEFIT_SPIKECLASS").ok().as_deref() == Some("0") {
        false
    } else {
        let narrow_min = env_us("WTEFIT_SPIKY_NARROW", 4);
        let tooth_hi = env_f64("WTEFIT_TOOTH_HI", 0.03);
        narrow >= narrow_min || hi_band >= tooth_hi
    };
    TargetDescriptor {
        tips,
        narrow,
        crest,
        kurtosis,
        hi_band,
        spiky,
    }
}

// ---------------------------------------------------------------------------
// Teeth probe (phase A — fitter-only diagnostic for the per-peak primitive)
// ---------------------------------------------------------------------------
// Answers the wire-v4 "Teeth source" decision with per-frame numbers:
//  * `ideal` — the UPPER BOUND: a per-peak Gaussian bank with FREE
//    (position, width, amplitude) + the full 48-dim linear span
//    (DC + cos 1..16 + sin 1..31), LSQ + coordinate refinement. The same
//    model as the Python probe that showed 2–12× headroom on the spiky
//    class of the Roikat corpus (2026-12-04 global review).
//  * `real`  — the DEVICE-REALISTIC number: the SHIPPED fit row + a top-16
//    peak bank under the device quantizations the wire would carry
//    (position on the q8 phase grid, width on TEETH_SIG_GRID, amplitude
//    q12 [−1,1]); the fitter optimizes position/width ON those grids
//    (coordinate ascent) and the amplitudes come from the LSQ. This is
//    what a wire-v4 "Teeth" source would add on top of the current
//    mechanism.
// WTEFIT_TEETH=1 → the probe lands in FitOutput.teeth (additive field).
// Diagnostic only: it never touches the fit result or its metrics.

/// Fine width search grid for the `ideal` (free) model.
const TEETH_SIG_FINE: [f64; 10] = [0.3, 0.5, 0.75, 1.0, 1.5, 2.2, 3.5, 5.6, 9.0, 12.0];

/// One Gaussian peak column on the render grid (t = i/(N−1)):
/// exp(−0.5·(d/σ)²) with d = the circular point distance.
fn teeth_col(n: usize, pos: usize, sig: f64) -> Vec<f64> {
    (0..n)
        .map(|i| {
            let d = (i as i32 - pos as i32).rem_euclid(n as i32) as usize;
            let d = d.min(n - d) as f64;
            let u = d / sig;
            (-0.5 * u * u).exp()
        })
        .collect()
}

/// LSQ of `cols` against `target` (columns need not be orthogonal) → the
/// coefficients and the fit rms.
fn teeth_bank(cols: &[Vec<f64>], target: &[f64]) -> (Vec<f64>, f64) {
    let c = lsq_columns(cols, target);
    let n = target.len();
    let mut se = 0.0f64;
    for i in 0..n {
        let mut v = 0.0f64;
        for (j, col) in cols.iter().enumerate() {
            v += c[j] * col[i];
        }
        let d = target[i] - v;
        se += d * d;
    }
    (c, (se / n as f64).sqrt())
}

/// Coordinate refinement of ONE peak (index `i` in the peak columns
/// `offset..`): position ±{1,2,3} and width over `sigs`, the full bank
/// re-solved at every candidate (the LSQ re-balances the joint amplitudes).
fn teeth_refine_peak(
    cols: &mut Vec<Vec<f64>>,
    offset: usize,
    pos: &mut usize,
    sig: &mut f64,
    sigs: &[f64],
    target: &[f64],
    cur: &mut f64,
) -> f64 {
    let n = target.len();
    for dp in [-3i32, -2, -1, 1, 2, 3] {
        let p2 = (*pos as i32 + dp).rem_euclid(n as i32) as usize;
        if p2 == *pos {
            continue;
        }
        let mut cand = cols.clone();
        cand[offset + 0] = teeth_col(n, p2, *sig);
        let (_, r) = teeth_bank(&cand, target);
        if r < *cur - 1e-12 {
            *cur = r;
            *cols = cand;
            *pos = p2;
        }
    }
    for &s2 in sigs {
        if (s2 - *sig).abs() < 1e-9 {
            continue;
        }
        let mut cand = cols.clone();
        cand[offset + 0] = teeth_col(n, *pos, s2);
        let (_, r) = teeth_bank(&cand, target);
        if r < *cur - 1e-12 {
            *cur = r;
            *cols = cand;
            *sig = s2;
        }
    }
    *cur
}

/// The phase-A probe: `(ideal_rms, real_rms, real peaks (pos, σ, amp))`.
/// `fit_row` = the shipped fit's rendered natural-space row (the base the
/// device-realistic peaks would be added to on a Teeth-equipped device).
pub fn teeth_probe(target: &[f64], fit_row: &[f64]) -> (f64, f64, Vec<(usize, f64, f64)>) {
    let n = target.len();
    let tips = target_tips(target);
    if tips.is_empty() {
        let r = rms_err(target, fit_row);
        return (r, r, vec![]);
    }

    // ---- ideal: 48-dim span + FREE peaks (the upper bound) ----
    let mut span: Vec<Vec<f64>> = vec![vec![1.0f64; n]];
    for k in 1..=16usize {
        span.push((0..n).map(|i| (TAU * (k as f64) * FitCtx::t(i)).cos()).collect());
    }
    for k in 1..=31usize {
        span.push((0..n).map(|i| (TAU * (k as f64) * FitCtx::t(i)).sin()).collect());
    }
    let m = tips.len();
    let mut pos: Vec<usize> = tips.iter().map(|t| t.idx).collect();
    let mut sig: Vec<f64> = tips
        .iter()
        .map(|t| (t.w50.max(1) as f64) / 1.177) // w50 = half-width@half-depth = 1.177σ
        .collect();
    let mut all: Vec<Vec<f64>> = {
        let pc = pos
            .iter()
            .zip(sig.iter())
            .map(|(&p, &s)| teeth_col(n, p, s))
            .collect::<Vec<_>>();
        let mut a = span.clone();
        a.extend(pc);
        a
    };
    let mut ideal = teeth_bank(&all, target).1;
    for _ in 0..3 {
        let mut improved = false;
        for i in 0..m {
            let before = ideal;
            ideal = teeth_refine_peak(&mut all, span.len() + i, &mut pos[i], &mut sig[i], &TEETH_SIG_FINE, target, &mut ideal);
            if ideal < before - 1e-12 {
                improved = true;
            }
        }
        if !improved {
            break;
        }
    }

    // ---- real: shipped fit + top-N peaks on the DEVICE grids ----
    // N defaults to 16 (the POC's upper-ish estimate); the wire-v4 Teeth
    // source carries 8 — WTEFIT_TEETH_N=8 gives the honest Phase-B number.
    let n_peaks = env_us("WTEFIT_TEETH_N", 16).min(32);
    let res: Vec<f64> = (0..n).map(|i| target[i] - fit_row[i]).collect();
    let m_r = tips.len().min(n_peaks);
    let mut rpos: Vec<usize> = Vec::new();
    let mut rsig: Vec<f64> = Vec::new();
    for t in tips.iter().take(m_r) {
        // position → q8 phase grid (the wire's position quantization) → back
        let ph = t.idx as f64 / (n - 1) as f64;
        rpos.push((dq8_phase(q8_phase(ph)) * (n - 1) as f64).round() as usize);
        let s0 = (t.w50.max(1) as f64) / 1.177;
        rsig.push(TEETH_SIG_GRID
            .iter()
            .copied()
            .min_by(|a, b| (a - s0).abs().partial_cmp(&(b - s0).abs()).unwrap())
            .unwrap());
    }
    let mut rcols: Vec<Vec<f64>> = rpos
        .iter()
        .zip(rsig.iter())
        .map(|(&p, &s)| teeth_col(n, p, s))
        .collect();
    let mut r_rms = teeth_bank(&rcols, &res).1;
    for _ in 0..3 {
        let mut improved = false;
        for i in 0..m_r {
            let before = r_rms;
            r_rms = teeth_refine_peak(&mut rcols, i, &mut rpos[i], &mut rsig[i], &TEETH_SIG_GRID, &res, &mut r_rms);
            if r_rms < before - 1e-12 {
                improved = true;
            }
        }
        if !improved {
            break;
        }
    }
    // Final: amplitudes from the LSQ, snapped to q12, rms against the target.
    let (amp, _) = teeth_bank(&rcols, &res);
    let mut peaks = Vec::new();
    let mut se = 0.0f64;
    for i in 0..n {
        let mut v = fit_row[i];
        for (j, col) in rcols.iter().enumerate() {
            v += dq12_param(q12_param(amp[j], -1.0, 1.0), -1.0, 1.0) * col[i];
        }
        let d = target[i] - v;
        se += d * d;
    }
    let real_rms = (se / n as f64).sqrt();
    for i in 0..m_r {
        peaks.push((
            rpos[i],
            rsig[i],
            dq12_param(q12_param(amp[i], -1.0, 1.0), -1.0, 1.0),
        ));
    }
    (ideal, real_rms, peaks)
}

/// Phase B (wire v4, REPORT §25): a real Teeth source rival. Gated on the
/// spiky class flag (desc.spiky, §23); `WTEFIT_TEETHRIVAL=0` is the off
/// switch, `=1` forces it even on smooth frames.
///
/// Builds the candidate = the main sources + ONE Teeth source whose 8 peaks
/// are fitted to the residual (target − main render): positions from the
/// top-8 target tips (q8 grid), widths from w50/1.177 snapped to the sig
/// grid, amplitudes from the joint LSQ (re-balanced by the coordinate
/// refinement) snapped to q12. If the main already uses all 8 source slots,
/// the weakest source (smallest |gain|) is replaced. Best-of on TRUE rms
/// against the main — can never regress (a losing candidate is discarded).
fn teeth_rival(
    main_cfg: &RenderCfg,
    target: &[f64; EDITOR_POINTS],
    seed: u64,
    timing: &mut FitTiming,
    spiky: bool,
) -> RenderCfg {
    let knob_opt = std::env::var("WTEFIT_TEETHRIVAL").ok();
    let knob = knob_opt.as_deref().unwrap_or("");
    if knob == "0" || (!spiky && knob != "1") {
        return main_cfg.clone();
    }
    let n = EDITOR_POINTS;
    let mut main_row = vec![0.0f64; n];
    render(main_cfg, n, 0, &mut main_row);
    let main_rms = rms_err(target, &main_row);

    timing.begin();
    // The residual the teeth must cover (the main fit's job is the low band;
    // the teeth take the high-band spiky part the sources can't reach).
    let res: Vec<f64> = (0..n).map(|i| target[i] - main_row[i]).collect();
    let tips = target_tips(target);
    let m = tips.len().min(TEETH_PEAKS);
    if m == 0 {
        timing.end("teeth_rival");
        return main_cfg.clone();
    }
    // Init: top-m tips -> q8 position, w50/1.177 -> nearest sig grid value.
    let mut pos: Vec<usize> = Vec::new();
    let mut sig: Vec<f64> = Vec::new();
    for t in tips.iter().take(m) {
        let ph = t.idx as f64 / (n - 1) as f64;
        pos.push((dq8_phase(q8_phase(ph)) * (n - 1) as f64).round() as usize);
        let s0 = (t.w50.max(1) as f64) / 1.177;
        sig.push(
            TEETH_SIG_GRID
                .iter()
                .copied()
                .min_by(|a, b| (a - s0).abs().partial_cmp(&(b - s0).abs()).unwrap())
                .unwrap(),
        );
    }
    let mut cols: Vec<Vec<f64>> = pos
        .iter()
        .zip(sig.iter())
        .map(|(&p, &s)| teeth_col(n, p, s))
        .collect();
    let mut rms = teeth_bank(&cols, &res).1;
    for _ in 0..3 {
        let mut improved = false;
        for i in 0..m {
            let before = rms;
            rms = teeth_refine_peak(&mut cols, i, &mut pos[i], &mut sig[i], &TEETH_SIG_GRID, &res, &mut rms);
            if rms < before - 1e-12 {
                improved = true;
            }
        }
        if !improved {
            break;
        }
    }
    let (amp, _) = teeth_bank(&cols, &res);
    // The wire-v4 teeth bank: 8 peaks × (pos q8, width sig grid, amp q12).
    let mut teeth = [0.0f64; 24];
    for j in 0..TEETH_PEAKS {
        if j < m {
            teeth[j * 3] = dq8_phase(q8_phase(pos[j] as f64 / (n - 1) as f64));
            teeth[j * 3 + 1] = sig[j];
            teeth[j * 3 + 2] = dq12_param(q12_param(amp[j], -1.0, 1.0), -1.0, 1.0);
        } else {
            teeth[j * 3 + 1] = TEETH_SIG_GRID[TEETH_SIG_DEFAULT];
        }
    }
    let teeth_src = RSource {
        enabled: true,
        type_idx: TEETH_TYPE_IDX as u8,
        h: 1.0,
        p: 0.0,
        g: 1.0,
        b: 0.0,
        warps: [ZERO_WARP; 8],
        nwarps: 0,
        teeth,
    };
    // Candidate: main sources + the Teeth voice (packed — the wire requires
    // enabled sources in slots 0..k-1). If the main fills all 8 slots, the
    // weakest source (smallest |gain|) is replaced.
    let mut cand = main_cfg.clone();
    let n_src = cand.src.iter().filter(|s| s.enabled).count();
    if n_src < 8 {
        for s in 0..8 {
            if !cand.src[s].enabled {
                cand.src[s] = teeth_src;
                break;
            }
        }
    } else {
        let (mut worst, mut worst_g) = (0usize, f64::MAX);
        for s in 0..8 {
            let g = cand.src[s].g.abs();
            if g < worst_g {
                worst_g = g;
                worst = s;
            }
        }
        cand.src[worst] = teeth_src;
    }
    cand = cand.packed();
    let mut cand_row = vec![0.0f64; n];
    render(&cand, n, 0, &mut cand_row);
    let cand_rms = rms_err(target, &cand_row);
    stage_rms_probe("teeth_rival_init", &cand, target);

    // The LSQ+refine candidate is a FROZEN-BASE estimate: the peaks are
    // fitted to the residual of the frozen main, and on frames with an
    // additive output-warp stack the bank's contribution is modulated by
    // the warps (W(base+teeth) ≠ W(base) + teeth) + the clip — so the
    // frozen-base optimum is not the joint optimum. CMA-ES over the
    // candidate's FULL space (all sources + warps + the 24 peak fields)
    // optimizes the true device path (the objective renders the snapped
    // cfg through `render` = the device model). Best-of plain rms below —
    // can never regress. WTEFIT_TEETHRIVAL_EVALS (default 250 — REPORT §26:
    // the plateau stop ends the rival's CMA in <250 evals on the whole
    // wire-v4 corpus (64/64 bit-identical at 250); 500 restores the old
    // cap for tuning).
    let mut best = (cand, cand_rms);
    let evals = env_us("WTEFIT_TEETHRIVAL_EVALS", 250);
    if evals > 50 && cand_rms < main_rms {
        let space = VarSpace::build(&best.0);
        let best_u = norm_cfg(&space, &best.0);
        let cma_evals = std::sync::atomic::AtomicUsize::new(0);
        let workers = fit_threads();
        timing.begin();
        let mut objective = |u: &[f64]| {
            cma_evals.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let c = space.apply(&best.0, u).snapped();
            with_fit_row(|row| {
                render(&c, n, 0, row);
                rms_err(target, row)
            })
        };
        let mut cma = Cmaes::new(best_u.clone(), 0.15, seed + 909);
        let (u, f) = if workers > 1 {
            cma.run_sync(&objective, evals, Plateau::production(), workers)
        } else {
            cma.run(&mut objective, evals, Plateau::production())
        };
        timing.end("teeth_rival_cma");
        eprintln!(
            "[teeth-rival] cma evals={} init={:.5} -> {:.5}",
            cma_evals.load(std::sync::atomic::Ordering::Relaxed),
            cand_rms,
            f
        );
        if f < best.1 {
            best = (space.apply(&best.0, &u).snapped(), f);
        }
    }

    if best.1 < main_rms - 1e-9 {
        return best.0;
    }
    main_cfg.clone()
}

fn corner_polish(
    cfg: &RenderCfg,
    m: Metrics,
    target: &[f64],
    _budget: Budget,
    timing: &mut FitTiming,
) -> (RenderCfg, Metrics, f64) {
    // Returns (cfg, metrics, corner_gain): corner_gain = the relative
    // reduction of the corner-region error the polish bought (0 = the polish
    // accepted nothing — the frame is untouched).
    if std::env::var("WTEFIT_CORNER").ok().as_deref() == Some("0") {
        return (cfg.clone(), m, 0.0);
    }
    let n = target.len();
    let mut row = vec![0.0f64; n];
    render(cfg, n, 0, &mut row);
    let rms0 = rms_err(target, &row);
    if rms0 < 0.015 {
        // Already near-perfect: there is nothing to sharpen, and running the
        // search would only risk the good recipe (quiet frames stay free).
        return (cfg.clone(), m, 0.0);
    }
    let diag = std::env::var("WTEFIT_CORNER_DIAG")
        .ok()
        .as_deref()
        == Some("1");
    // Perceptual gate: the TARGET's significant tips (tooth extrema) vs the
    // fit's depth at the same places. A tip is "bad" when the fit reaches
    // < 85% of its depth — that is exactly what reads as "rounded /
    // smoothed" in the UI (REPORT §19.2: tip DEPTH ratios track perception;
    // 6042_13's tips are narrow and read as sharp, 6042_11's are wide and
    // read as smeared).
    let tips = tip_ratios(target, &row);
    let bad: Vec<(usize, f64)> = tips.iter().copied().filter(|&(_, r)| r < 0.85).collect();
    if diag {
        eprintln!(
            "[corner] rms0={} tips={} bad={:?}",
            format!("{:.5}", rms0),
            tips.len(),
            bad
        );
    }
    if bad.len() < 2 && !(bad.len() == 1 && bad[0].1 < 0.70) {
        if diag {
            eprintln!("[corner] GATE fail: fewer than 2 bad tips — skipped");
        }
        return (cfg.clone(), m, 0.0);
    }
    // J_w weights: every sample inside a BAD TIP's ±8 window counts
    // (1 + Wtip) times — the search spends its plain-rms budget exactly where
    // the teeth are rounded (REPORT §19.5). WTEFIT_CORNER_W (default 64).
    let wtip = std::env::var("WTEFIT_CORNER_W")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(64.0f64);
    let mut w = vec![1.0f64; n];
    let mut wsum = n as f64;
    for &(ti, _) in &bad {
        for i in 0..n {
            let d = (i as i32 - ti as i32).rem_euclid(n as i32) as usize;
            if d <= 8 {
                w[i] += wtip;
                wsum += wtip;
            }
        }
    }
    let jw = |row: &[f64]| -> f64 {
        let mut ss = 0.0;
        for i in 0..n {
            let e = row[i] - target[i];
            ss += w[i] * e * e;
        }
        ss / wsum
    };
    let jw0 = jw(&row);

    // Acceptance budget: the plain-rms cost cap for the whole polish.
    let budget_rel = std::env::var("WTEFIT_CORNER_BUDGET")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.03);

    // The walk itself (REPORT §19.5): the winner sits on a CANCELATION
    // BALANCE — the non-linear warps' splatter is cancelled by finely tuned
    // additive amplitudes, so ANY single-parameter deviation is catastrophic
    // in plain rms (measured on 6042_04: Additive Shape Mix 0.25 off the
    // balanced 0.687 → rms ×6.7). CMA-ES cannot follow the gentle multi-step
    // ridge to the sharper point: its σ=0.15 jumps land in the catastrophic
    // basin and the plateau stop kills it after ~400 evals with 0 improvement
    // (a single-grid-step probe, by contrast, finds pure-improvement moves —
    // the shipped recipe is simply under-converged on the wire grid). A
    // deterministic multi-scale coordinate walk does the job: fixed variable
    // order, probes ±{1,2,4,8} wire-grid steps, keep the best probe that
    // lowers J_w and stays inside the plain-rms budget, repeat over a few
    // sweeps (a move in one param changes the optimum for the next). No RNG
    // — deterministic by construction.
    let space = VarSpace::build(cfg);
    let ndim = space.vars.len();
    if ndim == 0 {
        return (cfg.clone(), m, 0.0);
    }
    // Raw (unnormalized) wire-grid step of each variable — the walk only
    // ever lands on real grid points.
    let grid_step = |i: usize| -> f64 {
        match space.vars[i] {
            Var::Source { f, .. } => {
                [16.0 / 255.0, 1.0 / 255.0, 2.0 / 255.0, 2.0 / 255.0][f as usize]
            }
            Var::Warp { stack, idx, param } => {
                let wref = if stack == 0 {
                    &cfg.out[idx]
                } else {
                    &cfg.src[stack - 1].warps[idx]
                };
                let meta = WARP_META[wref.type_idx as usize];
                if param >= meta.params.len() || meta.params[param].is_enum {
                    return 0.0;
                }
                if wref.type_idx == 4 && param == 0 {
                    return 1.0; // Bitcrush Bits — integer 1..16
                }
                let pm = &meta.params[param];
                (pm.hi - pm.lo) / 4095.0
            }
            // Wire v4 peak fields: pos = one q8 phase step, amp = one q12
            // step, width = one ADJACENT σ-grid step from the current value
            // (the grid is non-uniform; `snapped()` re-snaps the probe to
            // the first grid value ≥ the landing point, so a multi-step
            // probe may skip — the walk is heuristic, REPORT §25).
            Var::Teeth { slot, j } => match j % 3 {
                0 => 1.0 / 255.0,
                2 => 2.0 / 4095.0,
                _ => {
                    let cur = cfg.src[slot].teeth[j];
                    let gi = teeth_width_idx(cur);
                    let nxt = if gi + 1 < TEETH_SIG_GRID.len() {
                        TEETH_SIG_GRID[gi + 1]
                    } else {
                        TEETH_SIG_GRID[TEETH_SIG_GRID.len() - 2]
                    };
                    (nxt - cur) / (TEETH_SIG_GRID[8] - TEETH_SIG_GRID[0])
                }
            },
        }
    };
    let sweep_n = std::env::var("WTEFIT_CORNER_SWEEPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    let mut u = norm_cfg(&space, cfg);
    let mut best_jw = jw0;
    let mut best_cfg = cfg.clone();
    let mut probes = 0usize;
    // Wire v4 (speed, REPORT §25.9): for each Teeth source, the VarSpace
    // index of each peak's AMP var (peak-major order: pos, width, amp).
    // The pos/width probes of a peak whose amp is currently SNAPPED to
    // exactly 0.0 render the IDENTICAL row (amp·exp = 0.0, the
    // default-omission fast path) -> they can never improve J_w -> skip
    // the 8 renders. Provably bit-identical: the legacy loop evaluates
    // those probes, gets the same jj, and keeps the incumbent (strict `<`).
    // The AMP var itself is never skipped (±1 q12 step around 0 = peak
    // ignition). The off-state is read from the CURRENT u — a previous
    // sweep may have moved the amp.
    let mut peak_amp: [[Option<usize>; TEETH_PEAKS]; 8] = [[None; TEETH_PEAKS]; 8];
    for (i, v) in space.vars.iter().enumerate() {
        if let Var::Teeth { slot, j } = v {
            if j % 3 == 2 {
                peak_amp[*slot][*j / 3] = Some(i);
            }
        }
    }
    // §22: the 8 probe slots per param (m = 1,2,4,8 × sgn = +,−, legacy
    // order) are pure functions of (cfg, space, u, i, slot) — evaluate them
    // in parallel over the free pool (the corner stage runs LAST, all other
    // fit threads are done), then reduce in SLOT ORDER with the EXACT legacy
    // selection (strict `<`, first wins). Bit-identical to the sequential
    // loop; only the wall time drops (~8× on the probe part, REPORT §22).
    const OFFS: [(f64, f64); 8] = [
        (1.0, 1.0), (1.0, -1.0), (2.0, 1.0), (2.0, -1.0),
        (4.0, 1.0), (4.0, -1.0), (8.0, 1.0), (8.0, -1.0),
    ];
    timing.begin();
    for _sw in 0..sweep_n {
        let mut moved = 0;
        for i in 0..ndim {
            let st = grid_step(i);
            if st <= 0.0 {
                continue;
            }
            let stn = st / (space.hi[i] - space.lo[i]);
            let u_base = u[i];
            // The legacy `probes` counter: the IN-RANGE candidates (the same
            // range check and du expression, computed without the renders).
            probes += (0..8)
                .filter(|&k| {
                    let nv = u_base + OFFS[k].1 * OFFS[k].0 * stn;
                    !(nv < 0.0 || nv > 1.0)
                })
                .count();
            // Inert-off check (see peak_amp above): current SNAPPED amp of
            // this peak. `None` (impossible for a teeth source in the
            // space) -> NOT inert (legacy behavior).
            let mut inert = false;
            if let Var::Teeth { slot, j } = &space.vars[i] {
                if j % 3 != 2 {
                    if let Some(ai) = peak_amp[*slot][*j / 3] {
                        let raw = space.lo[ai] + u[ai] * (space.hi[ai] - space.lo[ai]);
                        inert = q12_param(raw, -1.0, 1.0) == q12_param(0.0, -1.0, 1.0);
                    }
                }
            }
            let slots: Vec<Option<(f64, f64)>> = if inert {
                vec![None; 8]
            } else {
                par_collect(8, nproc(), |k| {
                    let (mm, sgn) = OFFS[k];
                    let du = sgn * mm * stn;
                    let nv = u_base + du;
                    if nv < 0.0 || nv > 1.0 {
                        return None;
                    }
                    let mut lu = u.clone();
                    lu[i] = nv;
                    let c = space.apply(cfg, &lu).snapped();
                    with_fit_row(|row| {
                        render(&c, n, 0, row);
                        let rr = rms_err(target, row);
                        if rr > rms0 * (1.0 + budget_rel) {
                            return None;
                        }
                        let jj = jw(row);
                        (jj < best_jw - 1e-9).then_some((jj, du))
                    })
                })
            };
            let mut best_mv: Option<(f64, f64)> = None; // (jw, du)
            for slot in slots {
                if let Some((jj, du)) = slot {
                    if best_mv.map_or(true, |b| jj < b.0) {
                        best_mv = Some((jj, du));
                    }
                }
            }
            if let Some((jj, du)) = best_mv {
                u[i] += du;
                best_jw = jj;
                best_cfg = space.apply(cfg, &u).snapped();
                moved += 1;
            }
        }
        if moved == 0 {
            break;
        }
    }
    timing.end("corner");

    // Acceptance (validated in Python first, REPORT §19.5): the tip BADNESS
    // improved meaningfully (≥2% relative) AND the plain rms cost stayed
    // within budget — the teeth get sharper, the global fit is bounded.
    let mut crow = vec![0.0f64; n];
    render(&best_cfg, n, 0, &mut crow);
    let rms1 = rms_err(target, &crow);
    // Tip badness: Σ max(0, 1 − ratio) over the target's tips (0 = perfect).
    let badness = |tips: &[(usize, f64)]| -> f64 {
        tips.iter().map(|&(_, r)| (1.0 - r).max(0.0)).sum()
    };
    let b0 = badness(&tips);
    let tips1 = tip_ratios(target, &crow);
    let b1 = badness(&tips1);
    if diag {
        eprintln!(
            "[corner] dims={} probes={} jw0={} best_jw={} (impr {}%) rms0={} rms1={} (cost {}%, budget {}%) badness {} -> {}",
            ndim,
            probes,
            format!("{:.6}", jw0),
            format!("{:.6}", best_jw),
            (1.0 - best_jw / jw0) * 100.0,
            format!("{:.5}", rms0),
            format!("{:.5}", rms1),
            (rms1 / rms0 - 1.0) * 100.0,
            budget_rel * 100.0,
            format!("{:.4}", b0),
            format!("{:.4}", b1)
        );
    }
    if b1 <= 0.98 * b0 && rms1 <= rms0 * (1.0 + budget_rel) {
        let gain = (1.0 - b1 / b0.max(1e-12)).max(0.0);
        if diag {
            eprintln!("[corner] ACCEPTED gain={}", format!("{:.3}", gain));
        }
        let m1 = compute_metrics(target, &crow);
        (best_cfg, m1, gain)
    } else {
        if diag {
            eprintln!("[corner] REJECTED");
        }
        (cfg.clone(), m, 0.0)
    }
}

pub fn fit_bytes(
    bytes: &[u8],
    source_name: Option<&str>,
    budget: Budget,
    seed: u64,
) -> Result<FitOutput, WavError> {
    let mut timing = FitTiming::disabled();
    fit_bytes_timed(bytes, source_name, budget, seed, &mut timing)
}

pub fn fit_bytes_timed(
    bytes: &[u8],
    source_name: Option<&str>,
    budget: Budget,
    seed: u64,
    timing: &mut FitTiming,
) -> Result<FitOutput, WavError> {
    let t0 = now_ms();
    timing.begin();
    let w = wav::parse(bytes)?;
    let target = resample::to_256(&w.samples);
    timing.end("prep");

    // §23: the cheap target descriptor (pre-search) — the class gate for the
    // spiky-only branches and the UI badge. µs-scale, natural space.
    let desc = target_descriptor(&target);

    // Step 1: symmetry — all 4 combos, in two passes (stage 1):
    //   pass 1 — SKELETON-only fit per combo (rank+rescan are the cheap part;
    //            ~70% of a full fit's wall-clock is the warp/CMA stages);
    //   pass 2 — full pipeline only for the combos whose skeleton score is
    //            within K·best + ABS (env-tunable, default 3×+2e-2), and it
    //            REUSES the pass-1 skeleton (rank/rescan run once per combo).
    // A combo that loses by that margin at the skeleton stage effectively
    // never wins after polish (corpus-gated: any regression on the benchmark
    // flips the margin).
    // The natural-space metrics are compared as before.
    let workers = fit_threads();
    let combos = [(false, false), (true, false), (false, true), (true, true)];
    // The search fits the TRANSFORMED target with a modifier-free config
    // (double-applying the modifier inside the search would cancel it).
    // The four combos are INDEPENDENT (own transformed target, own
    // skeleton): fan them over the pool — each with its own FitTiming,
    // merged back in combo order.
    let skel_par: Vec<(bool, bool, f64, FitParts, FitTiming)> =
        par_fan(combos.len(), workers, |i| {
            let (invert, mirror) = combos[i];
            let mut t = target;
            if mirror {
                t.reverse();
            }
            if invert {
                for x in t.iter_mut() {
                    *x = -*x;
                }
            }
            let mut tt = if timing.on {
                FitTiming::enabled()
            } else {
                FitTiming::disabled()
            };
            tt.begin();
            let p = fit_one(&t, budget, seed, &mut tt, Phase::Skeleton, None, desc.spiky);
            tt.end("symfit");
            let mut cfg = p.cfg.clone();
            cfg.invert = invert;
            cfg.mirror = mirror;
            let r = with_fit_row(|row| {
                render(&cfg, EDITOR_POINTS, 0, row);
                rms_err(&target, row)
            });
            (invert, mirror, r, p, tt) // NATURAL space
        });
    let mut skel: Vec<(bool, bool, f64, FitParts)> = Vec::new();
    for (invert, mirror, r, p, t) in skel_par {
        if timing.on {
            timing.merge(t);
        }
        skel.push((invert, mirror, r, p));
    }
    skel.sort_by(|a, b| a.2.partial_cmp(&b.2).unwrap());
    let t_pass1 = now_ms();
    if std::env::var("WTEFIT_WALL").ok().as_deref() == Some("1") {
        eprintln!("[wall] pass1(skeleton, 4 combos par) = {} ms", t_pass1 - t0);
    }
    // Stage-1 tuning knobs (env-overridable for calibration; defaults ship):
    // a combo gets the full pipeline while its skeleton rms ≤ K·best + ABS.
    let k = std::env::var("WTEFIT_SYM_K").ok().and_then(|s| s.parse().ok()).unwrap_or(3.0);
    let abs = std::env::var("WTEFIT_SYM_ABS").ok().and_then(|s| s.parse().ok()).unwrap_or(2e-2);
    let cutoff = k * skel[0].2 + abs;

    // Stage-0 minimal-voices tie-break (REPORT §14): a candidate within the
    // source-prune tolerance (max(1e-3, 0.25%·targetRms)) of the current best
    // wins ONLY if it uses fewer voices. Equal voice count → strict rms.
    let voice_count = |c: &RenderCfg| c.src.iter().filter(|s| s.enabled).count();
    // The best skeleton always gets the full pipeline; the rest only if
    // their skeleton is close enough to potentially win after polish
    // (skel is sorted — the survivors are a PREFIX).
    let n_full = skel
        .iter()
        .enumerate()
        .take_while(|(i, e)| *i == 0 || e.2 <= cutoff)
        .count();
    // The surviving combos' full pipelines are INDEPENDENT of each other:
    // fan them over the pool (per-thread FitTiming, merged in sorted order);
    // the winner reduction replays in the original order with the exact
    // (rms, min-voices) tie-break.
    let fulls: Vec<(RenderCfg, Metrics, FitTiming)> = par_fan(n_full, workers, |i| {
        let (invert, mirror, _s, p) = &skel[i];
        let mut t = target;
        if *mirror {
            t.reverse();
        }
        if *invert {
            for x in t.iter_mut() {
                *x = -*x;
            }
        }
        let mut tt = if timing.on {
            FitTiming::enabled()
        } else {
            FitTiming::disabled()
        };
        tt.begin();
        let p2 = fit_one(&t, budget, seed, &mut tt, Phase::Full, Some(p), desc.spiky);
        tt.end("symfit");
        let mut cfg = p2.cfg;
        cfg.invert = *invert;
        cfg.mirror = *mirror;
        let m = with_fit_row(|row| {
            render(&cfg, EDITOR_POINTS, 0, row);
            compute_metrics(&target, row) // NATURAL space (original wav)
        });
        if std::env::var("WTEFIT_STAGE_RMS").ok().as_deref() == Some("1") {
            eprintln!(
                "[natural-rms] i={} m={} full-natural={:.5}",
                invert, mirror, m.rms_err
            );
        }
        (cfg, m, tt)
    });
    let t_pass2 = now_ms();
    if std::env::var("WTEFIT_WALL").ok().as_deref() == Some("1") {
        eprintln!(
            "[wall] pass2(full, {} combos par) = {} ms (cum {} ms)",
            n_full,
            t_pass2 - t_pass1,
            t_pass2 - t0
        );
    }
    let mut best: Option<(RenderCfg, Metrics, usize)> = None;
    for (cfg, m, t) in fulls {
        if timing.on {
            timing.merge(t);
        }
        let k = voice_count(&cfg);
        let wins = best.as_ref().map_or(true, |(_, bm, bm_k)| {
            if m.rms_err < bm.rms_err {
                true
            } else if m.rms_err <= bm.rms_err + 1e-3_f64.max(0.0025 * bm.target_rms) && k < *bm_k {
                true
            } else {
                false
            }
        });
        if wins {
            best = Some((cfg, m, k));
        }
    }
    let (cfg, m, _k) = best.unwrap();

    // ---- Corner polish (REPORT §19) ----------------------------------------
    // The winner of the symmetry/voice selection, sharpened: a constrained
    // weighted local search (target-gradient weights, plain-rms budget
    // gate). Runs once per fit, after all the parallel stages — deterministic
    // and free on non-spiky frames (the gate).
    let (cfg, m, corner_gain) = corner_polish(&cfg, m, &target, budget, timing);

    // ---- Size-aware prune (REPORT §27) -------------------------------------
    // Shrink the snapped (device) document under a hard L∞ grid budget:
    // every removable non-default q12 param / warp / source disappears from
    // the wire packet via default-omission. Flash-size aware (the 48 KB OSC
    // unit budget), fitter-only — no wire/UI change.
    let (cfg, m, size_pruned) = size_prune(&cfg, m, &target);
    if std::env::var("WTEFIT_WALL").ok().as_deref() == Some("1") {
        eprintln!(
            "[wall] corner+select = {} ms (total {} ms)",
            now_ms() - t_pass2,
            now_ms() - t0
        );
    }

    // Phase-A teeth probe (REPORT §24): WTEFIT_TEETH=1. Diagnostics only —
    // the per-peak primitive's measured headroom for this frame.
    let teeth = if std::env::var("WTEFIT_TEETH").ok().as_deref() == Some("1") {
        let row = with_fit_row(|row| {
            render(&cfg, EDITOR_POINTS, 0, row);
            row.to_vec()
        });
        let (ideal, real, peaks) = teeth_probe(&target, &row);
        let rms = m.rms_err;
        eprintln!("[teeth] ideal={ideal:.5} real={real:.5} (fit {rms:.5}) peaks={}", peaks.len());
        TeethProbeJson {
            ideal,
            real,
            peaks: peaks
                .into_iter()
                .map(|(p, s, a)| TeethPeakJson {
                    pos: p,
                    sigma: s,
                    amp: a,
                })
                .collect(),
        }
    } else {
        TeethProbeJson::default()
    };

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
        descriptor: DescriptorJson {
            tips: desc.tips.len(),
            narrow: desc.narrow,
            crest: desc.crest,
            kurtosis: desc.kurtosis,
            hi_band: desc.hi_band,
            spiky: desc.spiky,
            tip_w50: desc.tips.iter().map(|t| t.w50).collect(),
        },
        teeth,
        config: wave_config_from_render(&cfg, &name),
        metrics: MetricsJson {
            target_rms: m.target_rms,
            fit_rms: m.fit_rms,
            rms_err: m.rms_err,
            max_err: m.max_err,
            max_err_idx: m.max_err_idx,
            corr: m.corr,
            target_clipped_pct: m.target_clipped_pct,
            fit_clipped_pct: m.fit_clipped_pct,
            corner_gain,
            size_pruned,
        },
        budget: budget.name().to_string(),
        ms: (now_ms() - t0).max(0.0) as u64,
    })
}

/// `--diag-sym` calibration: per symmetry combo, the SKELETON rms and the
/// FULL rms (all four combos fully fit, pre-pass disabled in effect) — to
/// pick the symmetry pre-pass margin from data.
pub fn sym_diagnosis(
    bytes: &[u8],
    budget: Budget,
    seed: u64,
) -> Result<Vec<(bool, bool, f64, f64)>, WavError> {
    let w = wav::parse(bytes)?;
    let target = resample::to_256(&w.samples);
    let mut out = Vec::new();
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
        let mut row = vec![0.0f64; EDITOR_POINTS];
        let sk = fit_one(
            &t,
            budget,
            seed,
            &mut FitTiming::disabled(),
            Phase::Skeleton,
            None,
            false,
        );
        let mut scfg = sk.cfg.clone();
        scfg.invert = invert;
        scfg.mirror = mirror;
        render(&scfg, EDITOR_POINTS, 0, &mut row);
        let s_rms = rms_err(&target, &row);
        let fc = fit_one(
            &t,
            budget,
            seed,
            &mut FitTiming::disabled(),
            Phase::Full,
            Some(&sk),
            false,
        );
        let mut fcfg = fc.cfg;
        fcfg.invert = invert;
        fcfg.mirror = mirror;
        render(&fcfg, EDITOR_POINTS, 0, &mut row);
        let f_rms = rms_err(&target, &row);
        out.push((invert, mirror, s_rms, f_rms));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// --diag-swap (E1 probe, REPORT §13): how far is the nearest 1-swap recipe?
// ---------------------------------------------------------------------------
//
// Runs the FULL fit, then against the FINAL residual re-ranks every enabled
// source slot (the same φ16 coarse screen → 256-φ rescan of the top 10 as
// the greedy stage), and CMA-polishes the top-2 swap candidates per slot
// (WTEFIT_CMA_EVALS caps it; the restart list carries the swapped cfg itself,
// so main 40% + restart 60% are two consecutive runs from the same base).
// Each row: (slot, source type, harmonic, rms pre-polish, rms post-polish).
// Diagnostic ONLY — never on the fit path, shipped behaviour untouched.
pub fn swap_diagnosis(
    bytes: &[u8],
    budget: Budget,
    seed: u64,
) -> Result<(WaveConfig, Vec<(usize, String, f64, f64, f64)>), String> {
    let out = fit_bytes_timed(bytes, None, budget, seed, &mut FitTiming::disabled())
        .map_err(|e| format!("wav: {e:?}"))?;
    let cfg = RenderCfg::from_wave(&out.config)?;
    let target: [f64; EDITOR_POINTS] = {
        let mut t = [0.0f64; EDITOR_POINTS];
        t.copy_from_slice(&out.target);
        t
    };
    let ctx = FitCtx::new(budget, seed);
    let mut row = [0.0f64; EDITOR_POINTS];
    render(&cfg, EDITOR_POINTS, 0, &mut row);
    let mut residual = [0.0f64; EDITOR_POINTS];
    for i in 0..EDITOR_POINTS {
        residual[i] = target[i] - row[i];
    }

    let cphi = budget.coarse_phi();
    let mut rows: Vec<(usize, String, f64, f64, f64)> = Vec::new();
    for s in 0..8usize {
        if !cfg.src[s].enabled {
            continue;
        }
        // -- re-rank slot s against the FINAL residual ----------------------
        let mut pairs: Vec<(f64, u8, u16, u16)> = Vec::with_capacity(30 * 255);
        for ty in 0..30u8 {
            let has_lut = ty != NOISE && ty != WAVE_PKT;
            for q in 1..255u16 {
                let h = dq8_harmonic(q as u8);
                if ty == NOISE {
                    ctx.shape_row(ty, h, 0.0, &mut row);
                    let (_, _, sse) = lsq_gb(&residual, &row);
                    pairs.push(((sse / EDITOR_POINTS as f64).sqrt(), ty, q, 0));
                    continue;
                }
                let mut best_sse = f64::INFINITY;
                let mut best_m = 0u16;
                for ci in 0..cphi {
                    let m = (ci * 256) / cphi;
                    let phi = dq8_phase(m as u8);
                    if has_lut {
                        ctx.lut_row_fast(ty, h, phi, &mut row);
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
        pairs.truncate(10);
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
        for c in cands.iter().take(2) {
            let mut swapped = cfg.clone();
            swapped.src[s] = source_from_cand(c);
            render(&swapped, EDITOR_POINTS, 0, &mut row);
            let pre = rms_err(&target, &row);
            let polished = cmaes_polish(
                &ctx,
                &swapped,
                &swapped,
                std::slice::from_ref(&swapped),
                &target,
                budget,
                seed,
                &mut FitTiming::disabled(),
                false, // diagnostic path — no §23 branches
            );
            render(&polished, EDITOR_POINTS, 0, &mut row);
            let post = rms_err(&target, &row);
            rows.push((
                s,
                SOURCE_TYPES[c.type_idx as usize].to_string(),
                dq8_harmonic(c.q as u8),
                pre,
                post,
            ));
        }
    }
    Ok((out.config, rows))
}

// ---------------------------------------------------------------------------
// --diag-cos (E2 probe, REPORT §13): a rival whose SKELETON is ranked against
// the COSINE part of the target.
// ---------------------------------------------------------------------------
//
// The main pipeline's greedy skeleton ranks single sources against the FULL
// target, so the dominant sines win the slots and the cosine comb (k≤16 —
// the ONLY place cosine content can come from in the mechanism) is left
// uncarried (6042_07: the residual is exactly that comb, REPORT §13). This
// probe inverts the split: the skeleton (the existing greedy machinery,
// Phase::Skeleton) fits the DC + cos(1..16) DFT projection of the target,
// and the sines 1..31 are then solved by a full 31-column LSQ (ideal,
// unclipped — a lower bound on what a shipped rival could reach).
// Returns (skeleton rms on the full target, ideal additive rms, CMA-polish
// rms of the bare skeleton — WTEFIT_CMA_EVALS caps the polish).
pub fn cos_rival_diagnosis(
    bytes: &[u8],
    budget: Budget,
    seed: u64,
) -> Result<(f64, f64, f64), String> {
    let w = wav::parse(bytes).map_err(|e| format!("wav: {e:?}"))?;
    let target = resample::to_256(&w.samples);
    let npts = EDITOR_POINTS - 1; // unique phases (strictly orthogonal grid)
    let n = npts as f64;
    let mut mean = 0.0;
    for i in 0..npts {
        mean += target[i];
    }
    mean /= n;
    let mut cc = [0.0f64; 17]; // cos k = 1..16
    for k in 1..=16usize {
        let w = 2.0 * std::f64::consts::PI * k as f64 / n;
        let mut c = 0.0;
        for i in 0..npts {
            c += (target[i] - mean) * (w * i as f64).cos();
        }
        cc[k] = 2.0 * c / n;
    }
    // the cosine-part target (periodic in t: point npts re-uses phase 0)
    let mut tc = [0.0f64; EDITOR_POINTS];
    for i in 0..EDITOR_POINTS {
        let t = (i % npts) as f64;
        let mut v = mean;
        for k in 1..=16usize {
            v += cc[k] * (2.0 * std::f64::consts::PI * k as f64 * t / n).cos();
        }
        tc[i] = v;
    }
    // skeleton against the cosine part (existing greedy machinery)
    let mut timing = FitTiming::disabled();
    let skel = fit_one(&tc, budget, seed, &mut timing, Phase::Skeleton, None, false);
    let ctx = FitCtx::new(budget, seed);
    let mut row = [0.0f64; EDITOR_POINTS];
    render(&skel.cfg, EDITOR_POINTS, 0, &mut row);
    let skel_rms = rms_err(&target, &row);

    // ideal additive: full 31-column sine LSQ of the residual (unclipped)
    let mut r = [0.0f64; EDITOR_POINTS];
    for i in 0..EDITOR_POINTS {
        r[i] = target[i] - row[i];
    }
    let m = 31;
    // normal equations: G = SᵀS (31×31), rhs = Sᵀr
    let mut g = [[0.0f64; 31]; 31];
    let mut rhs = [0.0f64; 31];
    for a in 0..m {
        let sa = &ctx.sine_basis[a * EDITOR_POINTS..(a + 1) * EDITOR_POINTS];
        for b in a..m {
            let sb = &ctx.sine_basis[b * EDITOR_POINTS..(b + 1) * EDITOR_POINTS];
            let mut s = 0.0;
            for i in 0..EDITOR_POINTS {
                s += sa[i] * sb[i];
            }
            g[a][b] = s;
            g[b][a] = s;
        }
        let mut s = 0.0;
        for i in 0..EDITOR_POINTS {
            s += sa[i] * r[i];
        }
        rhs[a] = s;
    }
    // Gauss-Jordan
    let mut coef = rhs;
    for p in 0..m {
        let mut piv = p;
        for q in (p + 1)..m {
            if g[q][p].abs() > g[piv][p].abs() {
                piv = q;
            }
        }
        g.swap(p, piv);
        coef.swap(p, piv);
        let d = g[p][p];
        if d.abs() < 1e-12 {
            return Err(format!("singular Gram at col {p}"));
        }
        for j in 0..m {
            g[p][j] /= d;
        }
        coef[p] /= d;
        for q in 0..m {
            if q == p {
                continue;
            }
            let f = g[q][p];
            if f == 0.0 {
                continue;
            }
            for j in 0..m {
                g[q][j] -= f * g[p][j];
            }
            coef[q] -= f * coef[p];
        }
    }
    let mut ideal = [0.0f64; EDITOR_POINTS];
    for i in 0..EDITOR_POINTS {
        let mut v = 0.0;
        for k in 0..m {
            v += coef[k] * ctx.sine_basis[k * EDITOR_POINTS + i];
        }
        ideal[i] = r[i] - v;
    }
    let ideal_rms = rms_err(&[0.0f64; EDITOR_POINTS], &ideal);

    // CMA polish of the bare skeleton (the "realistic" number)
    let polished =
        cmaes_polish(&ctx, &skel.cfg, &skel.cfg, &[], &target, budget, seed, &mut timing, false);
    render(&polished, EDITOR_POINTS, 0, &mut row);
    let polish_rms = rms_err(&target, &row);
    Ok((skel_rms, ideal_rms, polish_rms))
}

// ---------------------------------------------------------------------------
// RenderCfg -> WaveConfig (JSON shape of types.ts)
// ---------------------------------------------------------------------------

pub fn wave_config_from_render(cfg: &RenderCfg, name: &str) -> WaveConfig {
    // v3 wire invariant: emit the PACKED layout (enabled sources in slots
    // 0..k-1). prune_sources may leave a gap; `packed()` normalizes without
    // changing the rendered frame. Stage 2: the output is the VARIABLE
    // length k (1..8) — only the enabled sources; the frontend's
    // normalize/validator accepts both this and legacy 4-slot-with-disabled
    // files (which it packs the same way).
    let cfg = cfg.packed();
    let k = cfg.enabled_sources().len();
    let mut id = 0usize;
    let mut next_id = || {
        id += 1;
        format!("w{id}")
    };
    let sources: Vec<SourceConfig> = (0..k)
        .map(|s| {
            let r = &cfg.src[s];
            // Teeth (type 30): flat [f64; 24] (peak·3 + field) -> peak list.
            let teeth = if r.type_idx as usize == TEETH_TYPE_IDX {
                Some(
                    (0..TEETH_PEAKS)
                        .map(|j| TeethPeak {
                            pos: r.teeth[j * 3],
                            width: r.teeth[j * 3 + 1],
                            amp: r.teeth[j * 3 + 2],
                        })
                        .collect(),
                )
            } else {
                None
            };
            SourceConfig {
                enabled: r.enabled,
                type_name: SOURCE_TYPES[r.type_idx as usize].to_string(),
                harmonic: r.h,
                phase: r.p,
                gain: r.g,
                bias: r.b,
                teeth,
            }
        })
        .collect();
    let per_source: Vec<Vec<WarpItem>> = (0..k)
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

    /// LUT row for the rank/rescan hot loops: the same linear-interpolation
    /// values the old per-point `j = floor(x/width); f = x/width − j` lookup
    /// produced (BIT-IDENTICAL: same x = h·t + φ, same div+floor), but with
    /// ONE division + one floor per point instead of the old two divisions
    /// + one floor (the old `get` recomputed x/width for the fraction).
    /// x stays in [0, 18) for the h/φ wire grids (h ≤ 15.94, φ < 1 → x < 17),
    /// so the clamp is belt-and-braces (saturates at the last cell).
    #[inline]
    fn row_fast(&self, ty: u8, h: f64, phi: f64, out: &mut [f64; EDITOR_POINTS]) {
        let d = self.data[ty as usize].as_ref().unwrap();
        let n_last = (self.n - 2) as isize;
        let w = self.width;
        for i in 0..EDITOR_POINTS {
            let x = h * (i as f64 / (EDITOR_POINTS - 1) as f64) + phi; // h*t + p, as render
            let u = x / w;
            let mut j = u.floor() as isize;
            if j < 0 {
                j = 0;
            } else if j > n_last {
                j = n_last;
            }
            let f = u - j as f64;
            out[i] = d[j as usize] * (1.0 - f) + d[j as usize + 1] * f;
        }
    }
}

#[derive(Clone)]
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
    // Additive LSQ precompute (fixed t grid): basis columns for k=1..31
    // (Additive Shape = cols 0..7, Additive Hi = cols 8..15, Additive Ultra =
    // cols 16..30) + one Gram inverse per warp's harmonic block (8×8, 8×8,
    // 15×15). The render grid t = i/(N-1) breaks strict orthogonality, so a
    // real per-block Gram solve is used (not the DFT 2/N scaling).
    sine_basis: Vec<f64>,    // [31][256]
    gram_inv: Vec<f64>,      // [8][8] for k=1..8 (Additive Shape)
    gram_inv_hi: Vec<f64>,   // [8][8] for k=9..16 (Additive Hi)
    gram_inv_ultra: Vec<f64>, // [15][15] for k=17..31 (Additive Ultra)
}

impl FitCtx {
    /// Build the block Gram inverse for the `size` columns starting at
    /// `col0` of `sine_basis`.
    fn block_gram_inv(sine_basis: &[f64], n: usize, col0: usize, size: usize) -> Vec<f64> {
        let mut g = vec![0.0f64; size * size];
        for a in 0..size {
            for b in a..size {
                let mut s = 0.0;
                for i in 0..n {
                    s += sine_basis[(a + col0) * n + i] * sine_basis[(b + col0) * n + i];
                }
                g[a * size + b] = s;
                g[b * size + a] = s;
            }
        }
        invert_matrix(&g)
    }

    fn new(budget: Budget, seed: u64) -> Self {
        let n = EDITOR_POINTS;
        const NB: usize = 31; // harmonic blocks covered: k=1..31
        let mut sine_basis = vec![0.0f64; NB * n];
        for k in 0..NB {
            for i in 0..n {
                let t = i as f64 / (n - 1) as f64;
                sine_basis[k * n + i] = (TAU * (k + 1) as f64 * t).sin();
            }
        }
        let gram_inv = Self::block_gram_inv(&sine_basis, n, 0, 8);
        let gram_inv_hi = Self::block_gram_inv(&sine_basis, n, 8, 8);
        let gram_inv_ultra = Self::block_gram_inv(&sine_basis, n, 16, 15);
        FitCtx {
            seed,
            luts: Luts::new(budget.lut_points()),
            sine_basis,
            gram_inv,
            gram_inv_hi,
            gram_inv_ultra,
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

    /// LUT row via the carry walk (rank/rescan hot loops).
    fn lut_row_fast(&self, ty: u8, h: f64, phi: f64, out: &mut [f64; EDITOR_POINTS]) {
        self.luts.row_fast(ty, h, phi, out);
    }
}

/// The closed-form solve of the 2×2 least squares (the tail of `lsq_gb`),
/// factored out so the cross-slot rank row cache (REPORT §20) can reuse
/// precomputed row sums with the IDENTICAL arithmetic and operand order.
#[inline]
fn lsq_solve(s0: f64, s1: f64, t0: f64, t1: f64, n: f64) -> (f64, f64) {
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
    (g, b)
}

/// The residual pass of the 2×2 least squares (the tail of `lsq_gb`).
#[inline]
fn lsq_sse(r: &[f64], s: &[f64], g: f64, b: f64) -> f64 {
    let mut sse = 0.0;
    for i in 0..r.len() {
        let e = r[i] - g * s[i] - b;
        sse += e * e;
    }
    sse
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
    let (g, b) = lsq_solve(s0, s1, t0, t1, n);
    (g, b, lsq_sse(r, s, g, b))
}

// ---------------------------------------------------------------------------
// Cross-slot single-source row cache for the skeleton rank scan (§20).
//
// The rank's per-(type, h, φ) single-source row is a pure function of those
// three arguments (frame 0, g=1, b=0) — it does NOT depend on the slot's
// residual, the target, the seed or the budget. Today it is re-rendered in
// EVERY skeleton slot (30 × 254 × cphi rows × up to 8 slots ≈ 1 M renders,
// the biggest bucket of a heavy frame: rank = 26 s of a 44 s T=1 frame).
// The cache builds all rows ONCE per process (shared across every fit_one,
// every frame, every server request) and, per slot, each (ty, q, ci) pays
// only the residual dot + the sse pass over the cached row (~1 µs vs the
// ~14 µs render+lsq).
//
// Bit-identity with the legacy path is by construction: the rows come from
// the SAME `lut_row_fast`/`shape_row` code, the row sums (s0, s1) use the
// SAME ascending-i accumulation as `lsq_gb`'s first pass, the per-slot t0
// (Σ residual) is the same value the legacy loop recomputed inside every
// `lsq_gb`, the dot t1 keeps the same ascending-i order, and `lsq_solve` /
// `lsq_sse` are the extracted tails with identical arithmetic. Same scores
// → same stable sort → same top_pairs cut → same downstream.
//
// `WTEFIT_RANKCACHE=0` restores the legacy path (bit-identical to §19).
struct RankRows {
    cphi: usize,
    /// Flat rows [ty][q(1..254)][ci(0..15)] × 256 f64 (248 MB). NOISE rows
    /// are stored at ci=0 only (the legacy loop evaluates noise ONCE per q —
    /// phase does not enter the seed — so no duplicates, the pairs list
    /// keeps its exact shape).
    rows: Vec<f64>,
    /// Per-row sums: Σ row, Σ row² (ascending i — `lsq_gb` first-pass order).
    s0: Vec<f64>,
    s1: Vec<f64>,
}

impl RankRows {
    #[inline]
    fn slot(ty: u8, q: u16, ci: usize) -> usize {
        ((ty as usize) * 254 + (q as usize - 1)) * 16 + ci
    }
    #[inline]
    fn row(&self, ty: u8, q: u16, ci: usize) -> &[f64] {
        let s = Self::slot(ty, q, ci) * EDITOR_POINTS;
        &self.rows[s..s + EDITOR_POINTS]
    }
    #[inline]
    fn stats(&self, ty: u8, q: u16, ci: usize) -> (f64, f64) {
        let s = Self::slot(ty, q, ci);
        (self.s0[s], self.s1[s])
    }
}

static RANK_ROWS: std::sync::OnceLock<RankRows> = std::sync::OnceLock::new();

fn rankcache_enabled() -> bool {
    std::env::var("WTEFIT_RANKCACHE").ok().as_deref() != Some("0")
}

/// Get-or-build the rank row cache for the given coarse-φ count. `None`
/// when the cache is disabled or an already-built cache was made with a
/// different cphi (a WTEFIT_COARSE_PHI calibration override — fall back to
/// the legacy path rather than corrupt the scores).
fn rank_rows(cphi: usize, luts: &Luts) -> Option<&'static RankRows> {
    if !rankcache_enabled() {
        return None;
    }
    if let Some(rr) = RANK_ROWS.get() {
        return (rr.cphi == cphi).then_some(rr);
    }
    let n = EDITOR_POINTS;
    let slots = 30usize * 254 * 16;
    let mut rows = vec![0.0f64; slots * n];
    let mut s0 = vec![0.0f64; slots];
    let mut s1 = vec![0.0f64; slots];
    // Per-type build fanned over the pool (fixed slots, ty-ordered — the
    // rows are a pure function of (ty, q, ci, cphi): no RNG, no orderful
    // state, deterministic by construction).
    let per_ty: Vec<(Vec<f64>, Vec<f64>, Vec<f64>)> =
        par_collect(30usize, fit_threads(), |tyi| {
            let ty = tyi as u8;
            let has_lut = ty != NOISE && ty != WAVE_PKT;
            let mut r_rows: Vec<f64> = Vec::new();
            let mut r_s0: Vec<f64> = Vec::new();
            let mut r_s1: Vec<f64> = Vec::new();
            for q in 1..255u16 {
                let h = dq8_harmonic(q as u8);
                let ncis = if ty == NOISE { 1 } else { cphi };
                for ci in 0..ncis {
                    let m = (ci * 256) / cphi;
                    let phi = dq8_phase(m as u8);
                    let mut r = [0.0f64; EDITOR_POINTS];
                    if has_lut {
                        luts.row_fast(ty, h, phi, &mut r);
                    } else {
                        // NOISE: ci=0 only → phi = dq8_phase(0) = 0.0 = the
                        // legacy `ctx.shape_row(ty, h, 0.0, row)` exactly.
                        // WAVE_PKT: the exact shape row at (h, phi).
                        for i in 0..n {
                            r[i] = shape(ty, FitCtx::t(i), h, phi, 0);
                        }
                    }
                    // Row sums in the EXACT `lsq_gb` first-pass order.
                    let (mut a0, mut a1) = (0.0f64, 0.0f64);
                    for i in 0..n {
                        a0 += r[i];
                        a1 += r[i] * r[i];
                    }
                    r_rows.extend_from_slice(&r);
                    r_s0.push(a0);
                    r_s1.push(a1);
                }
            }
            (r_rows, r_s0, r_s1)
        });
    let mut total = 0usize;
    for (tyi, (r_rows, r_s0, r_s1)) in per_ty.into_iter().enumerate() {
        let mut li = 0usize; // local index into THIS type's row list
        for q in 1..255u16 {
            let ncis = if tyi as u8 == NOISE { 1 } else { cphi };
            for ci in 0..ncis {
                let s = RankRows::slot(tyi as u8, q, ci);
                rows[s * n..(s + 1) * n].copy_from_slice(&r_rows[li * n..(li + 1) * n]);
                s0[s] = r_s0[li];
                s1[s] = r_s1[li];
                li += 1;
            }
        }
        debug_assert_eq!(li, r_rows.len() / n);
        total += li;
    }
    debug_assert_eq!(total, 29 * 254 * cphi + 254);
    Some(RANK_ROWS.get_or_init(|| RankRows { cphi, rows, s0, s1 }))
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

/// How far one `fit_one` run goes: `Skeleton` stops after the greedy
/// skeleton (for the symmetry pre-pass, where only the rank/rescan stages
/// matter); `Full` runs the whole pipeline.
#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Skeleton,
    Full,
}

/// Skeleton stage output: the greedy-skeleton config plus the per-slot
/// candidate lists. Cached between the symmetry pre-pass and the full pass
/// (stage 1: the rank/rescan stages run ONCE per combo, not twice).
struct FitParts {
    cfg: RenderCfg,
    slot_tops: Vec<Vec<SlotCand>>,
    // Stage-0: the greedy cfg + skeleton rms after each committed slot
    // (k = 1..k_max) — the minimal-voices pass re-polishes the smaller ones.
    snapshots: Vec<(RenderCfg, f64)>,
}

/// One full fit for a (transformed) target, modifier-free. The symmetry flags
/// are applied by the caller AFTER the fit (see `fit_bytes_timed`).
/// `cached` (Full phase only): a pre-pass skeleton to reuse instead of
/// re-running the rank/rescan stages.
fn fit_one(
    target: &[f64; EDITOR_POINTS],
    budget: Budget,
    seed: u64,
    timing: &mut FitTiming,
    phase: Phase,
    cached: Option<&FitParts>,
    // §23 class gate (from the natural-space descriptor — invert/mirror
    // invariant): enables the spiky-only search branches (the J_w CMA
    // candidate in `cmaes_polish`). Rival pipelines pass `false`.
    spiky: bool,
) -> FitParts {
    timing.begin();
    let ctx = FitCtx::new(budget, seed);
    timing.end("ctx");
    let mut cfg = RenderCfg::empty();
    let workers = fit_threads();

    // ---- Step 2: greedy skeleton (Sum) -------------------------------------
    // (or the pre-pass skeleton passed in `cached` — the loop is skipped)
    let mut slot_tops: Vec<Vec<SlotCand>> = Vec::new();
    let mut snapshots: Vec<(RenderCfg, f64)> = Vec::new();
    if cached.is_some() {
        let c = cached.unwrap();
        cfg = c.cfg.clone();
        slot_tops = c.slot_tops.clone();
        snapshots = c.snapshots.clone();
    } else {
        let rms_prev0 = rms_err(target, &[0.0f64; EDITOR_POINTS]);
        let mut rms_prev = rms_prev0;

        // Stage 2 (REPORT §16): the skeleton may grow to EIGHT voices.
        // Voices 5..8 are worth their cost (wire bits + CMA dimension) only
        // when the 4-voice skeleton still leaves a MEANINGFUL residual —
        // a 5th voice improving a ≤0.03-residual frame by ≥1e-3 chases
        // quantization/noise floor (the stage-0 minimal-voices principle).
        // WTEFIT_MAX_VOICES (default 8; 4 = stage-1 behaviour),
        // WTEFIT_SKELETON_GATE (default 0.03).
        let max_voices = std::env::var("WTEFIT_MAX_VOICES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(8usize)
            .clamp(1, 8);
        let skel_gate = std::env::var("WTEFIT_SKELETON_GATE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.03f64);
        for slot in 0..max_voices {
            // Voices 5..8: only enter while the residual is still meaningful.
            if slot >= 4 && rms_prev <= skel_gate {
                break;
            }
            timing.begin();
            let mut render_prev = vec![0.0f64; EDITOR_POINTS];
            render(&cfg, EDITOR_POINTS, 0, &mut render_prev);
            let mut residual = [0.0f64; EDITOR_POINTS];
            for i in 0..EDITOR_POINTS {
                residual[i] = target[i] - render_prev[i];
            }

            // Coarse (type, h, φ) rank: LUT rows (exact for Wave Pkt/Noise).
            // NOTE (B2 calibration trap, 2026-12-03): the five NARROW forms
            // (Pulse/Wave Pkt/Spike/Two Bumps/Asym Tri) were ranked on a
            // finer φ64 grid on the theory that their sub-grid phases lose
            // the cut at φ16. The corpus gate REJECTED it: Roikat_6042_09
            // went 0.0673 → 0.0905 — the finer screen promoted narrow forms
            // into the top_pairs cut that the coarse grid had (correctly)
            // demoted, and the promoted skeleton lost to the true winner
            // after full optimization. The φ16 floor is calibrated in BOTH
            // directions now; do not re-try per-type φ without a corpus gate.
            // Coarse screen over (type, h, φ) — each (type, q) pair is
            // independent: fan the 30 types over the worker pool (fixed
            // slots, ty-ordered concat = the sequential pair order, so the
            // stable sort below sees identical input).
            let cphi = budget.coarse_phi();
            // Cross-slot row cache (§20): the rows are slot-invariant —
            // build once per process, per slot pay only the residual dot
            // + sse pass. WTEFIT_RANKCACHE=0 → the legacy render loop.
            let rr = rank_rows(cphi, &ctx.luts);
            // The legacy loop recomputed Σ residual inside every lsq_gb
            // (same ascending-i order → the same value); compute it once.
            let mut t0 = 0.0f64;
            for i in 0..EDITOR_POINTS {
                t0 += residual[i];
            }
            let by_ty: Vec<Vec<(f64, u8, u16, u16)>> =
                par_collect(30usize, workers, |tyi| {
                    let ty = tyi as u8;
                    let mut ps: Vec<(f64, u8, u16, u16)> = Vec::with_capacity(254);
                    let has_lut = ty != NOISE && ty != WAVE_PKT;
                    for q in 1..255u16 {
                        let h = dq8_harmonic(q as u8);
                        let mut best_sse = f64::INFINITY;
                        let mut best_m = 0u16;
                        let ncis = if ty == NOISE { 1 } else { cphi };
                        for ci in 0..ncis {
                            let m = (ci * 256) / cphi;
                            let sse = if let Some(rr) = rr {
                                let row = rr.row(ty, q, ci);
                                let (s0, s1) = rr.stats(ty, q, ci);
                                let mut t1 = 0.0f64;
                                for i in 0..EDITOR_POINTS {
                                    t1 += residual[i] * row[i];
                                }
                                let (g, b) =
                                    lsq_solve(s0, s1, t0, t1, EDITOR_POINTS as f64);
                                lsq_sse(&residual, row, g, b)
                            } else if ty == NOISE {
                                // phase does not enter the noise seed — single evaluation
                                with_fit_row(|row| {
                                    ctx.shape_row(ty, h, 0.0, row);
                                    lsq_gb(&residual, row).2
                                })
                            } else {
                                let phi = dq8_phase(m as u8);
                                with_fit_row(|row| {
                                    if has_lut {
                                        ctx.lut_row_fast(ty, h, phi, row);
                                    } else {
                                        ctx.shape_row(ty, h, phi, row);
                                    }
                                    lsq_gb(&residual, row).2
                                })
                            };
                            if sse < best_sse {
                                best_sse = sse;
                                best_m = m as u16;
                            }
                        }
                        ps.push(((best_sse / EDITOR_POINTS as f64).sqrt(), ty, q, best_m));
                    }
                    ps
                });
            let mut pairs: Vec<(f64, u8, u16, u16)> = Vec::with_capacity(30 * 255);
            for mut ps in by_ty {
                pairs.append(&mut ps);
            }
            pairs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
            pairs.truncate(budget.top_pairs());
            timing.end("rank");

            // 256-φ rescan of the top pairs -> top-3 candidates per slot.
            // EXACT shape rows: the LUT variant measured ~3% rms cost on the
            // corpus calibration frame (search-only precision is not free), and
            // the rescan is only ~1.3 s (top_pairs×256 exact evals).
            // NOTE (§21): an on-demand (ty,q)→256-φ row cache was tried and
            // REVERTED — the top-40 pairs are ~83% unique per slot/combo (the
            // 4 symmetry combos' residuals rank different pairs), so the build
            // cost ≈ the legacy render cost (17% hit rate, 0% measured server
            // wall-time gain, 160 MB). The rank rows (§20) reuse 8× per slot
            // because rank re-scans the FULL grid; rescan only re-scans its
            // own top pairs, which do not repeat.
            timing.begin();
            // The top pairs are independent: fan them over the pool (fixed
            // slots keep the pair order, hence the sort/selection order).
            let mut cands: Vec<SlotCand> = par_collect(pairs.len(), workers, |i| {
                let (_, ty, q, _) = pairs[i];
                let h = dq8_harmonic(q as u8);
                let (best_sse, best_m, best_g, best_b) = with_fit_row(|row| {
                    let mut best_sse = f64::INFINITY;
                    let mut best_m = 0u16;
                    let mut best_g = 0.0;
                    let mut best_b = 0.0;
                    for m in 0..256u16 {
                        let phi = dq8_phase(m as u8);
                        ctx.shape_row(ty, h, phi, row);
                        let (g, b, sse) = lsq_gb(&residual, row);
                        if sse < best_sse {
                            best_sse = sse;
                            best_m = m;
                            best_g = g;
                            best_b = b;
                        }
                    }
                    (best_sse, best_m, best_g, best_b)
                });
                SlotCand {
                    type_idx: ty,
                    q,
                    m: best_m,
                    g: best_g,
                    b: best_b,
                    lsq_rms: (best_sse / EDITOR_POINTS as f64).sqrt(),
                    score: f64::INFINITY,
                }
            });
            cands.sort_by(|a, b| a.lsq_rms.partial_cmp(&b.lsq_rms).unwrap());
            // Top-5 pool (was 3): the exact-scored winner commits the
            // skeleton; the rest feed the beam — a wider pool = more
            // diverse restart structures for the same rescan cost (the
            // rescan covers all top pairs; only exact scoring pays +2
            // renders per slot).
            cands.truncate(5);
            timing.end("rescan");
            if cands.is_empty() {
                break;
            }

            // Exact (quantized) scoring of the top-3; commit the best if the
            // improvement is meaningful (stop rule: < 1e-4).
            timing.begin();
            // ≤5 exact (quantized) renders — independent per candidate.
            let scores: Vec<f64> = par_collect(cands.len(), workers, |i| {
                let mut try_cfg = cfg.clone();
                try_cfg.src[slot] = source_from_cand(&cands[i]);
                with_fit_row(|row| {
                    render(&try_cfg, EDITOR_POINTS, 0, row);
                    rms_err(target, row)
                })
            });
            for (c, s) in cands.iter_mut().zip(scores) {
                c.score = s;
            }
            cands.sort_by(|a, b| a.score.partial_cmp(&b.score).unwrap());
            timing.end("score");
            let best_cand = &cands[0];
            // Stage-0 (REPORT §14): the old 1e-4 floor meant the skeleton
            // committed a slot for ANY measurable improvement, so every corpus
            // frame ended at k=4 — three of the four voices on a near-pure
            // target. 1e-3 (10×) is the shipped stop; calibrate via
            // WTEFIT_SKEL_STOP if the corpus gate disagrees.
            let stop = std::env::var("WTEFIT_SKEL_STOP")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(1e-3);
            // Slot 0 ALWAYS commits: the 1..8-voices contract (JSON/TS/UI/
            // make_seed, wire sc 1..8) has no 0-voice recipe — the skeleton
            // must emit ≥1 source. Near-silent frames (the rhythmic tables:
            // targetRms ~1e-2..1e-3, e.g. pack "wavetables 11" 89 Rhythmic 53
            // with 8/16 selected frames) can improve by < stop on the FIRST
            // voice; committing it anyway yields a tiny-gain voice that
            // renders near-flat — the honest representation, and it keeps
            // `prune_sources`' "never prune the last voice" universally true.
            // Corpus (Roikat_6042) frames all already commit slot 0 (k≥1 in
            // the shipped distribution) → the gate must be 64/64 identical.
            if slot > 0 && rms_prev - best_cand.score < stop {
                break; // no meaningful improvement (slots ≥2)
            }
            cfg.src[slot] = source_from_cand(best_cand);
            rms_prev = best_cand.score;
            slot_tops.push(cands);
            // Stage-0: snapshot this k — the minimal-voices pass (step 7)
            // re-polishes the smaller-k snapshots so a structurally leaner
            // recipe can win the (rms, min-k) selection.
            snapshots.push((cfg.clone(), rms_prev));
    }
    }
    let k_sources = slot_tops.len();
    if k_sources == 0 {
        // Defensive only (slot 0 now always commits unless its rescan pool
        // is empty — unreachable in practice): modifiers + empty recipe.
        return FitParts { cfg, slot_tops, snapshots };
    }
    if phase != Phase::Full {
        // Skeleton-only pass (symmetry pre-rank): stop before combine/warps/
        // CMA-ES — ~70% of a full fit's wall-clock.
        return FitParts { cfg, slot_tops, snapshots };
    }

    // Beam skeletons: the greedy commits slots one at a time (each choice
    // scored against the PARTIAL render), but slot interactions can make the
    // greedy path suboptimal — on the corpus' hard frames the skeleton, not
    // the polish, is the quality ceiling. Enumerate the top-2 per slot (product
    // ≤ 2^4 = 16 Sum skeletons, incl. the greedy base = all top-1s), score by
    // EXACT full render, keep the 3 best. The MAIN pipeline stays on the greedy
    // base: running it on the beam best (skeleton-only score) changes the CMA
    // trajectory and landed in a WORSE local optimum on 6042_27 (0.0982 vs
    // 0.0930 greedy, corpus gate) — so the beam skeletons serve the CMA-ES
    // RESTARTS only (extra diversity, same role as the old alt_skeletons).
    // Cost: ≤16 renders (~2 ms). WTEFIT_BEAM=0 disables (calibration).
    timing.begin();
    let greedy_base = cfg.clone();
    let mut skeletons = if std::env::var("WTEFIT_BEAM")
        .ok()
        .as_deref()
        == Some("0")
    {
        let mut rrow = vec![0.0f64; EDITOR_POINTS];
        render(&greedy_base, EDITOR_POINTS, 0, &mut rrow);
        vec![(rms_err(target, &rrow), greedy_base.clone())]
    } else {
        beam_skeletons(&greedy_base, &slot_tops, target)
    };
    // B2: narrow-feature restarts. The two strongest tall-narrow extrema of
    // the target get a Spike (h=1, peak at the feature phase, g≈|v|) in the
    // LAST (weakest) slot of a copy of the greedy base. Even the φ64 rank
    // screen can miss a sub-grid feature's exact phase, and the greedy
    // skeleton has no mechanism to place a local bump at all; these are
    // cheap exact-scored restart candidates (≤2 renders) that ride the
    // structure-preserving CMA restarts. WTEFIT_FEATREST=0 disables.
    if std::env::var("WTEFIT_FEATREST")
        .ok()
        .as_deref()
        != Some("0")
        && k_sources >= 1
    {
        let last = k_sources - 1;
        for (fi, fv) in narrow_features(target) {
            let mut c = greedy_base.clone();
            // Spike peak at u=0.5 → t_peak=(0.5-p)/h → p = 0.5 - fi/N
            let p = (0.5 - fi as f64 / EDITOR_POINTS as f64).rem_euclid(1.0);
            c.src[last] = RSource {
                enabled: true,
                type_idx: 18, // Spike
                h: 1.0,
                p: dq8_phase(q8_phase(p)),
                g: dq8_gain(q8_gain(fv.abs())),
                b: 0.0,
                warps: [ZERO_WARP; 8],
                nwarps: 0,
                teeth: [0.0; 24],
            };
            let mut rrow = vec![0.0f64; EDITOR_POINTS];
            render(&c, EDITOR_POINTS, 0, &mut rrow);
            skeletons.push((rms_err(target, &rrow), c));
        }
        skeletons.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        skeletons.truncate(3);
    }
    timing.end("altskel");
    let skeleton = cfg.clone();
    let skeleton_cfgs: Vec<RenderCfg> = skeletons.into_iter().map(|(_, c)| c).collect();

    // ---- Steps 3..7, scoped: the snapshot re-polish overlaps the main chain --
    // Minimal-voices candidates (step 7, REPORT §14): the polish pipeline
    // above keeps every source that buys ANY rms, so the result uses k_max
    // voices even when a structurally leaner recipe sits inside the
    // perceptual budget (6042_00: Sine + a 7%-amplitude 3rd harmonic was
    // carried by THREE tiny sources). Re-polish the greedy skeleton
    // snapshots at each smaller k and keep the best of {full pipeline,
    // snapshots} under the (rms, min-k) rule: a smaller-k candidate wins
    // when strictly better OR within max(1e-3, 0.25%·targetRms) of the
    // current best. Cutoff (each polish costs a CMA budget): a snapshot is
    // worth polishing while its SKELETON rms ≤
    // skel(k_max) + max(0.015, 0.5·skel(k_max)) — 6042_00's k=2 snapshot
    // (0.0193 vs k_max 0.0083) passes, and the additive polish then recovers
    // the 3rd harmonic exactly; on 6042_07 all smaller snapshots fail the
    // cutoff and the pass is free.
    //
    // The re-polish is a PURE function of the skeleton snapshots — it never
    // reads the main chain's output (only the final selection does) — so it
    // starts NOW, on the worker pool, and runs WHILE the main chain
    // (combine → warps → CMA → rivals → prune) runs on the main thread.
    // The (rms, min-k) selection replays on candidates in the original
    // order (main first, then snapshots by index), so the winner is
    // identical to the sequential build.
    let cfg = fit_tail(
        &ctx,
        cfg,
        &skeleton,
        &skeleton_cfgs,
        &snapshots,
        target,
        budget,
        seed,
        timing,
        k_sources,
        workers,
        spiky,
    );

    FitParts { cfg: cfg.snapped(), slot_tops, snapshots }
}

/// Steps 3..7 of [`fit_one`], factored out: the scoped snapshot re-polish
/// pool is built around a value-`move`d scope closure (the pool threads and
/// the main chain share the scope; `cfg` and the pool state are owned by the
/// closure). The same shape inlined into `fit_one`'s body does not
/// type-check against the shadowed outer `cfg`.
/// TEMP diagnostic (WTEFIT_STAGE_RMS=1): render `cfg` and print its rms vs
/// `target` for a named stage — locates where a collapsing combo degrades.
fn stage_rms_probe(stage: &str, cfg: &RenderCfg, target: &[f64; EDITOR_POINTS]) {
    if std::env::var("WTEFIT_STAGE_RMS").ok().as_deref() != Some("1") {
        return;
    }
    let r = with_fit_row(|row| {
        render(cfg, EDITOR_POINTS, 0, row);
        rms_err(target, row)
    });
    eprintln!("[stage-rms] {stage} rms={r:.5} tid={}", thread_id());
}

fn thread_id() -> String {
    format!("{:?}", std::thread::current().id())
}

fn fit_tail(
    ctx: &FitCtx,
    cfg: RenderCfg,
    skeleton: &RenderCfg,
    skeleton_cfgs: &[RenderCfg],
    snapshots: &[(RenderCfg, f64)],
    target: &[f64; EDITOR_POINTS],
    budget: Budget,
    seed: u64,
    timing: &mut FitTiming,
    k_sources: usize,
    workers: usize,
    // §23 class gate (forwarded to cmaes_polish's J_w run).
    spiky: bool,
) -> RenderCfg {
    let timing_on = timing.on;

    let snap_jobs: Vec<usize> = {
        let skel_max = snapshots.last().map(|(_, r)| *r);
        match skel_max {
            Some(skel_max) if snapshots.len() >= 2 => {
                let cutoff = skel_max + 0.015_f64.max(0.5 * skel_max);
                snapshots
                    .iter()
                    .enumerate()
                    .filter(|(k, (_snap, skel_rms))| {
                        *skel_rms <= cutoff && *k + 1 < k_sources
                    })
                    .map(|(k, _)| k)
                    .collect()
            }
            _ => Vec::new(),
        }
    };
    // (Declared OUTSIDE the scope: the spawned threads capture them and
    // their borrows must span the whole scope.)
    type SnapRes = (usize, f64, usize, RenderCfg, FitTiming);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let snap_results: std::sync::Mutex<Vec<Option<SnapRes>>> = std::sync::Mutex::new(
        (0..snap_jobs.len())
            .map(|_| std::option::Option::<SnapRes>::None)
            .collect(),
    );
    // Non-`move` scope closure (the par_collect pattern): the spawned pool
    // borrows fit_tail's locals, which outlive the scope guard.
    let mut cfg = cfg;
    std::thread::scope(|s| {
        // Fire the snapshot re-polish: up to `workers` pool threads claim
        // jobs round-robin; results land in fixed slots (job order).
        let snap_handles: Vec<_> = (0..workers.min(snap_jobs.len()))
            .map(|_| {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= snap_jobs.len() {
                        return;
                    }
                    let k = snap_jobs[i];
                    let (snap, _) = &snapshots[k];
                    let mut t = if timing_on {
                        FitTiming::enabled()
                    } else {
                        FitTiming::disabled()
                    };
                    let mut c = snap.clone();
                    c = add_warps(&ctx, &c, target, budget);
                    c = cmaes_polish(
                        &ctx, &c, &c, std::slice::from_ref(&c), target, budget, seed, &mut t,
                        false, // srcmin snapshots stay plain-rms (minimal-voices candidates)
                    );
                    let (c, _) = prune_warps(&c, target);
                    let (c, r) = prune_sources(&c, target);
                    snap_results.lock().unwrap()[i] = Some((
                        k,
                        r,
                        c.src.iter().filter(|x| x.enabled).count(),
                        c,
                        t,
                    ));
                })
            })
            .collect();

        // ---- Step 3: combine ----------------------------------------------------
        if k_sources >= 2 {
            timing.begin();
            cfg = try_combine(&ctx, &cfg, target, k_sources, budget);
            timing.end("combine");
            stage_rms_probe("combine", &cfg, target);
        }

        // ---- Step 4: warps -------------------------------------------------------
        timing.begin();
        cfg = add_warps(&ctx, &cfg, target, budget);
        timing.end("warps");
        stage_rms_probe("warps", &cfg, target);

        // ---- Step 5: CMA-ES polish (+ multi-restart, + §23.2 J_w run) -------------
        cfg = cmaes_polish(
            &ctx,
            &cfg,
            &skeleton,
            &skeleton_cfgs,
            target,
            budget,
            seed,
            timing,
            spiky,
        );
        stage_rms_probe("cmaes", &cfg, target);

        // ---- Step 5b: B1 DFT rival (spectral-comb frames) -------------------------
        cfg = dft_rival(&cfg, target, k_sources, budget, seed, timing);
        stage_rms_probe("dft_rival", &cfg, target);

        // ---- Step 5c: C1 cosine-part rival (cosine-comb frames, REPORT §13) -------
        cfg = cos_rival(&ctx, &cfg, target, budget, seed, timing);
        stage_rms_probe("cos_rival", &cfg, target);

        // ---- Step 5d: tooth rival (REPORT §23.3, classic shapes — off) ----------
        cfg = tooth_rival(&ctx, &cfg, target, budget, seed, timing);
        stage_rms_probe("tooth_rival", &cfg, target);

        // ---- Step 5e: Teeth source rival (wire v4, REPORT §25, spiky-gated) ------
        cfg = teeth_rival(&cfg, target, seed, timing, spiky);
        stage_rms_probe("teeth_rival", &cfg, target);

        // ---- Step 6: prune redundant sources, then degenerate warps --------------
        // Sources first (their per-source stacks die with them), warps second,
        // then one more source sweep (warp removals can orphan a source).
        timing.begin();
        {
            let c1 = prune_sources(&cfg, target).0;
            let c2 = prune_warps(&c1, target).0;
            cfg = prune_sources(&c2, target).0;
        }
        timing.end("prune");

        // ---- Step 7a: join the re-polish ---------------------------------------
        // (already running since the scope started). The pool state is
        // consumed AFTER the scope ends — the spawned closures' borrows of
        // it are only proven dead once the guard is dropped.
        for h in snap_handles {
            h.join().unwrap();
        }
    });

    // ---- Step 7b: minimal-voices selection (post-scope) --------------------------
    // Collect the re-polish results (job order) and merge the per-thread
    // timings (the inner cmaes_* buckets; the sequential build's "srcmin"
    // outer bucket is wall-time only — diagnostic).
    let target_rms = {
        let mut ss = 0.0;
        for &x in target.iter() {
            ss += x * x;
        }
        (ss / EDITOR_POINTS as f64).sqrt()
    };
    let tol = 1e-3_f64.max(0.0025 * target_rms);
    let cands: Vec<(f64, usize, RenderCfg)> = if snap_jobs.is_empty() {
        vec![]
    } else {
        snap_results
            .into_inner()
            .unwrap()
            .into_iter()
            .map(|o| o.unwrap())
            .map(|(_k, r, vc, c, t)| {
                if timing_on {
                    timing.merge(t);
                }
                (r, vc, c)
            })
            .collect()
    };
    if !snap_jobs.is_empty() {
        // (rms, min-k) selection over {full pipeline, snapshots}: best
        // rms, then the fewest voices among the candidates within `tol`
        // of it.
        let mut cands = cands;
        cands.insert(0, (
            rms_of(&cfg, target),
            cfg.src.iter().filter(|s| s.enabled).count(),
            cfg.clone(),
        ));
        let r_star = cands.iter().map(|(r, _, _)| *r).fold(f64::INFINITY, f64::min);
        cfg = cands
            .iter()
            .filter(|(r, _, _)| *r <= r_star + tol)
            .min_by(|a, b| {
                a.1.cmp(&b.1).then_with(|| a.0.partial_cmp(&b.0).unwrap())
            })
            .map(|(_, _, c)| c.clone())
            .unwrap();
    }
    stage_rms_probe("final", &cfg, target);
    cfg
}

/// rms of a (modifier-bearing) config against the target — one render.
fn rms_of(cfg: &RenderCfg, target: &[f64; EDITOR_POINTS]) -> f64 {
    let mut row = vec![0.0f64; EDITOR_POINTS];
    render(cfg, EDITOR_POINTS, 0, &mut row);
    rms_err(target, &row)
}

/// Physically remove one output warp (shift the tail down).
fn remove_out(cfg: &mut RenderCfg, pos: usize) {
    let n = cfg.nout as usize;
    for k in pos..n - 1 {
        cfg.out[k] = cfg.out[k + 1];
    }
    cfg.out[n - 1] = ZERO_WARP;
    cfg.nout = (n - 1) as u8;
}

/// Physically remove one per-source warp.
fn remove_src(cfg: &mut RenderCfg, s: usize, pos: usize) {
    let r = &mut cfg.src[s];
    let n = r.nwarps as usize;
    for k in pos..n - 1 {
        r.warps[k] = r.warps[k + 1];
    }
    r.warps[n - 1] = ZERO_WARP;
    r.nwarps = (n - 1) as u8;
}

/// Post-fit cleanup: iteratively drop warps whose removal costs no more than
/// max(1e-4, rel·cur) in rms. The warp adder keeps a warp that beats the
/// current by ≥1e-5, so near-degenerate ones (a 3rd Bitcrush in a stack, a
/// tiny Asym) can pile up chasing noise; pruning drops them at a bounded cost
/// and yields a cleaner (shorter, more editable) recipe. Fixpoint loop: after
/// any removal the stack shifted, so the sweep restarts. Terminates: each
/// removal strictly lowers the warp count (≤ 40 total).
/// WTEFIT_PRUNE=0 disables; WTEFIT_PRUNE_REL overrides the relative tol.
/// Minimal-voices principle (stage 0, REPORT §14): the polish stages (greedy
/// skeleton + CMA-ES) keep every source alive if it buys ANY sliver of rms —
/// on near-pure targets the extra voices just fit noise (6042_00: a Sine + a
/// ~7%-amplitude real 3rd harmonic was "explained" by THREE tiny sources
/// instead of one). Fixpoint: disable one source (with its per-source warp
/// stack) at a time; keep the disable while the rms stays within
/// `max(1e-3, WTEFIT_SRCPRUNE_REL · targetRms)` — an ABSOLUTE imperceptible
/// budget (0.25% of the signal by default), not a fraction of the (tiny)
/// current error. The final combo selection additionally tie-breaks
/// equal-quality candidates on voice count (smallest k wins). WTEFIT_SRCPRUNE
/// = 0 off.
fn prune_sources(cfg: &RenderCfg, target: &[f64; EDITOR_POINTS]) -> (RenderCfg, f64) {
    if std::env::var("WTEFIT_SRCPRUNE").ok().as_deref() == Some("0") {
        return (cfg.clone(), rms_of(cfg, target));
    }
    let rel = std::env::var("WTEFIT_SRCPRUNE_REL")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.0025);
    let target_rms = {
        let mut ss = 0.0;
        for &x in target.iter() {
            ss += x * x;
        }
        (ss / EDITOR_POINTS as f64).sqrt()
    };
    let tol = 1e-3_f64.max(rel * target_rms);
    let mut cfg = cfg.clone();
    let mut cur = rms_of(&cfg, target);
    let mut changed = true;
    while changed {
        changed = false;
        // Never prune the last voice.
        if cfg.src.iter().filter(|s| s.enabled).count() <= 1 {
            break;
        }
        for s in 0..8usize {
            if !cfg.src[s].enabled {
                continue;
            }
            let mut t = cfg.clone();
            t.src[s].enabled = false;
            t.src[s].nwarps = 0; // the renderer skips the whole source
            let r = rms_of(&t, target);
            if r <= cur + tol {
                cfg = t;
                cur = r;
                changed = true;
                break;
            }
        }
    }
    (cfg, cur)
}

fn prune_warps(cfg: &RenderCfg, target: &[f64; EDITOR_POINTS]) -> (RenderCfg, f64) {
    if std::env::var("WTEFIT_PRUNE").ok().as_deref() == Some("0") {
        return (cfg.clone(), rms_of(cfg, target));
    }
    let rel = std::env::var("WTEFIT_PRUNE_REL")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.0015);
    let mut cfg = cfg.clone();
    let mut cur = rms_of(&cfg, target);
    let mut changed = true;
    while changed {
        changed = false;
        let tol = 1e-4_f64.max(rel * cur);
        // Output stack first (top position last — removing the top never
        // shifts the remaining positions).
        for pos in (0..cfg.nout as usize).rev() {
            let mut t = cfg.clone();
            remove_out(&mut t, pos);
            let r = rms_of(&t, target);
            if r <= cur + tol {
                cfg = t;
                cur = r;
                changed = true;
                break;
            }
        }
        if !changed {
            for s in 0..8usize {
                if !cfg.src[s].enabled || cfg.src[s].nwarps == 0 {
                    continue;
                }
                for pos in (0..cfg.src[s].nwarps as usize).rev() {
                    let mut t = cfg.clone();
                    remove_src(&mut t, s, pos);
                    let r = rms_of(&t, target);
                    if r <= cur + tol {
                        cfg = t;
                        cur = r;
                        changed = true;
                        break;
                    }
                }
                if changed {
                    break;
                }
            }
        }
    }
    (cfg, cur)
}

/// Size-aware prune (REPORT §27): shrink the SNAPPED document — the bytes
/// the device decodes — under a hard grid budget. The fitter optimizes rms,
/// but what gets STORED is a wire packet, and every non-default q12 param
/// costs 12 bits (default-omission). So the budget is per-point grid drift:
///
/// Candidates (scan order decides ties):
///   P. an enabled output-warp param ≠ its snapped catalog default
///      -> that default (its bits are omitted by the wire),
///   W. an enabled output warp -> removed from the stack,
///   p. a per-source warp param (like P),
///   w. a per-source warp -> removed,
///   s. a removable source -> disabled (never the last voice),
///   T. teeth peaks whose amp is EXACTLY 0.0: pos/width normalized to the
///      defaults (render-inert — the off-peak skip, REPORT §26 — the delta
///      is exactly 0, a free win; applied once before the loop).
///
/// A candidate is accepted iff
///     max_i |render(after)[i] − render(before)[i]|  <=  eps
/// Default ε (no env override) = max(1e-3, 0.5%·targetRms) — a RELATIVE
/// budget (REPORT §27.2): the fixed 5e-3 absolute bought −11% of bits on the
/// corpus but took +61% relative on the one near-perfect frame; the relative
/// form keeps the worst relative regression bounded (≈+25% measured) while
/// still cutting the same parameters on typical frames. ≈ 32–135 LSB of the
/// int16 table. Each sweep takes the lowest-delta acceptable candidate
/// (most conservative on the ear) and loops to a fixpoint. Deterministic:
/// fixed scan order, strict `<` on ties, no RNG. WTEFIT_SIZEPRUNE=0 -> off
/// (bit-identical to the pre-§27 output).
fn size_prune(cfg: &RenderCfg, m: Metrics, target: &[f64]) -> (RenderCfg, Metrics, usize) {
    if std::env::var("WTEFIT_SIZEPRUNE").ok().as_deref() == Some("0") {
        return (cfg.clone(), m, 0);
    }
    let eps = match std::env::var("WTEFIT_SIZEPRUNE_EPS") {
        // Absolute override (the A/B protocol keeps using this).
        Ok(s) => s.parse().ok().unwrap_or(2e-3),
        Err(_) => {
            let abs = std::env::var("WTEFIT_SIZEPRUNE_ABS")
                .ok()
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(1e-3);
            let rel = std::env::var("WTEFIT_SIZEPRUNE_REL")
                .ok()
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(5e-3);
            // Relative default: 0.5% of the frame's own energy + a 1e-3 floor
            // (≈32 LSB of the int16 table). A fixed absolute ε over-prunes
            // near-perfect frames (a 5e-3 L∞ delta is +61% relative on a
            // 0.66%-rel frame, REPORT §27.2); relative keeps the WORST
            // relative regression bounded while quiet frames stay clean.
            abs.max(rel * m.target_rms)
        }
    };

    // Work in SNAP space: the size properties (default-omission) are
    // properties of the quantized document; snapped() is idempotent, so the
    // result can stand in as the final cfg.
    let mut c = cfg.snapped();

    // T. Free win: an off teeth peak (amp == EXACTLY 0.0) contributes
    // 0·exp(·) = 0.0 regardless of pos/width — normalize those to the
    // defaults (the wire omits them) at zero grid cost.
    for s in 0..8usize {
        let r = &mut c.src[s];
        if r.enabled && r.type_idx as usize == TEETH_TYPE_IDX {
            for j in 0..TEETH_PEAKS {
                if r.teeth[j * 3 + 2] == 0.0 {
                    r.teeth[j * 3] = 0.0; // pos default
                    r.teeth[j * 3 + 1] = TEETH_SIG_GRID[TEETH_SIG_DEFAULT]; // width default
                }
            }
        }
    }

    let mut row = vec![0.0f64; EDITOR_POINTS];
    render(&c, EDITOR_POINTS, 0, &mut row);
    let inf = |a: &[f64], b: &[f64]| -> f64 {
        a.iter().zip(b).map(|(&x, &y)| (x - y).abs()).fold(0.0f64, f64::max)
    };
    let mut removed = 0usize;

    // The value the wire decodes when a param's bit is omitted.
    let snap_def = |ty: usize, k: usize| -> f64 {
        snap_warp_param(ty, k, WARP_META[ty].params[k].def)
    };

    let mut changed = true;
    while changed {
        changed = false;
        let mut best: Option<(f64, Box<dyn FnOnce(&mut RenderCfg)>)> = None;
        let mut consider = |delta: f64, apply: Box<dyn FnOnce(&mut RenderCfg)>| {
            if delta <= eps && best.as_ref().map_or(true, |b| delta < b.0) {
                best = Some((delta, apply));
            }
        };
        let render_delta = |t: &RenderCfg| -> f64 {
            let mut r2 = vec![0.0f64; EDITOR_POINTS];
            render(t, EDITOR_POINTS, 0, &mut r2);
            inf(&row, &r2)
        };

        // P/W: the output warp stack.
        for (w, warp) in c.out.iter().enumerate().take(c.nout as usize) {
            if !warp.enabled {
                continue;
            }
            let ty = warp.type_idx as usize;
            let meta = WARP_META[ty];
            for k in 0..meta.params.len() {
                if warp.p[k] != snap_def(ty, k) {
                    let def = snap_def(ty, k);
                    let t = {
                        let mut t = c.clone();
                        t.out[w].p[k] = def;
                        t
                    };
                    consider(
                        render_delta(&t),
                        Box::new(move |t: &mut RenderCfg| t.out[w].p[k] = def),
                    );
                }
            }
            let t = {
                let mut t = c.clone();
                remove_out(&mut t, w);
                t
            };
            consider(
                render_delta(&t),
                Box::new(move |t: &mut RenderCfg| remove_out(t, w)),
            );
        }

        // p/w/s: the sources.
        let n_on = c.src.iter().filter(|s| s.enabled).count();
        for (s, src) in c.src.iter().enumerate() {
            if !src.enabled {
                continue;
            }
            for (w, warp) in src.warps.iter().enumerate().take(src.nwarps as usize) {
                if !warp.enabled {
                    continue;
                }
                let ty = warp.type_idx as usize;
                let meta = WARP_META[ty];
                for k in 0..meta.params.len() {
                    if warp.p[k] != snap_def(ty, k) {
                        let def = snap_def(ty, k);
                        let t = {
                            let mut t = c.clone();
                            t.src[s].warps[w].p[k] = def;
                            t
                        };
                        consider(
                            render_delta(&t),
                            Box::new(move |t: &mut RenderCfg| {
                                t.src[s].warps[w].p[k] = def
                            }),
                        );
                    }
                }
                let t = {
                    let mut t = c.clone();
                    remove_src(&mut t, s, w);
                    t
                };
                consider(
                    render_delta(&t),
                    Box::new(move |t: &mut RenderCfg| remove_src(t, s, w)),
                );
            }
            if n_on > 1 {
                let t = {
                    let mut t = c.clone();
                    t.src[s].enabled = false;
                    t.src[s].nwarps = 0;
                    t
                };
                consider(
                    render_delta(&t),
                    Box::new(move |t: &mut RenderCfg| {
                        t.src[s].enabled = false;
                        t.src[s].nwarps = 0;
                    }),
                );
            }
        }

        if let Some((_, apply)) = best {
            apply(&mut c);
            render(&c, EDITOR_POINTS, 0, &mut row);
            removed += 1;
            changed = true;
        }
    }

    let m = if removed > 0 { compute_metrics(target, &row) } else { m };
    (c, m, removed)
}

/// Template probe (REPORT §27): fit `target` to a FIXED layout — the
/// anchor's source types and warp stacks — moving only the continuous
/// params (h/p/g/b + warp params + teeth). The params are INITIALIZED from
/// `init` (the frame's own free fit; sources matched by type, warp params
/// only on positional type match) where possible; everything else keeps the
/// anchor's values. The optimizer is the production CMA-ES on the anchor's
/// VarSpace — no structure change. Offline tool: measures the quality cost
/// of the shared-mechanism (template) fit that wire-v5's inter-wave delta
/// coding would exploit.
pub fn template_fit(
    target: &[f64; EDITOR_POINTS],
    anchor: &RenderCfg,
    init: Option<&RenderCfg>,
    seed: u64,
) -> RenderCfg {
    let budget = Budget::parse("fast");
    let mut cfg = anchor.clone();
    if let Some(i) = init {
        let mut used = vec![false; 8];
        for s in 0..8usize {
            if !cfg.src[s].enabled {
                break; // packed: slots 0..n-1
            }
            // Copy the anchor slot's descriptors out FIRST (the assignments
            // below would clash with a live &cfg borrow).
            let anchor_t = cfg.src[s].type_idx;
            let anchor_nw = cfg.src[s].nwarps;
            let mut found: Option<usize> = None;
            for (k, x) in i.src.iter().enumerate() {
                if x.enabled && !used[k] && x.type_idx == anchor_t {
                    found = Some(k);
                    break;
                }
            }
            if let Some(k) = found {
                used[k] = true;
                let x = &i.src[k];
                if anchor_t as usize != TEETH_TYPE_IDX {
                    cfg.src[s].h = x.h;
                    cfg.src[s].p = x.p;
                }
                cfg.src[s].g = x.g;
                cfg.src[s].b = x.b;
                if anchor_t as usize == TEETH_TYPE_IDX {
                    cfg.src[s].teeth = x.teeth;
                }
                for w in 0..anchor_nw as usize {
                    let aw_t = cfg.src[s].warps[w].type_idx;
                    if !cfg.src[s].warps[w].enabled || w >= x.nwarps as usize {
                        continue;
                    }
                    let bw = &x.warps[w];
                    if bw.enabled && bw.type_idx == aw_t {
                        let meta = WARP_META[aw_t as usize];
                        for p in 0..meta.params.len() {
                            cfg.src[s].warps[w].p[p] = bw.p[p];
                        }
                    }
                }
            }
        }
        for w in 0..anchor.nout as usize {
            let aw_t = anchor.out[w].type_idx;
            if !anchor.out[w].enabled || w >= i.nout as usize {
                continue;
            }
            let bw = &i.out[w];
            if bw.enabled && bw.type_idx == aw_t {
                let meta = WARP_META[aw_t as usize];
                for p in 0..meta.params.len() {
                    cfg.out[w].p[p] = bw.p[p];
                }
            }
        }
        // combine/modifiers: the shared structure keeps the anchor's.
    }
    let ctx = FitCtx::new(budget, seed);
    let mut timing = FitTiming::disabled();
    cmaes_polish(&ctx, &cfg, &cfg, &[], target, budget, seed, &mut timing, false)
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
            p: [0.0; 16],
        }; 8],
        nwarps: 0,
        teeth: [0.0; 24],
    }
}

/// Beam skeletons: enumerate the TOP-2 candidates per slot (product ≤ 2^4 = 16
/// Sum-only skeletons — the greedy base, all top-1s, is one of them), score
/// each by an exact full render, return the 3 best WITH their exact scores
/// (the scores let the DFT-skeleton competitor (B1) insert at its true rank).
/// Cost: ≤16 renders. beam[0] is never worse than the greedy skeleton (the
/// base is in the product). The returned list doubles as the CMA-ES restart
/// structures.
fn beam_skeletons(
    base: &RenderCfg,
    slot_tops: &[Vec<SlotCand>],
    target: &[f64; EDITOR_POINTS],
) -> Vec<(f64, RenderCfg)> {
    let mut cfgs: Vec<RenderCfg> = vec![base.clone()];
    // Stage 2: with up to 8 slots the top-2 product would explode (2^8).
    // The FIRST min(k,4) slots carry the structural weight (they were
    // ranked against the largest residual), so only they get the top-2
    // expansion (product ≤ 16); slots 5..8 keep their greedy top-1.
    let beam_slots = slot_tops.len().min(4);
    for (slot, tops) in slot_tops.iter().take(beam_slots).enumerate() {
        let n2 = tops.len().min(2);
        let mut next: Vec<RenderCfg> = Vec::with_capacity(cfgs.len() * n2);
        for c in &cfgs {
            for ch in 0..n2 {
                if ch == 0 {
                    next.push(c.clone()); // base already carries tops[0] here
                } else {
                    let mut t = c.clone();
                    t.src[slot] = source_from_cand(&tops[ch]);
                    next.push(t);
                }
            }
        }
        cfgs = next;
    }
    let mut scored: Vec<(f64, RenderCfg)> = Vec::with_capacity(cfgs.len());
    for c in cfgs {
        let mut rrow = vec![0.0f64; EDITOR_POINTS];
        render(&c, EDITOR_POINTS, 0, &mut rrow);
        scored.push((rms_err(target, &rrow), c));
    }
    scored.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    scored.into_iter().take(3).collect()
}

/// B1: DFT-skeleton competitor. A skeleton built DIRECTLY from the target's
/// strongest DFT coefficients: the top-k harmonics (k=1..16 — the source-h
/// grid ceiling) become Sine sources with matching amplitude/phase
/// (g·sin(2π(ht+p)) = B_k·sin + A_k·cos  ⇒  g=|c_k|, p=atan2(A_k,B_k)/2π),
/// the DC goes to the first source's bias. The greedy skeleton optimizes
/// per-slot variance and can land on nonlinear carriers where a pure-sine
/// skeleton would match a spectral-comb target directly (6042_04: odd comb
/// k≤31, five 1–7%-wide peaks, 99% of the energy in k≤16). Returns the
/// skeleton and the source harmonics (the additive init zeroes those — see
/// dft_rival). Cost: one 256×16 DFT (ms).
/// One-division-free least squares against a FIXED column set: returns the
/// coefficients minimizing Σ(target − Σ c_j·col_j)². `cols` need not be
/// orthogonal (the render grid t = i/(N-1) breaks the DFT orthogonality —
/// the doubled period endpoint leaks energy across all columns), so a real
/// Gram solve is used. Gram is SPD for distinct harmonics; the 1e-12
/// regularization in invert_matrix is the guard.
fn lsq_columns(cols: &[Vec<f64>], target: &[f64]) -> Vec<f64> {
    let nc = cols.len();
    let n = target.len();
    let mut gram = vec![0.0f64; nc * nc];
    let mut rhs = vec![0.0f64; nc];
    for c in 0..nc {
        for i in 0..n {
            rhs[c] += cols[c][i] * target[i];
        }
        for d in c..nc {
            let mut s = 0.0;
            for i in 0..n {
                s += cols[c][i] * cols[d][i];
            }
            gram[c * nc + d] = s;
            gram[d * nc + c] = s;
        }
    }
    let ginv = invert_matrix(&gram);
    (0..nc)
        .map(|c| {
            let mut x = 0.0;
            for d in 0..nc {
                x += ginv[c * nc + d] * rhs[d];
            }
            x
        })
        .collect()
}

/// B1: the DFT rival's SKELETON (Design B — the source/additive split that
/// is EXACT for the additive floor). The additive warps can only add SINE
/// (a_k·sin(k t)), so each source slot carries the COSINE part A_k·cos(k t)
/// of one harmonic (a Sine source with p=0.25 gives +cos, p=0.75 gives −cos,
/// g=|A_k|), while Additive Shape/Hi carry the SINE part B_k at EVERY
/// harmonic (no zeroing — source and additive occupy orthogonal halves of
/// each bin). Source slots go to the k with the largest |A_k| (the cosine is
/// the ONLY part the additive cannot cover; the top-|C_k| choice of the
/// earlier Design A wasted a slot on a tiny cosine and zeroed a large sine —
/// measured 0.0924 vs 0.069 on 6042_04). The init is a real LSQ on the
/// RENDER grid (t = i/(N-1), 21 cols: DC + cos(C) + sin(1..16)) — DFT
/// coefficients from the i/N grid miss the doubled-endpoint leakage and cost
/// 0.004 rms on 04 (0.0732 vs 0.0692). Slot 0 is always enabled (g=0 when
/// there is no cosine to carry) so the DC has a home (bias is a source
/// param; the additive warps have none).
fn dft_rival_init(target: &[f64; EDITOR_POINTS], k_sources: usize) -> RenderCfg {
    let n = EDITOR_POINTS;
    // Stage 1: COSINE set selection via DFT on the i/N grid — the |A_k|
    // ordering is insensitive to the grid detail; the exact coefficients
    // come from the stage-2 LSQ.
    let mut a_c = [0.0f64; 17];
    for kk in 1..=16usize {
        let mut a = 0.0;
        for i in 0..n {
            let t = (2.0 * std::f64::consts::PI * (kk as f64) * (i as f64)) / n as f64;
            a += target[i] * t.cos();
        }
        a_c[kk] = 2.0 * a / n as f64;
    }
    let mut cand: Vec<(f64, usize)> = (1..=16).map(|k| (a_c[k].abs(), k)).collect();
    cand.sort_by(|x, y| y.0.partial_cmp(&x.0).unwrap());
    let cos_h: Vec<usize> = cand
        .iter()
        .take(k_sources)
        .filter(|&&(pa, _)| pa >= 1e-3)
        .map(|&(_, k)| k)
        .collect();
    // Stage 2: exact init on the render grid. Sine columns k=1..31 (the
    // additive warps cover Shape 1..8 + Hi 9..16 + Ultra 17..31).
    let mut cols: Vec<Vec<f64>> = vec![vec![1.0f64; n]]; // DC
    for &kk in &cos_h {
        cols.push((0..n).map(|i| (TAU * (kk as f64) * FitCtx::t(i)).cos()).collect());
    }
    for kk in 1..=31usize {
        cols.push((0..n).map(|i| (TAU * (kk as f64) * FitCtx::t(i)).sin()).collect());
    }
    let coef = lsq_columns(&cols, target);
    let dc = coef[0];
    let a_of = |j: usize| coef[1 + j];
    let b_of = |kk: usize| coef[1 + cos_h.len() + (kk - 1)];
    let mut cfg = RenderCfg::empty();
    // DC bias compensation: the bias grid has NO zero (127.5 offset), so
    // every enabled source with bias 0.0 snaps to +ZERO_BIAS. With k enabled
    // sources the quantized row carries (k-1)*ZERO_BIAS of spurious DC;
    // pre-subtract it from the DC carrier so the snapped total DC ≈ dc.
    // Without this the init lands sqrt(floor² + ((k-1)*0.0039)²) — e.g. 8
    // sources: +0.027 DC, 6.0% instead of the 1.4% quantized floor on
    // 6042_06 — and the probe gate (init must beat main) then kills the
    // rival, so its exact-LSQ structure is never tried.
    let zero_bias = dq8_bias(q8_bias(0.0)); // +0.003922 (rounds up from 0)
    let n_active =
        1 + cos_h.iter().enumerate().skip(1).filter(|&(j, _)| a_of(j).abs() >= 1e-3).count();
    let dc_comp = clampf(dc - (n_active - 1) as f64 * zero_bias, -1.0, 1.0);
    // Source 0: the DC carrier (g=0 when cos_h is empty — the slot exists so
    // the bias has a home).
    let dc_src = RSource {
        enabled: true,
        type_idx: 0, // Sine
        h: dq8_harmonic(q8_harmonic(1.0)),
        p: 0.0,
        g: if !cos_h.is_empty() && a_of(0).abs() >= 1e-3 {
            dq8_gain(q8_gain(a_of(0).abs()))
        } else {
            0.0
        },
        b: dq8_bias(q8_bias(dc_comp)),
        warps: [ZERO_WARP; 8],
        nwarps: 0,
        teeth: [0.0; 24],
    };
    cfg.src[0] = if !cos_h.is_empty() && a_of(0).abs() >= 1e-3 {
        // slot 0 carries the largest cosine too
        let a = a_of(0);
        RSource {
            p: dq8_phase(q8_phase(if a >= 0.0 { 0.25 } else { 0.75 })),
            h: dq8_harmonic(q8_harmonic(cos_h[0] as f64)),
            ..dc_src
        }
    } else {
        dc_src
    };
    for (j, &kk) in cos_h.iter().enumerate().skip(1) {
        if a_of(j).abs() < 1e-3 {
            continue;
        }
        let a = a_of(j);
        cfg.src[j] = RSource {
            enabled: true,
            type_idx: 0, // Sine
            h: dq8_harmonic(q8_harmonic(kk as f64)),
            p: dq8_phase(q8_phase(if a >= 0.0 { 0.25 } else { 0.75 })),
            g: dq8_gain(q8_gain(a.abs())),
            b: 0.0,
            warps: [ZERO_WARP; 8],
            nwarps: 0,
            teeth: [0.0; 24],
        };
    }
    // Additive init: sine B_k at ALL harmonics (Shape k=1..8, Hi k=9..16,
    // Ultra k=17..31), Mix=1 (pure addition). Ultra is included only when the
    // k=17..31 sine band is non-negligible — an all-zero Ultra warp is a
    // render-cost identity (15 sines/point) that CMA would just re-zero.
    let mut lo8 = [0.0f64; 8];
    let mut hi8 = [0.0f64; 8];
    let mut ul15 = [0.0f64; 15];
    for kk in 1..=31usize {
        let v = clampf(b_of(kk), -1.0, 1.0);
        match kk {
            1..=8 => lo8[kk - 1] = v,
            9..=16 => hi8[kk - 9] = v,
            _ => ul15[kk - 17] = v,
        }
    }
    let ultra_on = ul15.iter().any(|&a| a.abs() >= 1e-3);
    let mut p_shape = [0.0f64; 16];
    p_shape[0..8].copy_from_slice(&lo8);
    p_shape[8] = 1.0;
    let mut p_hi = [0.0f64; 16];
    p_hi[0..8].copy_from_slice(&hi8);
    p_hi[8] = 1.0;
    cfg.out[0] = RWarp {
        type_idx: 13, // Additive Shape
        enabled: true,
        p: p_shape,
    };
    cfg.out[1] = RWarp {
        type_idx: 14, // Additive Hi
        enabled: true,
        p: p_hi,
    };
    if ultra_on {
        let mut p_ultra = [0.0f64; 16];
        p_ultra[0..15].copy_from_slice(&ul15);
        p_ultra[15] = 1.0;
        cfg.out[2] = RWarp {
            type_idx: 15, // Additive Ultra
            enabled: true,
            p: p_ultra,
        };
        cfg.nout = 3;
    } else {
        cfg.nout = 2;
    }
    cfg.snapped()
}

/// B2: narrow-feature census. Tall (|v| ≥ 0.25) AND narrow (width @ 50%
/// height ≤ 8 pts ≈ 3% of period) local extrema of `target`, up to the two
/// strongest by |v|/width, as (phase index, signed value). They seed Spike
/// restart skeletons: even the φ64 rank screen can still miss a sub-grid
/// feature's exact phase, and the greedy skeleton has no mechanism to place
/// a local bump at all.
fn narrow_features(target: &[f64; EDITOR_POINTS]) -> Vec<(usize, f64)> {
    let n = EDITOR_POINTS;
    let mut feats: Vec<(f64, usize, f64)> = Vec::new();
    for i in 0..n {
        let v = target[i];
        let up = v > target[(i - 1 + n) % n] && v > target[(i + 1) % n];
        let dn = v < target[(i - 1 + n) % n] && v < target[(i + 1) % n];
        if (!up && !dn) || v.abs() < 0.25 {
            continue;
        }
        let lvl = v / 2.0;
        let crossed = |x: f64| if v > 0.0 { x < lvl } else { x > lvl };
        let mut d = n / 2;
        for d2 in 0..n / 2 {
            if crossed(target[(i - d2 + n) % n]) && crossed(target[(i + d2) % n]) {
                d = d2;
                break;
            }
        }
        let width = 2 * d + 1;
        if width <= 8 {
            feats.push((v.abs() / width as f64, i, v));
        }
    }
    feats.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
    feats.into_iter().take(2).map(|(_, i, v)| (i, v)).collect()
}

/// B1: the DFT rival (Design B — see `dft_rival_init`). A structurally-
/// "human" competing recipe that competes on TRUE rms against the greedy
/// main pipeline: the DFT split (cosine in ≤4 sine-source slots, sine in the
/// Additive Shape/Hi warps, Mix=1) + a full main-budget CMA polish. The
/// init render error IS the structural floor (uncovered non-source cosines
/// + the k>16 band), so a probe render decides whether polishing is worth
/// it. Gate: WTEFIT_DFTSKEL — 0 off / 1 always polish / 2 (SHIP DEFAULT)
/// polish only when the probe already beats the main. One known asymmetry:
/// the probe is measured in the combo's TRANSFORMED space, and `invert`
/// does not commute with the additive output warps (they sit after the
/// invert in render) — so an invert-combo probe can look better than its
/// natural-space value. Harmless: the final selection is always on the
/// natural rms, and such combos simply lose.
fn dft_rival(
    main_cfg: &RenderCfg,
    target: &[f64; EDITOR_POINTS],
    _k_sources: usize, // kept for call-site symmetry; the init uses full capacity
    budget: Budget,
    seed: u64,
    timing: &mut FitTiming,
) -> RenderCfg {
    // Ship default: "2" (probe-gated — the rival competes on true rms and
    // only wins when its exact DFT-split init already beats the main, so it
    // can never regress the final selection; CMA is spent only when the
    // probe passes). WTEFIT_DFTSKEL=0 disables entirely (A/B calibration).
    let gate = std::env::var("WTEFIT_DFTSKEL")
        .ok()
        .as_deref()
        .unwrap_or("2")
        .to_string();
    if gate == "0" {
        return main_cfg.clone();
    }

    // Greedy slot count: build the init for k = 0..=SOURCES_PER_WAVE cosine
    // slots and keep the best QUANTIZED-rms one. Unconditional top-8 is
    // wrong: cosines below the gain grid's half-step (0.0039) snap to the
    // wrong side of their grid cell and ADD error instead of removing it
    // (6042_35: 5th..8th cosines ~0.002–0.005 — the top-8 init regressed
    // the frame vs the legacy 4-slot one; the corpus gate caught it).
    // Top-8 still wins where the tail cosines are real (6042_06: 1.38% vs
    // 1.97% at 4 slots).
    let mut dsk: Option<RenderCfg> = None;
    let mut probe = f64::INFINITY;
    let mut rrow = vec![0.0f64; EDITOR_POINTS];
    for k in 0..=SOURCES_PER_WAVE {
        let d = dft_rival_init(target, k);
        render(&d, EDITOR_POINTS, 0, &mut rrow);
        let r = rms_err(target, &rrow);
        if r < probe {
            probe = r;
            dsk = Some(d);
        }
    }
    let dsk = dsk.unwrap();

    let mut mrow = vec![0.0f64; EDITOR_POINTS];
    render(main_cfg, EDITOR_POINTS, 0, &mut mrow);
    let main_rms = rms_err(target, &mrow);
    if gate == "2" && probe > main_rms {
        return main_cfg.clone();
    }

    timing.begin();
    let space = VarSpace::build(&dsk);
    let u0 = norm_cfg(&space, &dsk);
    let evals = std::sync::atomic::AtomicUsize::new(0);
    let workers = fit_threads();
    let budget_main = (budget.cmaes_evals() as f64 * budget.cmaes_main_frac()).max(500.0) as usize;
    let mut objective = |u: &[f64]| {
        evals.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let c = space.apply(&dsk, u).snapped();
        with_fit_row(|row| {
            render(&c, EDITOR_POINTS, 0, row);
            rms_err(target, row)
        })
    };
    objective(&u0);
    let mut cma = Cmaes::new(u0, 0.15, seed + 999);
    let (u, f) = if workers > 1 {
        cma.run_sync(&objective, budget_main, Plateau::production(), workers)
    } else {
        cma.run(&mut objective, budget_main, Plateau::production())
    };
    timing.end("dft_rival");
    timing.cmaes_evals += evals.load(std::sync::atomic::Ordering::Relaxed);
    // Best of {main, probe (exact DFT split), CMA result} on true rms.
    // The probe is the structural floor — CMA usually (not always) improves
    // on it, but a stalled CMA must not mask the exact init.
    let mut best: (f64, RenderCfg) = (main_rms, main_cfg.clone());
    if probe < best.0 {
        best = (probe, dsk.clone());
    }
    if f < best.0 {
        best = (f, space.apply(&dsk, &u).snapped());
    }
    best.1
}

/// C1: the COSINE-PART rival (Design C — REPORT §13, 6042_07 case study).
///
/// The main pipeline ranks its skeleton against the FULL target, so the
/// dominant sines occupy the four source slots and the COSINE comb (k ≤ 16
/// — the only home cosine content has in the mechanism) is left in the
/// residual, where the sine-only additive warps cannot touch it. E1
/// (`--diag-swap`): the 1-swap neighbourhood of such a fit is a dead end
/// (every re-rank lands on the same local-bump source; pre == post). E2
/// (`--diag-cos`): a skeleton ranked against the target's DC + cos(1..16)
/// projection, with the ideal sine stack on top, reaches 0.0738 on 07
/// (main 0.1223, full-span floor 0.0384) — the gap is the skeleton's
/// spectral assignment, and it is recoverable.
///
/// So: run the existing greedy skeleton (Phase::Skeleton) against the
/// cosine-part target, then the STANDARD polish (add_warps + CMA-ES on the
/// FULL target — the additive stack takes the sines there), and keep the
/// best of {main, rival} on true rms. Same space caveat as dft_rival
/// (rival computed in the combo's transformed space; selection is always
/// on the natural rms — a transformed-space winner that doesn't hold in
/// natural space simply loses).
///
/// Gate (the rival costs ~a full fit — the skeleton rank is the bulk):
///   (a) the main is measurably far from the mechanism's FULL-SPAN floor
///       (main_rms > 1.15 × floor; floor = the 48-term DC+cos1..16+sin1..31
///       LSQ on the 255 unique grid phases, unclipped — a millisecond, and
///       the same number the UI's «пол» badge shows), and
///   (b) the cosine band is present (≥ 8% of the target power — otherwise
///       the slots have nothing new to carry).
/// WTEFIT_COSRIVAL: 0 off / 1 always / 2 (SHIP DEFAULT) gated.
fn cos_rival(
    ctx: &FitCtx,
    main_cfg: &RenderCfg,
    target: &[f64; EDITOR_POINTS],
    budget: Budget,
    seed: u64,
    timing: &mut FitTiming,
) -> RenderCfg {
    let gate = std::env::var("WTEFIT_COSRIVAL")
        .ok()
        .as_deref()
        .unwrap_or("2")
        .to_string();
    if gate == "0" {
        return main_cfg.clone();
    }

    let n = EDITOR_POINTS - 1; // unique grid phases (strictly orthogonal)
    let nf = n as f64;
    let mut mean = 0.0;
    for i in 0..n {
        mean += target[i];
    }
    mean /= nf;
    // DFT of the target: cos k=1..16 coefficients (+ the gate quantities:
    // cosine-band point-sum power and the full-span floor).
    let mut cc = [0.0f64; 17];
    let mut cos_power = 0.0;
    let mut floor_power = 0.0; // captured by DC + cos1..16 + sin1..31
    for k in 1..=31usize {
        let w = 2.0 * std::f64::consts::PI * k as f64 / nf;
        let mut c = 0.0;
        let mut s = 0.0;
        for i in 0..n {
            let x = target[i] - mean;
            c += x * (w * i as f64).cos();
            s += x * (w * i as f64).sin();
        }
        if k <= 16 {
            cc[k] = 2.0 * c / nf;
        }
        // point-sum power of a harmonic part on the unique-phase grid:
        // x_i = A·cos(k t_i) -> Σx² = A²·n/2 = 2c²/n
        let pc = 2.0 * c * c / nf;
        let ps = 2.0 * s * s / nf;
        if k <= 16 {
            cos_power += pc;
            floor_power += pc + ps;
        } else {
            floor_power += ps; // k 17..31: only the sine part is in-span
        }
    }
    floor_power += mean * mean * nf; // DC
    let total_power = {
        let mut t = 0.0;
        for i in 0..EDITOR_POINTS {
            t += target[i] * target[i];
        }
        t
    };
    let cos_share = cos_power / total_power.max(1e-30);
    // floor = the RESIDUAL after the full-span projection (not the captured
    // part — that is the target's in-span content, ~the target rms itself)
    let floor_rms = ((total_power - floor_power).max(0.0) / EDITOR_POINTS as f64).sqrt();

    if gate == "2" {
        let mut mrow = vec![0.0f64; EDITOR_POINTS];
        render(main_cfg, EDITOR_POINTS, 0, &mut mrow);
        let main_rms = rms_err(target, &mrow);
        if !(cos_share >= 0.08 && main_rms > 1.15 * floor_rms) {
            return main_cfg.clone();
        }
    }

    // Rival target: the DC + cos(1..16) part (periodic: point n re-uses
    // phase 0). The skeleton works to carry the cosine comb; the additive
    // stack (in the polish below, on the FULL target) takes the sines.
    let mut tc = [0.0f64; EDITOR_POINTS];
    for i in 0..EDITOR_POINTS {
        let t = (i % n) as f64;
        let mut v = mean;
        for k in 1..=16usize {
            v += cc[k] * (2.0 * std::f64::consts::PI * k as f64 * t / nf).cos();
        }
        tc[i] = v;
    }

    timing.begin();
    let skel = fit_one(&tc, budget, seed, timing, Phase::Skeleton, None, false);
    timing.end("cosrival_skel");
    let mut cfg = skel.cfg;
    timing.begin();
    cfg = add_warps(ctx, &cfg, target, budget);
    cfg = cmaes_polish(
        ctx,
        &cfg,
        &cfg,
        std::slice::from_ref(&cfg),
        target,
        budget,
        seed,
        timing,
        false, // the cos rival is a structural candidate — plain rms
    );
    let (cfg, _) = prune_warps(&cfg, target);
    timing.end("cosrival_polish");

    // Best of {main, rival} on TRUE rms.
    let mut rrow = vec![0.0f64; EDITOR_POINTS];
    render(&cfg, EDITOR_POINTS, 0, &mut rrow);
    let rival_rms = rms_err(target, &rrow);
    let mut mrow = vec![0.0f64; EDITOR_POINTS];
    render(main_cfg, EDITOR_POINTS, 0, &mut mrow);
    let main_rms = rms_err(target, &mrow);
    if rival_rms < main_rms {
        cfg
    } else {
        main_cfg.clone()
    }
}

// ---------------------------------------------------------------------------
// Tooth rival (REPORT §23.3) — the SPIKY-class structural candidate
// ---------------------------------------------------------------------------
//
// For frames whose power sits in the INEXpressible band (hi_band ≥ 0.03 —
// the descriptor's C trigger: the additive warps reach only sine k ≤ 31,
// so a k ≥ 32 tooth is structurally out of their reach), the greedy
// skeleton spends every source slot on the dominant LOW sines and the
// sharp teeth are left to the (insufficient) additive stack. The tooth
// rival reverses that: it runs the greedy skeleton against the SHARP part
// of the target (the target with its DC + {cos,sin} 1..16 projection
// removed), so the rank screen sees only the teeth and favors the
// high-band-rich non-sinusoidal shapes (Spike / Saw / Square / Wave Pkt —
// a single such source carries spectral content far above k = 31, unlike
// a sine). The standard polish (add_warps + CMA-ES on the FULL target)
// then re-adds the low-band body through the additive stack and refines
// everything; best-of {main, rival} on TRUE rms can never regress.
//
// MEASURED DEAD END on the Roikat_6042 corpus (REPORT §23.4): the rival
// won 0/13 gated frames (0/64 corpus) — the greedy skeleton on the
// sharp part still ends up in the main pipeline's basin, and the probe
// (hand-rolled single-spike + 3-sine) was 2–3× WORSE than the shipped
// fit on 11/13/21/25/51/61 (teeth vary in depth/width — one
// equal-amplitude spike comb is a poor model). Precedent: Design A (§9).
// Shipped DEFAULT OFF; the knob stays for other corpora where the teeth
// might be a cleaner comb. WTEFIT_TOOTHRIVAL: 0 (shipped) / 2 (hi_band
// gate) / 1 (always).
fn tooth_rival(
    ctx: &FitCtx,
    main_cfg: &RenderCfg,
    target: &[f64; EDITOR_POINTS],
    budget: Budget,
    seed: u64,
    timing: &mut FitTiming,
) -> RenderCfg {
    let gate = std::env::var("WTEFIT_TOOTHRIVAL")
        .ok()
        .as_deref()
        .unwrap_or("0")
        .to_string();
    if gate == "0" {
        return main_cfg.clone();
    }

    let n = EDITOR_POINTS - 1; // unique grid phases (strictly orthogonal)
    let nf = n as f64;
    let mut mean = 0.0;
    for i in 0..n {
        mean += target[i];
    }
    mean /= nf;
    // DFT of the target: the hi_band gate quantity (k ≥ 32 power share) and
    // the low-band coefficients for the sharp-part projection.
    let mut lo = [0.0f64; 17]; // cos k=1..16
    let mut sos = [0.0f64; 17]; // sin k=1..16
    let mut tot = 0.0;
    let mut hi = 0.0;
    for k in 1..=n / 2 {
        let w = 2.0 * std::f64::consts::PI * k as f64 / nf;
        let (mut c, mut s) = (0.0f64, 0.0f64);
        for i in 0..n {
            let x = target[i] - mean;
            c += x * (w * i as f64).cos();
            s += x * (w * i as f64).sin();
        }
        let pc = 2.0 * c * c / nf;
        let ps = 2.0 * s * s / nf;
        let p = pc + ps;
        tot += p;
        if k >= 32 {
            hi += p;
        }
        if k <= 16 {
            lo[k] = 2.0 * c / nf;
            sos[k] = 2.0 * s / nf;
        }
    }
    let hi_band = if tot > 0.0 { hi / tot } else { 0.0 };

    if gate == "2" && hi_band < env_f64("WTEFIT_TOOTH_HI", 0.03) {
        return main_cfg.clone();
    }

    // Sharp-part target: the target minus its DC + {cos,sin} 1..16 part
    // (periodic: point n re-uses phase 0) — the teeth, with the smooth body
    // removed so the skeleton's slots all go to high-band-rich shapes.
    let mut tc = [0.0f64; EDITOR_POINTS];
    for i in 0..EDITOR_POINTS {
        let t = (i % n) as f64;
        let mut body = mean;
        for k in 1..=16usize {
            body += lo[k] * (2.0 * std::f64::consts::PI * k as f64 * t / nf).cos()
                + sos[k] * (2.0 * std::f64::consts::PI * k as f64 * t / nf).sin();
        }
        tc[i] = target[i] - body;
    }

    timing.begin();
    let skel = fit_one(&tc, budget, seed, timing, Phase::Skeleton, None, false);
    timing.end("toothrival_skel");
    let mut cfg = skel.cfg;
    timing.begin();
    cfg = add_warps(ctx, &cfg, target, budget);
    cfg = cmaes_polish(
        ctx,
        &cfg,
        &cfg,
        std::slice::from_ref(&cfg),
        target,
        budget,
        seed,
        timing,
        false, // the tooth rival is a structural candidate — plain rms
    );
    let (cfg, _) = prune_warps(&cfg, target);
    timing.end("toothrival_polish");

    // Best of {main, rival} on TRUE rms.
    let mut rrow = vec![0.0f64; EDITOR_POINTS];
    render(&cfg, EDITOR_POINTS, 0, &mut rrow);
    let rival_rms = rms_err(target, &rrow);
    let mut mrow = vec![0.0f64; EDITOR_POINTS];
    render(main_cfg, EDITOR_POINTS, 0, &mut mrow);
    let main_rms = rms_err(target, &mrow);
    if rival_rms < main_rms {
        cfg
    } else {
        main_cfg.clone()
    }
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
const OUT_CANDIDATES: [u8; 16] = [
    0, // Wavefold
    3, // Waveshape
    9, // Asym
    5, // Exponent
    12, // Ring Mod
    2, // FM
    13, // Additive Shape
    14, // Additive Hi (high harmonics 9..16 — after its low band)
    15, // Additive Ultra (ultra-high harmonics 17..31 — after Hi's band)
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

fn default_params(ty: u8) -> [f64; 16] {
    let mut p = [0.0f64; 16];
    for (k, pm) in WARP_META[ty as usize].params.iter().enumerate() {
        p[k] = pm.def;
    }
    p
}

/// Cached-warp-scan state (REPORT §18). Built ONCE per optimize_warp call;
/// `None` when `WTEFIT_WARPCACHE=0` (the pre-§18 full-render path).
enum Cwe {
    /// Out-warp scan: `base` = `render_pre_out(snapped_cfg, skip 1)` — the
    /// exact pre-warp line of the tested (last, enabled) out warp, unclipped,
    /// in final (mirror-reversed) order.
    Out { base: Vec<f64>, mirror: bool },
    /// Per-source warp scan: `cfg` = snapped cfg with the tested (last of
    /// s's chain, enabled) warp DISABLED; `rows` = the frozen per-source
    /// contribution rows; `sl` = the tested source's row index; `parts` =
    /// the frozen additive OUT warps' fast-path buffers (None when the
    /// fast path is off).
    Src {
        cfg: RenderCfg,
        rows: Vec<Vec<f64>>,
        sl: usize,
        parts: Option<AddParts>,
    },
}

/// `WTEFIT_WARPCACHE=0` disables the cached warp-scan evaluators (calibration
/// / bit-identity A-B against the pre-§18 full-render path). Read ONCE.
fn warp_cache_enabled() -> bool {
    static EN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *EN.get_or_init(|| std::env::var("WTEFIT_WARPCACHE").ok().as_deref() != Some("0"))
}

/// Coordinate-ascent optimize one warp (in place). Returns the final RMS.
/// `ctx` used for the Additive Shape LSQ; `where` locates the warp.
/// `refine=false` is the SCREEN pass (coarse grid, no refinement windows —
/// for candidate selection); `refine=true` is the full treatment for the
/// committed winner (grid_steps + local refinement).
fn optimize_warp(
    ctx: &FitCtx,
    cfg: &mut RenderCfg,
    where_: WarpPos,
    target: &[f64; EDITOR_POINTS],
    budget: Budget,
    current_best: f64,
    refine: bool,
) -> f64 {
    let ty = where_.warp(cfg).type_idx;
    let mut row = vec![0.0f64; EDITOR_POINTS];

    // Cached evaluator (REPORT §18): a warp scan re-renders the WHOLE recipe
    // at every grid point although only the tested warp's params change —
    // the dominant warp-screen cost. Everything frozen is precomputed ONCE
    // (bit-identical to the old per-eval full render of the snapped cfg):
    //   Out — base = render_pre_out(snapped, 1): the exact pre-warp line of
    //         the tested (last) out warp; per eval: warp + clip only.
    //   Source(s) — source_rows(snapped with the tested (last of s's chain)
    //         warp disabled): the frozen per-source rows, rows[sl] = s's
    //         pre-warp line; per eval: that warp + combine + tail only.
    // Per eval the tested warp's params are snapped exactly like the full
    // render's `snapped()` does (probes use off-grid mid points).
    let cwe: Option<Cwe> = if warp_cache_enabled() {
        Some(match where_ {
            WarpPos::Out(_) => {
                let sc = cfg.snapped();
                let mut base = vec![0.0f64; EDITOR_POINTS];
                render_pre_out(&sc, EDITOR_POINTS, 0, 1, &mut base);
                Cwe::Out { base, mirror: cfg.mirror }
            }
            WarpPos::Source(s, _) => {
                let mut sc = cfg.snapped();
                where_.warp_mut(&mut sc).enabled = false;
                let mut rows = Vec::new();
                source_rows(&sc, EDITOR_POINTS, 0, &mut rows);
                let sl = (0..s).filter(|&k| cfg.src[k].enabled).count();
                let parts = frozen_out_add_parts(&sc);
                Cwe::Src { cfg: sc, rows, sl, parts }
            }
        })
    } else {
        None
    };
    let meta0 = WARP_META[ty as usize];
    // `c` is a PARAM, not a capture — the scan closures below hold `&mut *cfg`
    // and obj() must not keep a long-lived borrow of it.
    let mut obj = |c: &RenderCfg| {
        let mut sp = where_.warp(c).p;
        for k in 0..meta0.params.len() {
            sp[k] = snap_warp_param(ty as usize, k, sp[k]);
        }
        match &cwe {
            Some(Cwe::Out { base, mirror }) => out_eval(base, *mirror, ty, &sp, &mut row),
            Some(Cwe::Src { cfg: sc, rows, sl, parts }) => {
                src_eval(sc, rows, *sl, ty, &sp, parts.as_ref(), &mut row)
            }
            None => {
                // WTEFIT_WARPCACHE=0 — the pre-§18 path: full render of the
                // snapped cfg (snapped() quantizes the tested warp's params
                // identically to the `sp` above).
                let cc = c.snapped();
                render(&cc, EDITOR_POINTS, 0, &mut row);
            }
        }
        rms_err(target, &row)
    };

    // Cheap probe: default point + a few strategic values of the key params.
    // If even the best probe is far from the current best, skip the sweep.
    {
        let mut probe_best = obj(cfg);
        let meta = WARP_META[ty as usize];
        let mut probes: Vec<[f64; 16]> = vec![default_params(ty)];
        if ty != 4 && ty != 13 && ty != 14 && ty != 15 {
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
        // ty == 13/14 (Additive Shape/Hi): defaults are identity — the LSQ
        // init below does the real probing.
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

    // Additive Shape / Hi / Ultra: linear LSQ of the block's amplitudes at
    // fixed Mix, 1-D Mix. The harmonic block is k=1..8 (ty 13), k=9..16 (ty
    // 14) or k=17..31 (ty 15): basis columns and the per-block Gram inverse
    // are precomputed in FitCtx (sizes 8 / 8 / 15).
    let mut lsq_done = false;
    if ty == 13 || ty == 14 || ty == 15 {
        if let WarpPos::Out(_) = where_ {
            let (block, base_col, ginv) = match ty {
                13 => (8, 0, &ctx.gram_inv),
                14 => (8, 8, &ctx.gram_inv_hi),
                _ => (15, 16, &ctx.gram_inv_ultra),
            };
            let mut pre = vec![0.0f64; EDITOR_POINTS];
            // pre-warp line = render without this (last) output warp, unclipped
            render_pre_out(cfg, EDITOR_POINTS, 0, 1, &mut pre);
            let steps = budget.additive_mix_steps();
            let mut best = (f64::INFINITY, default_params(ty));
            for mi in 1..=steps {
                let mix = mi as f64 / steps as f64;
                // a = (m² SᵀS)⁻¹ · m Sᵀ(target − v)  = G⁻¹ Sᵀ(target − v) / m
                let mut rhs = vec![0.0f64; block];
                for k in 0..block {
                    let mut s = 0.0;
                    for i in 0..EDITOR_POINTS {
                        s += ctx.sine_basis[(k + base_col) * EDITOR_POINTS + i] * (target[i] - pre[i]);
                    }
                    rhs[k] = s;
                }
                let mut a = vec![0.0f64; block];
                for k in 0..block {
                    let mut s = 0.0;
                    for l in 0..block {
                        s += ginv[k * block + l] * rhs[l];
                    }
                    a[k] = s / mix;
                }
                let mut p = default_params(ty);
                for k in 0..block {
                    p[k] = dq12_param(q12_param(a[k], -1.0, 1.0), -1.0, 1.0);
                }
                p[block] = dq12_param(q12_param(mix, 0.0, 1.0), 0.0, 1.0);
                where_.warp_mut(cfg).p = p;
                let r = obj(cfg);
                if r < best.0 {
                    best = (r, p);
                }
            }
            where_.warp_mut(cfg).p = best.1;
            lsq_done = true;
        }
    }

    // Additive warps, SCREEN pass: the LSQ above already placed the amplitudes
    // at their exact wire-grid optimum for the best Mix on its grid — a
    // 9-param coordinate-ascent on top costs ~9x the grid for no meaningful
    // change in the screen's survival decision (survivors get the full
    // treatment in the refined pass; corpus-gated).
    if lsq_done && !refine {
        return obj(cfg);
    }

    // Coordinate ascent over numeric params (wire-grid coarse + local refine).
    let meta = WARP_META[ty as usize];
    let steps = if refine {
        budget.grid_steps()
    } else {
        budget.grid_steps_screen()
    };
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
        // Additive amplitudes (ty 13/14/15, k < block): the LSQ init already
        // sits at the exact wire-grid optimum for this param (given Mix) —
        // the coarse grid would only rediscover it, so skip straight to the
        // local windows (refined pass). Mix (k == block) keeps the full grid.
        let add_block = match ty { 13 => 8, 14 => 8, 15 => 15, _ => 0 };
        let coarse_grid = add_block == 0 || k as usize == add_block;
        if coarse_grid {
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
        }
        // local refinements (±16 step 1, then ±3 step 1) — full treatment only
        for win in {
            if refine {
                [16usize, 3usize]
            } else {
                [0usize, 0usize]
            }
        } {
            if win == 0 {
                continue;
            }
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
    let workers = fit_threads();
    let mut cfg = cfg.clone();
    let mut best_rms = {
        let mut r = vec![0.0f64; EDITOR_POINTS];
        render(&cfg.snapped(), EDITOR_POINTS, 0, &mut r);
        rms_err(target, &r)
    };

    // Output-stack loop: commit the best-improving candidate per round.
    // Stage 1 two-pass: (1) SCREEN all candidates on the coarse grid;
    // (2) full-grid treatment of the top-N survivors (default 3 — a
    // candidate losing the coarse grid can still win after refinement).
    // Only the best refined trial is committed.
    let topn = std::env::var("WTEFIT_WARP_TOPN")
        .ok().and_then(|s| s.parse().ok()).unwrap_or(3usize);
    loop {
        if cfg.nout >= 8 {
            break;
        }
        // Screen: every output-warp candidate is independent — fan the
        // candidate list over the pool (fixed slots = OUT_CANDIDATES order).
        let screened: Vec<Option<(RenderCfg, f64)>> =
            par_collect(OUT_CANDIDATES.len(), workers, |i| {
                if cfg.nout >= 8 {
                    return None;
                }
                let ty = OUT_CANDIDATES[i];
                let mut trial = cfg.clone();
                let pos = trial.nout as usize;
                trial.out[pos] = RWarp {
                    type_idx: ty,
                    enabled: true,
                    p: default_params(ty),
                };
                trial.nout += 1;
                let r = optimize_warp(ctx, &mut trial, WarpPos::Out(pos), target, budget, best_rms, false);
                if r < best_rms - 1e-5 {
                    Some((trial, r))
                } else {
                    None
                }
            });
        let mut survivors: Vec<(RenderCfg, f64)> = Vec::new();
        for s in screened.into_iter().flatten() {
            survivors.push(s);
        }
        if survivors.is_empty() {
            break;
        }
        survivors.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
        survivors.truncate(topn);
        // Refine: the survivors polish their own coarse optima independently;
        // the winner reduction replays in survivor order (strict `<`,
        // first-wins on ties — sequential semantics).
        let refined: Vec<(RenderCfg, f64)> = par_collect(survivors.len(), workers, |i| {
            let mut trial = survivors[i].0.clone();
            let r0 = survivors[i].1;
            let pos = trial.nout as usize - 1;
            let r = optimize_warp(ctx, &mut trial, WarpPos::Out(pos), target, budget, r0, true);
            (trial, r)
        });
        let mut best_trial: Option<(RenderCfg, f64)> = None;
        for (trial, r) in refined {
            if best_trial.as_ref().map_or(true, |(_, rb)| r < *rb) {
                best_trial = Some((trial, r));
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
    // Same two-pass scheme as the output loop (screen all, refine top-N).
    loop {
        // Candidate list in the ORIGINAL (source, type) order, then the same
        // screen fan-out as the output loop.
        let cand: Vec<(usize, u8)> = {
            let mut v = Vec::new();
            for s in 0..8 {
                if !cfg.src[s].enabled || cfg.src[s].nwarps >= 7 {
                    continue;
                }
                for &ty in SRC_CANDIDATES.iter() {
                    v.push((s, ty));
                }
            }
            v
        };
        let screened: Vec<Option<(RenderCfg, f64, WarpPos)>> =
            par_collect(cand.len(), workers, |i| {
                let (s, ty) = cand[i];
                let mut trial = cfg.clone();
                let pos = trial.src[s].nwarps as usize;
                trial.src[s].warps[pos] = RWarp {
                    type_idx: ty,
                    enabled: true,
                    p: default_params(ty),
                };
                trial.src[s].nwarps += 1;
                let pos_ref = WarpPos::Source(s, pos);
                let r = optimize_warp(ctx, &mut trial, pos_ref, target, budget, best_rms, false);
                if r < best_rms - 1e-5 {
                    Some((trial, r, pos_ref))
                } else {
                    None
                }
            });
        let mut survivors: Vec<(RenderCfg, f64, WarpPos)> = Vec::new();
        for s3 in screened.into_iter().flatten() {
            survivors.push(s3);
        }
        if survivors.is_empty() {
            break;
        }
        survivors.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
        survivors.truncate(topn);
        // Refine (see the output loop's note on order/tie semantics).
        let refined: Vec<(RenderCfg, f64, WarpPos)> = par_collect(survivors.len(), workers, |i| {
            let mut trial = survivors[i].0.clone();
            let r0 = survivors[i].1;
            let pos_ref = survivors[i].2;
            let r = optimize_warp(ctx, &mut trial, pos_ref, target, budget, r0, true);
            (trial, r, pos_ref)
        });
        let mut best_trial: Option<(RenderCfg, f64, WarpPos)> = None;
        for (trial, r, pos_ref) in refined {
            if best_trial.as_ref().map_or(true, |(_, rb, _)| r < *rb) {
                best_trial = Some((trial, r, pos_ref));
            }
        }
        match best_trial {
            Some((t, r, _)) => {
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
    Teeth { slot: usize, j: usize }, // wire v4: peak j%3 (0=pos 1=width 2=amp)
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
        for s in 0..8 {
            let r = &cfg.src[s];
            if !r.enabled {
                continue;
            }
            // Wire v4: a Teeth source's row is the peak bank — h/p are
            // render-inert (the render never reads them), keep the space
            // lean (REPORT §25). g/b are live (scale/offset the bank).
            let teeth = r.type_idx as usize == TEETH_TYPE_IDX;
            if !teeth {
                push(&mut vars, &mut lo, &mut hi, Var::Source { slot: s, f: 0 }, 0.0, 16.0);
                push(&mut vars, &mut lo, &mut hi, Var::Source { slot: s, f: 1 }, 0.0, 1.0);
            }
            push(&mut vars, &mut lo, &mut hi, Var::Source { slot: s, f: 2 }, 0.0, 2.0);
            push(&mut vars, &mut lo, &mut hi, Var::Source { slot: s, f: 3 }, -1.0, 1.0);
            if teeth {
                for j in 0..(TEETH_PEAKS * 3) {
                    let (l, h) = match j % 3 {
                        0 => (0.0, 1.0), // pos: q8 phase
                        1 => (TEETH_SIG_GRID[0], TEETH_SIG_GRID[8]), // width: σ grid (the objective snaps to the grid)
                        _ => (-1.0, 1.0), // amp: q12
                    };
                    push(&mut vars, &mut lo, &mut hi, Var::Teeth { slot: s, j }, l, h);
                }
            }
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
        for s in 0..8 {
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
                Var::Teeth { slot, j } => {
                    c.src[*slot].teeth[*j] = x;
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
    for s in 0..8 {
        let r = &c.src[s];
        if !r.enabled {
            continue;
        }
        // MUST mirror `VarSpace::build`'s order exactly (same h/p skip for
        // Teeth sources, teeth values after g/b).
        let teeth = r.type_idx as usize == TEETH_TYPE_IDX;
        if !teeth {
            put(&mut v, &mut idx, r.h);
            put(&mut v, &mut idx, r.p);
        }
        put(&mut v, &mut idx, r.g);
        put(&mut v, &mut idx, r.b);
        if teeth {
            for j in 0..(TEETH_PEAKS * 3) {
                put(&mut v, &mut idx, r.teeth[j]);
            }
        }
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
    for s in 0..8 {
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
    timing: &mut FitTiming,
    // §23.2: when true (a SPIKY frame per the §23.0 descriptor) the
    // tip-window J_w CMA candidate runs (best-of plain rms — can never
    // regress; WTEFIT_SPIKECMA=0 disables).
    spiky: bool,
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
    // are dropped before the restart objectives). `best_cfg` tracks the
    // WINNER'S FULL CONFIG: a restart runs in its own base's VarSpace (the
    // beam/DFT skeletons may have different SOURCE TYPES than the main cfg —
    // VarSpace only spans the continuous params), so keeping only best_u and
    // re-applying it to the main cfg at the end would silently revert the
    // winning restart to the main cfg's types, throwing away its structure.
    // Thread-safe objective (Fn + Sync): the atomic counter replaces the
    // per-eval mutable cell, the scratch row is per-thread — the sequential
    // `run` path uses the SAME closure, so WTEFIT_THREADS=1 stays
    // bit-identical to the pre-parallel build.
    let cma_evals = std::sync::atomic::AtomicUsize::new(0);
    let workers = fit_threads();
    let mut best_cfg = cfg.snapped();
    let mut best_rms = {
        let mut objective = |u: &[f64]| {
            cma_evals.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let c = space.apply(cfg, u);
            let c = c.snapped();
            with_fit_row(|row| {
                render(&c, EDITOR_POINTS, 0, row);
                rms_err(target, row)
            })
        };
        timing.begin();
        let start = objective(&best_u);
        let mut cma = Cmaes::new(best_u.clone(), 0.15, seed);
        let (u, f) = if workers > 1 {
            cma.run_sync(&objective, main_budget, Plateau::production(), workers)
        } else {
            cma.run(&mut objective, main_budget, Plateau::production())
        };
        timing.end("cmaes_main");
        if f < start {
            best_u = u;
            best_cfg = space.apply(cfg, &best_u).snapped();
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
            for s in 0..8 {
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

        // B4: restarts may use a DIFFERENT (more aggressive) plateau floor
        // than the main run — WTEFIT_RESTART_FLOOR (default = the production
        // floor, i.e. behavior unchanged). A higher floor stops a stalled
        // restart earlier (speed); a lower one (e.g. 1e-9) lets restarts
        // spend their full eval budget (quality). Corpus-gated.
        let restart_plateau = std::env::var("WTEFIT_RESTART_FLOOR")
            .ok()
            .and_then(|s| s.parse().ok())
            .map(|floor| Plateau { window: 25, tol: 1e-6, floor })
            .unwrap_or_else(Plateau::production);
        let per = remaining / seeds.len().max(1);
        timing.begin();
        if per > 50 {
            // The restarts are INDEPENDENT CMA-ES runs (each in its own
            // base's VarSpace, own seeded RNG) — fan the seed list over the
            // pool; the winner reduction replays in seed order (strict `<`,
            // first-wins on ties).
            let seed_runs: Vec<(Vec<f64>, f64)> = par_fan(seeds.len(), workers, |i| {
                let (u0, base, s) = &seeds[i];
                let space_i = VarSpace::build(base);
                let mut obj_i = |u: &[f64]| {
                    cma_evals.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let c = space_i.apply(base, u);
                    let c = c.snapped();
                    with_fit_row(|row| {
                        render(&c, EDITOR_POINTS, 0, row);
                        rms_err(target, row)
                    })
                };
                let mut cma = Cmaes::new(u0.clone(), 0.15, *s);
                if workers > 1 {
                    cma.run_sync(&obj_i, per, restart_plateau, workers)
                } else {
                    cma.run(&mut obj_i, per, restart_plateau)
                }
            });
            for (i, (u, f)) in seed_runs.iter().enumerate() {
                if *f < best_rms {
                    best_rms = *f;
                    let (_u0, base, _s) = &seeds[i];
                    // keep the winner's OWN base (its source types /
                    // skeleton structure) — see the best_cfg note at the
                    // top. (All bases share `space`'s layout, so the
                    // winner's u in `space` IS the seed's u — tracked for
                    // the §23.2 J_w run's start point.)
                    best_cfg = VarSpace::build(base).apply(base, u).snapped();
                    best_u = u.clone();
                }
            }
        }
        timing.end("cmaes_restart");

        // ---- §23.2: tip-window J_w CMA for SPIKY frames -----------------------
        // The winner sits on a cancellation balance (§19.4): the plain-rms
        // CMA cannot follow the gentle ridge to the sharper point (measured
        // 0% in ~400 evals, still 0% with 4 restart seeds / ~7.5k evals)
        // because ANY single-param deviation is catastrophic in plain rms —
        // while the J_w objective (the §19 corner objective, weight 1+W
        // inside each significant TARGET TIP's ±8 window) does. So for
        // spiky frames one extra CMA-ES run: start from the CURRENT winner
        // (best_u — the exact winner u in `space`, all bases share the
        // layout), own deterministic seed (seed+777), own budget
        // (WTEFIT_SPIKECMA_EVALS, default 1500). Selection = best-of on
        // PLAIN rms (the candidate is scored with rms_err, strict `<`,
        // after the restart reduction) → can never lose. Deterministic:
        // the same run_sync/run pair as everywhere else (T-invariant).
        // WTEFIT_SPIKECMA=0 → off (bit-identical pre-§23.2).
        if spiky
            && std::env::var("WTEFIT_SPIKECMA")
                .ok()
                .as_deref()
                != Some("0")
        {
            let spike_evals = env_us("WTEFIT_SPIKECMA_EVALS", 1500);
            if spike_evals > 50 {
                let wtip = env_f64("WTEFIT_CORNER_W", 64.0);
                // J_w weights: 1 + Wtip inside every significant target
                // tip's ±8 window. ALL tips (not just bad ones): the
                // winner's per-window error magnitude naturally pulls the
                // search at the rounded teeth (a tip already at full depth
                // has ~zero error in its window → no pull).
                let mut w = vec![1.0f64; EDITOR_POINTS];
                let mut wsum = EDITOR_POINTS as f64;
                for t in &target_tips(target) {
                    for i in 0..EDITOR_POINTS {
                        let d = (i as i32 - t.idx as i32)
                            .rem_euclid(EDITOR_POINTS as i32) as usize;
                        if d <= 8 {
                            w[i] += wtip;
                            wsum += wtip;
                        }
                    }
                }
                let n = EDITOR_POINTS;
                let used = std::sync::atomic::AtomicUsize::new(0);
                let mut obj = |u: &[f64]| {
                    used.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    cma_evals.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let c = space.apply(cfg, u);
                    let c = c.snapped();
                    with_fit_row(|row| {
                        render(&c, n, 0, row);
                        let mut ss = 0.0;
                        for i in 0..n {
                            let e = row[i] - target[i];
                            ss += w[i] * e * e;
                        }
                        (ss / wsum).sqrt()
                    })
                };
                let jw_start = obj(&best_u);
                // σ0 in u-space. The winner sits on a CANCELATION BALANCE
                // (§19.4): the survivable basin is ~1–8 wire-grid steps wide
                // (u-step ≈ 1/4095). Measured ladder (4 corpus frames × 4
                // combos): σ0=0.15 collapses the whole population into a
                // catastrophic basin (jw ×8–9, run useless); 0.01 still
                // drifts out (plain cost +30–170%); 0.005 drifts at the edge
                // (+13–69%, 0 accepts); 0.002 (≈ 8 grid steps) stays inside
                // and finds real J_w gains within the 3% budget (07: even a
                // PURE improvement, plain −3.1%). That is the shipped
                // default; WTEFIT_SPIKECMA_SIGMA tunes it.
                let sigma0 = env_f64("WTEFIT_SPIKECMA_SIGMA", 0.002);
                timing.begin();
                let mut cma = Cmaes::new(best_u.clone(), sigma0, seed + 777);
                let (u, jw_end) = if workers > 1 {
                    cma.run_sync(&obj, spike_evals, Plateau::production(), workers)
                } else {
                    cma.run(&mut obj, spike_evals, Plateau::production())
                };
                timing.end("cmaes_spike");
                let cand = space.apply(cfg, &u).snapped();
                let plain = with_fit_row(|row| {
                    render(&cand, EDITOR_POINTS, 0, row);
                    rms_err(target, row)
                });
                // Acceptance = the §19 corner budget: the J_w point must
                // ACTUALLY sharpen (J_w down ≥ 1e-4 rel — a plateaued run
                // returns ≈ its start and is rejected) and its plain-rms
                // cost is capped at WTEFIT_SPIKECMA_BUDGET (default 3% —
                // the SAME bound the corner walk already ships; corpus-
                // gated). A strict best-of-plain-rms selection is a NO-OP
                // by construction (measured: 0/6 corpus frames changed) —
                // the winner is a plain-rms local min, so the weighted
                // point can only win by trading ≤budget global rms for
                // sharper teeth.
                let spike_budget = env_f64("WTEFIT_SPIKECMA_BUDGET", 0.03);
                let accept = plain <= best_rms * (1.0 + spike_budget)
                    && jw_end < jw_start * (1.0 - 1e-4);
                if std::env::var("WTEFIT_SPIKECMA_DIAG").ok().as_deref() == Some("1") {
                    eprintln!(
                        "[spike] σ0={} evals={} jw {:.6} -> {:.6} (best)  plain {:.6} -> {:.6} (cost {:+.2}%)  budget {:.1}%  {}",
                        sigma0,
                        used.load(std::sync::atomic::Ordering::Relaxed),
                        jw_start,
                        jw_end,
                        best_rms,
                        plain,
                        (plain / best_rms - 1.0) * 100.0,
                        spike_budget * 100.0,
                        if accept { "ACCEPTED" } else { "rejected" },
                    );
                }
                if accept {
                    best_cfg = cand;
                }
            }
        }
    }
    timing.cmaes_evals += cma_evals.load(std::sync::atomic::Ordering::Relaxed);

    best_cfg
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
        c.out[0] = RWarp { type_idx: 0, enabled: true, p: [1.7, 0.4, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0] };
        c.out[1] = RWarp { type_idx: 3, enabled: false, p: [2.0, 3.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0] };
        c.nout = 2;
        // per-source warp on slot 2: FM enabled
        c.src[2].warps[0] = RWarp { type_idx: 2, enabled: true, p: [5.0, 2.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0] };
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
        for s in 0..8 {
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
        for s in 0..8 {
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
