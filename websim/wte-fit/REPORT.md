# wte-fit — final report

Parametric WTE wavetable fitter: `.wav` (one period) → `WaveConfig` recipe rendered
through the wavetable-editor mechanism (30 sources × 6 combines × 15 warps,
quantized to the wire grids). One Rust codebase → native CLI `wtefit-cli` +
wasm-bindgen module (`fit_wav`, `version`).

All work confined to `websim/wte-fit/` and `websim/app/static/wtefit/`.
`platform/`, `websim/app/src/`, `wte_harness/` were read-only inputs.

---

## 1. Structure, build, bindgen time

```
websim/wte-fit/
├── Cargo.toml / Cargo.lock          # serde, serde_json, rand 0.9 (target-gated),
│                                    # wasm-bindgen/js-sys (wasm-only)
├── src/
│   ├── lib.rs        # module roots, cfg(target wasm32) → wasm
│   ├── types.rs      # WaveConfig serde model + quantization catalogs (q8 h/p/g/b,
│   │                 #   q12 warp grids, js_round = half-toward-+∞)
│   ├── mech.rs       # render.ts mirror in f64 (30 shapes, 6 combines, 15 warps,
│   │                 #   RenderCfg, snapped(), render(), metrics)
│   ├── wav.rs        # RIFF/WAVE parser (mirrors drone-chain/wavimport.cc:
│   │                 #   chunk walk, smpl skip, PCM 8/16 + f32, downmix, even count)
│   ├── resample.rs   # 512 → 256 (31-tap Blackman windowed-sinc, cutoff 0.45,
│   │                 #   circular; general-N path = circular linear interp first)
│   ├── cmaes.rs      # own Hansen CMA-ES (λ=4+⌊3ln n⌋, standard c-s/cc/c1/cμ/cχ,
│   │                 #   pσ/pc paths, hσ condition, unit-trace C, seeded SmallRng)
│   ├── fit.rs        # pipeline: symmetry search → greedy 1–4 sources → combine
│   │                 #   trials → iterative warp add (≥1e-5 keep, ≤8 out / ≤7 psr)
│   │                 #   → CMA-ES polish (VarSpace [0,1]^n, objective snaps to
│   │                 #   grids, restart 3–5 if rms>0.05) → snap + FitOutput JSON
│   ├── wasm.rs       # #[wasm_bindgen] fit_wav / version (synchronous)
│   └── bin/cli.rs    # wtefit-cli: fit mode + --render mirror utility
├── mirror-test/      # Rust --render vs JS renderWave (esbuild bundle, 78 configs)
└── 3way/             # three_way.py + jsrender.mjs (Rust vs JS vs C++ wte_harness)
```

~3,530 lines of Rust. Toolchain: cargo/rustc 1.96.1, Node v22.12.0.

| Step | Command | Time |
|---|---|---|
| native release | `cargo build --release` | ~12 s (incremental; cold a few minutes) |
| unit tests | `cargo test --release` | 16/16 pass, <0.05 s |
| wasm32 release | `cargo build --target wasm32-unknown-unknown --release` | ~3.7 s (cold, incl. dep tree) / ~4.6 s |
| bindgen CLI | `cargo install wasm-bindgen-cli --version 0.2.130` (version from Cargo.lock) | **0.05 s** — 0.2.130 was already installed, exact match, no-op |
| bindgen | `wasm-bindgen --target bundler --no-typescript --out-name wtefit --out-dir <static/wtefit>` | ~0.3 s |

Bindgen target notes (0.2.130, verified 2026-12-03): neither of the two "modern"
targets is usable for RAW STATIC hosting (no bundler, no native .wasm module
imports). `--target module` emits `import source wasmModule from
"./wtefit_bg.wasm";` — a native Wasm-ESM import syntax that current stable
engines do NOT parse (measured: both Chrome 146 and Node 22.12 reject the module
with `SyntaxError: Unexpected identifier 'wasmModule'`). `--target bundler` emits
a static `import * as wasm from "./wtefit_bg.wasm";` that only a bundler
(Vite/webpack) can resolve — also unusable. So we generate with
`--target bundler` (yielding the correct `wtefit_bg.js` + `wtefit_bg.wasm`) and
ship a **HAND-WRITTEN** `wtefit.js` loader in place of bindgen's: it loads the
wasm bytes (fetch in the browser; `node:fs` for `file:` URLs), instantiates with
`wtefit_bg.js` as the import namespace, and calls `__wbg_set_wasm` +
`__wbindgen_start`. `wtefit.js` must never be overwritten by bindgen.

Crate-compile fixes required for the wasm target (both would have been silent
landmines):

* `rand` default features pull `getrandom` (via `thread_rng`/`os_rng`), which does
  not compile for `wasm32-unknown-unknown`. Solution: target-gated dependency —
  native keeps defaults, wasm uses `default-features = false, features =
  ["std","small_rng"]` (32-bit SmallRng is pure-Rust xoshiro128++, no getrandom).
* `std::time::Instant::now()` **panics** on wasm32-unknown-unknown (no WASI clock).
  The fit wall-clock timer is target-gated to `js_sys::Date::now()`.

---

## 2. Mirror test (Rust `--render` vs JS `renderWave`)

Driver: `mirror-test/mirror.mjs` over an esbuild bundle of `render.ts` +
`types.ts`; 78 configs = 16 GUL frames + 30 single-source (all TYPES) + 16 Noise
(seed sweep) + 12 combine + 4 warp-stack (all 15 warp types split across an
8-warp output stack and per-source stacks).

```
GUL      n=16  max|Δ| unq=2.220e-16  quant=2.220e-16
TYPES    n=30  max|Δ| unq=1.416e-15  quant=3.331e-16
NOISE    n=16  max|Δ| unq=0.000e+0   quant=0.000e+0   ← bit-exact (mulberry32 bit-ported)
COMBINE  n=12  max|Δ| unq=4.940e-14  quant=1.776e-15
WARPS    n=4   max|Δ| unq=8.604e-16  quant=4.441e-16
overall: unquantized = 4.940e-14, quantized = 1.776e-15   (threshold 1e-9)  PASS
```

Render.ts oddities deliberately mirrored (all reproduced in Rust, all consistent
across Rust/JS):

1. **Waveshape `Sin` ignores Drive** — `Math.sin(π·v/2)`; the Drive param is dead.
2. **q8 zero bias is off-grid** — `b = 0.0` quantizes to q=128 → +0.0039216
   (JS `Math.round(127.5) = 128`; half rounds toward +∞ = `js_round`).
3. `frac` is **floor** semantics (`x − floor(x)`), not truncation.
4. **Stairs** = `Math.round(4·frac(x) − 0.5)·0.5` → levels {0, 0.5, 1, 1.5}.
5. **Chirp**: `x = h·t + p` is *not* frac'd before `x·x` (unbounded non-linear phase).
6. `mirror` is applied **last, after the clip**; `invert` before the output warps.
7. Noise seed = `frame·7919 + h·131` (h the raw f64) + `floor(t·256)`, mulberry32.

Advisory (not touched, per scope): `wte_compress.ts` has a 4th bug — the 5-bit
source-type wire field is written via `warpTypeIdx(src.type)`, so the C++ decoder
reads every source as Sine. Never build packets through that JS encoder; the
3-way test uses its own Python packet builder mirroring `wte_wire_encode`.

---

## 3. Three-way test (Rust vs JS vs C++ `wte_harness --packet`)

Rows: Rust CLI `--render` (quantized, f64) / JS `renderWave` with fitter-snap /
C++ `wte_harness --packet` (float32, real production headers, 128-entry sine LUT).
Tolerances: Rust↔JS < 1e-9, C++ ≤ 5e-4.

**Selfcheck — 12/12 PASS** (wire-clean recipes; the C++-safe primitive set):

```
sine       rust↔js 1.1e-16  cpp 7.58e-05   saw_wf     rust↔js 5.6e-17  cpp 1.95e-05
am_ws      rust↔js 2.8e-17  cpp 1.33e-05   mul_bc     rust↔js 0.0      cpp 0.0
add_math   rust↔js 4.4e-16  cpp 6.87e-05   cz         rust↔js 5.6e-17  cpp 3.81e-05
fm         rust↔js 8.6e-16  cpp 1.35e-04   noise      rust↔js 1.1e-16  cpp 6.04e-05
min        rust↔js 1.1e-16  cpp 7.58e-05   max        rust↔js 1.1e-16  cpp 7.39e-05
wrap       rust↔js 0.0      cpp 6.63e-07   dis        rust↔js 0.0      cpp 2.85e-07
overall: rust↔js = 8.604e-16 (limit 1e-09)   C++ = 1.346e-04 (limit 5e-04)   PASS
```

C++'s worst cases are the LUT-sine floor (~7.6e-5) — expected, not a bug.

**Fit-recipe mode — the four real smoke fits (§4).** Rust↔JS = **0.0 (bit-exact)**
on all four. C++ exceeds the 5e-4 limit on all four, each fully attributable to a
documented platform divergence (§6.2) — this is the expected "C++-unsafe" outcome
for fitted recipes (fitters discover Stairs/Wave Pkt/Noise/Tahn/Bitcrush stacks),
and the point of the exercise is that Rust and JS never disagree:

| recipe | rust↔js | cpp-vs-rust | attribution (measured by bisection) |
|---|---|---|---|
| smoke_6049_fast | 0.0 | 9.848e-01 | Stairs formula shift (src2 alone = 9.94e-01) + osc_sinf f32 LUT straddling a Bitcrush quantization bin (one-sample 1-bin = 7.8e-3) |
| smoke_6147_precise | 0.0 | 6.250e-02 | Wave Pkt `exp_neg_pos` Taylor breakdown (2.92e-02 at frame ends) quantized by 6-bit Bitcrush — exactly 2 bins of 0.03125 |
| evil_click | 0.0 | 9.320e-01 | Noise seed/f32 class (3.07e-02 floor) amplified through Waveshape-Tahn `fastertanh2f` (~2.7e-2) + 5-bit Bitcrush bin straddle |
| evil_ripple3 | 0.0 | 2.500e-01 | Chirp/LUT floor + 3/4-bit Bitcrush bin straddle (2 bins of 0.125) |

---

## 4. Smoke fits (final binary, `--seed 7`)

| # | input | budget | recipe (sources / out warps / psr) | rmsErr | maxErr | corr | wall |
|---|---|---|---|---|---|---|---|
| a | `80 Morph 271/Roikat_6049_00.wav` | fast | 4 [Sine h=0.816 · Organ h=5.208 · Stairs h=0.251 · Square h=0.502] / 7 [Additive Shape, Asym, Formant, Bitcrush 12, Bitcrush 8, Formant, Asym] / 3 Asym | **0.0244** | 0.1312 | 0.9994 | 25.3 s |
| b | `59 Fold 141/Roikat_6147_00.wav` | **precise** | 4 [Ring Sine h=0.816 · Half Sine h=2.635 · Sync Saw h=4.078 · Wave Pkt h=5.961], mirror / 8 [Additive Shape, Bitcrush 6, Formant, Exponent, Formant, Additive Shape, Bitcrush 7, Bitcrush 6] / 3 Asym | **0.0941** | 0.6123 | 0.9828 | 88.8 s |
| c1 | `evil_click.wav` (synth: bipolar impulse in silence) | fast | 4 [Noise + 3 Chirp], mirror / 8 [Bitcrush 5, Exponent, Waveshape Tahn, Additive Shape, Bitcrush 6, Additive Shape, Bitcrush 7, Formant] / — | **0.0112** | 0.0871 | 0.9799 | 25.2 s |
| c2 | `evil_ripple3.wav` (synth: period-3 ripple, 3 ∤ 256/512) | fast | 4 [Chirp ×4] / 8 [Formant, Exponent, Bitcrush 4, Formant, Exponent, Bitcrush 3, Formant, Bitcrush 4] / 4 Asym | **0.7342** | 1.2500 | 0.4460 | 21.8 s |

Reading:

* (a)/(b) are the required real-corpus fits. The fast result on 6049 reproduces the
  pre-CMA-ES-fix run **bit-identically** (same sources, warps, metrics), which
  double-checks the CMA-ES bug fixes (§6.1) are behavior-preserving for the
  pipeline as a whole. The precise fit on 6147 spends the 80 k-eval budget chasing
  the sharp "fold" — corr 0.983, rmsErr 0.094 — a hard shape (maxErr 0.61 at the
  fold edges).
* (c1) shows the mechanism *can* synthesize a transient: 4 low-gain oscillators +
  aggressive output warping reach corr 0.98 on a spike target (target rms is only
  0.055, so the absolute error is tiny).
* (c2) is the honest failure/limit case: a period-3 ripple is incommensurate with
  the 256-point grid (beat period 768 samples) — no 30-shape/warp recipe can
  represent it; the optimizer lands in an amplitude-collapse local optimum
  (fitRms 0.302 vs target 0.816). Reported as-is; that is the documented ceiling
  of the mechanism.

De-facto CMA-ES: budget 12,000 evals (fast) / 80,000 (precise) incl. restarts
(3–5 restarts when rms > 0.05). Wall (browser) ≈ 10–35 s fast, ≈ 25–55 s
precise after the stage-1/2 speed pass — see §7. (The pre-iteration baseline
was 6,000 evals fast and ≈ 18–25 s / ≈ 89 s in the browser; the CMA-ES stage
dominated both, which is what §7.1 measured and §7.2–7.3 fixed.)

---

## 5. Artifacts & exports

`websim/app/static/wtefit/` — three files:

| file | size | |
|---|---|---|
| `wtefit.js` | 2,318 B | **hand-written** ESM loader (see §1 notes) — exports `init`, `fit_wav`, `version` |
| `wtefit_bg.js` | 4,968 B | bindgen glue (`--target bundler`) |
| `wtefit_bg.wasm` | 241,717 B | |

Usage (designed for a Web Worker — `fit_wav`/`version` are synchronous once
initialized):

```js
import { init, fit_wav, version } from './wtefit.js';
await init();                       // once; loads + instantiates the wasm
version();                          // "0.1.0"
const json = fit_wav(uint8ArrayOfWav, 'fast');   // or 'precise'
// JSON contract (fixed):
// { version: 1, source, points: 256,
//   target: f64[256],   // ADDITIVE (2026-12-03): the resampled target frame
//                       // the fit approximated (natural space) — the UI's
//                       // "original" side of the A/B listen. Old files lack
//                       // it (deserializes to [] via #[serde(default)]).
//   config: WaveConfig,
//   metrics: { targetRms, fitRms, rmsErr, maxErr, corr }, budget, ms }
// warp ids "w1"…; no Math warps generated; errors thrown as JS exceptions
// ("not a RIFF/WAVE file (bad magic or truncated header)" etc.)
```

**Correction to the original §5 claim** (verified by the orchestrator,
2026-12-03): the original `--target module` artifact did NOT work in any runtime
available here — `import source wasmModule from "./wtefit_bg.wasm"` is rejected by
both Node 22.12 and **Chrome 146** (measured: `SyntaxError: Unexpected identifier
'wasmModule'` in both; the "browsers execute the import natively" sentence above
was wrong). The hand-written `wtefit.js` loader replaces it. Verification of the
CURRENT artifact:
* Node 22.12: `await init()` → `version()` = "0.1.0"; `fit_wav` on a 4-sample
  test wav → valid JSON, rmsErr 0.0007372149723613178, corr 0.9999864843622607.
* Chrome 146 (headless, module script, CDP): same call sequence → **bit-identical
  metrics** (rmsErr 0.0007372149723613178, corr 0.9999864843622607), fit 14.2 s.

CLI: `wtefit-cli <file.wav> [--fast|--precise] [--seed N] [--out out.json]`;
`wtefit-cli --render <recipe.json> [--frame N]` →
`{"points":256,"frame":N,"unquantized":[…],"quantized":[…]}` (f64; the mirror
test's Rust row).

---

## 6. Decisions & limits

### 6.1 CMA-ES — three real bugs found and fixed this session

The first `cargo test` run exposed that the hand-rolled CMA-ES did not converge on
a trivial 8-D quadratic (plateaued, then diverged to σ→1e30). Root causes, all in
`src/cmaes.rs`:

1. **λ formula**: `(3.0 * n as f64).ln()` computes `ln(3n)`, not Hansen's
   `3·ln(n)` (operator precedence) → λ=7 for n=8 (should be 10); λ=8 for n≈30
   (should be 14) — starved populations.
2. **μeff**: computed `(Σw)²/Σw̃²` with the denominator over *normalized* weights →
   μeff ≈ 44 (must be ≤ μ). Cascaded into **c1 = −9.0** (negative!), cc > 1,
   cs > 1, χλ ≈ 0.41 → σ grew ×4.8 per generation.
3. **Covariance update**: non-standard diagonal-only correction with wrong
   coefficients; replaced with Hansen's standard
   `C ← (1−c1−cmu+c1·hσ(2−cs)cc)C + c1·pc·pcᵀ + cmu·Σwᵢz⁽ⁱ⁾z⁽ⁱ⁾ᵀ`.

Regression coverage added: quadratic test (never worse than start, <2% of start at
4,000 evals, finite, budget respected, seed-deterministic) + n=1/budget-10 tiny
case. After the fixes the 8-D quadratic reaches 1.3e-4 of start at 4,000 evals,
and the real fits (sine sanity + 6049) reproduce pre-fix results bit-identically —
the fixes changed the optimizer's interior behavior but not the pipeline's answers.

Other decisions (carried through the session, restated):

* Symmetry search runs modifier-free in the transformed target space; the winner's
  invert/mirror is applied by `fit_bytes` after search (avoids double-application).
* CMA-ES operates in a normalized `[0,1]^n` `VarSpace` (enabled sources' h/p/g/b →
  output-warp non-enum params → per-source warp params; enums and render-inert
  Bitcrush Rate excluded); the objective snaps candidates to the wire grids, so the
  loss is always evaluated on the *quantized* render.
* Greedy source stage: per-type LUT over `x∈[0,18)` (coarse + rescan), Wave Pkt /
  Noise exact-searched, Additive Shape via sine-Gram inverse, Mix 1-D grid; warp
  stage: coarse q12 grid + ±16/±3 step-1 refinement, keep if Δrms ≥ 1e-5, caps
  ≤8 output / ≤7 per-source warps.
* Wasm seed is fixed (12345); the native CLI takes `--seed`. Determinism holds per
  seed on a given build.

### 6.2 C++ renderer divergences (all in `platform/` — out of scope, documented)

Measured via targeted bisection of the 3-way fit runs (values are the observed
max|Δ| against Rust/JS on the affected recipes):

| id | divergence | magnitude | seen in |
|---|---|---|---|
| a | Noise seed uses `(uint32)(h+0.5)·131` (integer-rounded) vs TS raw `h·131` | ~3e-2 (floor) | evil_click |
| b | `fracf` truncates toward zero, not floor (negative args) | up to full step | (restricted in selfcheck) |
| c | Wavefold missing `Math.abs` (clips for v ≳ 0.9995) | up to ~2 | (restricted) |
| d | `fastatanf` rational fit error ~1e-2 despite 1e-4 comment (S-Curve, Smooth Sq, Waveshape Atan) | ~1e-2 | (restricted) |
| e | `fastertanh2f` = x(27+x²)/(27+9x²), error ~1.6e-2–2.7e-2 at \|x\|≈1–1.7 (Waveshape Tahn) | ~3e-2 | evil_click |
| f | **`exp_neg_pos` 4th-order Taylor is only valid to x≲1.2** — the comment claims x∈[0,2.5] @1e-5; at x=2 it yields 0.333 vs e⁻²=0.1353 | 0.0305 (Wave Pkt envelope at frame ends) | 6147 |
| g | Stairs formula: JS `round(4·frac−0.5)·0.5` (levels 0..1.5) vs C++ `(2frac(4u)−1)·0.5` (levels −0.5..1) | 0.994 | 6049 |
| h | `osc_sinf` 128-entry half-period LUT, f32: floor error ≤7.6e-5 — **and its f32 vs f64 argument difference straddles downstream Bitcrush quantization bins**, jumping full bin widths (7.8e-3 for 12-bit… 0.125 for 3-bit) | ≤0.125 per straddled bin | all fits with Bitcrush |
| i | render.ts quirk (consistent both sides, not a divergence): Waveshape Sin ignores Drive | — | — |
| j | q8 bias zero off-grid (+0.0039216) — consistent both sides | — | — |

Note the previously "safe" classification of (f) is retracted: Two Bumps' far tail
stays small only because the true value there is ~1e-8, but Wave Pkt's
`8(t−0.5)² ∈ [0, 2]` sits squarely in the Taylor breakdown region — any fitted
recipe containing Wave Pkt will exceed the C++ tolerance.

### 6.3 Limits

* Targets incommensurate with the 256-point grid (evil_ripple3: period 3) cannot be
  represented; the fitter reports the (bad) best recipe it found rather than
  refusing — no quality gate in the JSON contract.
* C++ parity (≤5e-4) is guaranteed only for the C++-safe primitive set (selfcheck
  recipes); real fits will trip (a)/(e)/(f)/(g)/(h) as measured.
* Fixed budgets (6 k / 80 k evals) and fixed restart policy (3–5 if rms > 0.05);
  no adaptive budget. `Bitcrush Rate` is excluded from optimization
  (render-inert at the searched default). Wasm fit uses a fixed seed.
* 256-point target comes from the 31-tap FIR decimation — the target is what it is
  (documented in `resample.rs`); filter choice affects fit quality only, never
  Rust/JS/C++ render parity.

---

## 7. Speed & quality iteration (2026-12-03, corpus-gated)

Corpus: `Roikat_6042` — 64 frames of one real wavetable (512 pt / 44.1 kHz /
mono PCM16), diverse (1→33 zero-crossing cycles/frame, RMS 0.45–0.75). Working
subset for iteration: 10 frames (00, 08, 16, 21, 24, 25, 32, 40, 52, 60);
full 64 for before/after. Gate: no per-frame rmsErr regression beyond
max(1e-4, 5% of baseline) — quality first, speed second.

### 7.1 Stage 0 — measurement (`FitTiming`, `--time`, `max_err_idx`)

Stack laps per pipeline stage (branch-only when disabled; target-neutral,
bit-identical verified on 6049). `wtefit-cli --time` prints
`[wtefit:time] {"stages":{…},"cmaesEvals":N,"ms":N}` on **stderr** (stdout
contract untouched). Contract gains `metrics.maxErrIdx` (additive,
`#[serde(default)]`).

Stage-0 finding — the coarse-rank/LUT hypothesis was OVERTURNED: 6049 fast
(28.7 s) = warps **18.4 s (64%)** + rank 7.9 s (28%) + rescan 1.2 s +
cmaes_main 1.2 s (9,586 evals ≈ 120 µs/eval). The warp coordinate-ascent grid
(256 steps/param × 14 candidates × up to 8 output rounds + per-source rounds
≈ 153k renders) was the hog.

### 7.2 Stage 1 — speed (final shipped values)

| lever | change | effect (6049 fast, native) |
|---|---|---|
| symmetry pre-pass | all 4 invert/mirror combos at SKELETON-only level; full pipeline only for combos within **K·best+ABS** (default 3×+2e-2); the full pass **reuses the pre-pass skeleton** (`FitParts` cache) — rank/rescan run ONCE per combo, not twice | rank 8×→4× (3.96 s on 6049); combos that lose early cost ~70% less |
| warp two-pass | screen ALL candidates on a 64/128-step grid; full **256/512**-step grid + local ±16/±3 refinement only for the **top-3 survivors** (`WTEFIT_WARP_TOPN`) | warps 18.4 s → **1.1 s** (6049); corpus gate: 256/512 refined grid is quality-neutral vs baseline, 128/256 lost up to 0.033 rms |
| CMA-ES plateau stop | `Plateau{window:25, tol:1e-6, floor:3e-5}` — stops when 25 generations make no meaningful progress or the fit is near-exact | easy frames: 9,586→1,304 evals; hard frames keep running (plateau doesn't trigger) |
| fast CMA budget | 6,000→**12,000** evals (redirect saved time to polish) | |
| rank LUT row | one div+floor per point (bit-identical values to the old 2-div `get`) | carry-walk variant measured SLOWER (branch mispred at h≈16) — reverted to single-div |
| coarse φ | **16 ships** (a 16→8 experiment lost up to 0.031 rms: the coarse φ decides which (type,h) pairs survive the top_pairs cut — the 256-φ rescan only fixes the phase OF A PAIR) | |

Calibration notes (isolated with env knobs, corpus frames 6049 + 6042):
* LUT rows in the 256-φ RESCAN cost ~3% rms → rescan stays EXACT (shape_row).
* The symmetry pre-pass alone did NOT explain an early regression: the real
  culprits were the warp screen (a candidate losing the coarse grid can still
  win after refinement → refine top-3, not just the winner) and coarse φ8
  (wrong (type,h) pair ranked into the top-40 cut). Both reverted/tuned.
* Skeleton-order diagnostic (`--diag-sym`): skeleton ranking ≠ full ranking is
  common, so the pre-pass margin must stay generous (3×+2e-2 lets near-ties
  through).
* Warp grid 128/32 + top-3 vs 256/64 + top-3: frame-by-frame mixed (22: better
  with 128; 00/30: worse). 256/64 + top-3 passed all 14 previously-regressed
  frames at ≤ baseline → 256/64 ships (still ~2× faster than the old
  all-candidates-refined 256/512).

**Result (native, single-core, clean solo wall):** 1.4–2.3× faster, quality
held at the gate tolerance on every frame.

| frame | mode | baseline | final | speedup | rms (base → final) |
|---|---|---|---|---|---|
| 6042_00 (easy) | fast | 24.0 s | **12.0 s** | 2.0× | 0.00493 → 0.00496 |
| 6042_22 (mid) | fast | 41.2 s | **24.1 s** | 1.7× | 0.16254 → 0.16428 |
| 6042_08 (hard) | fast | 31.0 s | **21.9 s** | 1.4× | 0.12784 → 0.12886 |
| 6042_08 (hard) | precise | 90.5 s | **38.9 s** | 2.3× | 0.12249 → 0.12268 |

Where the time goes: warp stage 14.7→3.2 s (00) / 28.2→14.0 s (22) from the
two-pass + top-3 refine; CMA-ES plateau-stop (00 fast: 9,586→1,329 evals;
08 precise: 280k→8.7k evals); rank cache across symmetry combos. Corpus
(full 64 fast + 10 precise): **0 per-frame rmsErr regression** beyond
max(1e-4, 5%); mean rms 0.13230→0.13320 (noise), mean maxErr 0.4377→0.4378,
mean corr 0.95753→0.95693. Medians (corpus, single-core): fast 33 s →
~20 s, precise ~101 s → ~37 s.

**Browser (Chrome 146, real measured, shipped wasm):** fast 10.7 s (easy) —
29.7 s (hard); precise ~52 s (hard). Old baseline was ≈ 25–55 s fast /
90–140 s precise.

### 7.3 Stage 2 — quality (skeleton-level + UI)

Corpus residual analysis (worst-10, `worst10.md` ASCII TGT/FIT/ERR): the
failing frames all share one signature — **sharp, narrow, asymmetric lobes**
(spike/fold features). A 4-slot sum of periodic shapes cannot place narrow
local features; the optimizer compromises into smaller, smoothed or inverted
lobes (sign-flipped spikes on 59/60/23, amplitude-collapsed halves on 21/52,
missing spike pairs on 61). Diffuse error (top-5%-mass ≈ 0.13–0.19) with the
error mass in the feature regions — NOT a local-optimizer failure: even
precise (80k CMA evals) lands within 0.001 of fast there. This is the
**mechanism ceiling** — the stage-3 decision point (user's A/B bar).

What stage 2 changed (all corpus-gated, all nearly free):

* **Beam skeletons** — the greedy commits slots one at a time (each choice
  scored against the PARTIAL render); the beam enumerates the top-2 candidates
  per slot (≤16 Sum-only skeletons, incl. the greedy base) and scores each by
  an EXACT full render. Cost ≤16 renders (~2 ms). The top-3 feed the CMA-ES
  RESTARTS ONLY (extra diversity, same role as the old single-slot-swap
  `alt_skeletons`). The main pipeline stays on the greedy base: running it on
  the beam best (skeleton-only score) changes the CMA trajectory and landed in
  a WORSE local optimum on corpus frame 6042_27 (0.0982 vs 0.0930 greedy —
  the only gate regression in the first run; greedy-main + beam-restarts fixed
  it at 0.0940, within tolerance). `WTEFIT_BEAM=0` disables (calibration).
* **Top-5 candidate pool per slot** (was top-3) — wider beam/restart pool for
  the same rescan cost (only exact scoring pays +2 renders/slot).
* **Degenerate-warp pruning** — post-fit fixpoint pass drops warps whose
  removal costs ≤ max(1e-4, 0.0015·rms). The warp adder keeps anything beating
  the current by ≥1e-5, so near-degenerate warps (a 3rd Bitcrush, a tiny Asym)
  piled up chasing noise; pruning yields shorter, more editable recipes at a
  bounded cost. `WTEFIT_PRUNE=0` disables.
* **UI (ImportWave.svelte)** — third canvas: **Diff (target − fit)**, pointwise
  natural-space residual (the same space rmsErr/maxErr live in), fixed [-1,1]
  scale, dashed maxErr-column marker (suppressed below 1e-3), theme-aware,
  redraws on local-recipe edits and theme switch; placeholder until a modern
  fit (256-pt `target`) exists. New **rel** badge = rmsErr/targetRms in %
  (the honest single-number quality readout). Load-file resets fit state, so
  the diff can never show a stale target.
* **maxErrIdx** in the JSON contract (additive) — feeds the marker and future
  per-wave ceiling reporting.

Net quality effect (full corpus gate, 64 fast + 10 precise): **0 regressions**
beyond max(1e-4, 5%); mean rms 0.13230→0.13320, mean maxErr 0.4377→0.4378,
mean corr 0.95753→0.95693 — i.e. neutral, not a quality win. Early single-
frame deltas (frame 08 maxErr 0.432→0.416, frame 40 rms 0.182→0.179) are
seed noise at the corpus level. The honest expectation: stage 2 buys shorter,
more editable recipes (pruning) and restart diversity (beam) — the mid-range
frames hold, the worst-10 are mechanism-limited and stage 2 does not move
them (see §7.5).

### 7.4 Tuning knobs (env, native only; wasm keeps shipped defaults)

| var | default | meaning |
|---|---|---|
| `WTEFIT_PLATEAU` / `_WINDOW` / `_TOL` / `_FLOOR` | on / 25 / 1e-6 / 3e-5 | CMA-ES plateau stop (`0` disables) |
| `WTEFIT_SYM_K` / `WTEFIT_SYM_ABS` | 3.0 / 2e-2 | symmetry pre-pass margin |
| `WTEFIT_GRID_STEPS` / `WTEFIT_GRID_SCREEN` | fast 256/64, precise 512/128 | warp refined grid / screen grid |
| `WTEFIT_COARSE_PHI` | 16 (both) | coarse phase candidates in rank |
| `WTEFIT_WARP_TOPN` | 3 | survivors refined per warp round |
| `WTEFIT_PRUNE` / `WTEFIT_PRUNE_REL` | on / 0.0015 | degenerate-warp pruning |
| `WTEFIT_BEAM` | on | beam skeletons as CMA restart structures (`0` = greedy base only) |
| `WTEFIT_CMA_EVALS` | fast 12000 / precise 80000 | total CMA-ES eval budget (calibration) |

`--diag-sym` prints per-combo skeleton vs full rms (pre-pass margin
calibration).

### 7.5 What remains (stage 3 — user's bar)

1. **Mechanism extension** — per-source gating/windowing or a raw-slot would
   let the recipe place the sharp-lobe features the worst-10 need (wire +
   C++ decoder + ARM + web parity — a separate project).
2. **Per-wave ceiling report** — flag frames whose residual mass sits in
   sharp-feature regions (detectable from the diff: narrow high-|err| bursts)
   as "mechanism-limited" rather than "fit failed".
3. **Raw 256-pt table bypass** — if the device accepts raw wavetable upload,
   store the resampled frame directly for inexpressible targets (zero
   mechanism cost; the A/B "original" side already ships `target[256]`).

### 7.6 Case study: Roikat_6042_02 — "the fitter won't pick the sine"

The frame looks like a sine (h=1, φ=0) with triangles on top, and the fit
recipe has no Sine source (Pinch + Cubed + Cubed + Asym Tri + Additive Shape).
Spectrum of `target[256]`: fundamental 1.043 (pure sine phase), ALL even
harmonics 0, odd k=3..15 nearly FLAT (0.09/0.12/0.16/0.14/0.10, peak k=7).
A true triangle decays 1/k² (0.11/0.04/0.02) — so the "triangles" are a wide
odd-harmonic ridge (a peaked sine in the original table), not a triangle.
Measured (CLI `--render`, exact rms vs target):

| recipe | rms |
|---|---|
| fitter (Pinch h≈0.94 carrier + Additive Shape + …) | **0.0774** |
| Sine h=1 + Additive Shape(k3,5,7 from DFT) | 0.1521 |
| Sine h=1 + Waveshape(Atan, 1-D drive scan) | 0.1897 |
| Sine h=1 + Triangle (joint LSQ — triangle coef → 0.000) | 0.2145 |
| Sine h=1 only | 0.2161 |
| floor: k≥9 tail, unreachable by the 8-harmonic warp | 0.1395 |

Slot-1 rank reproduction (LSQ g+b of one shape vs target): **Pinch h=1 is #1
(0.1649), Sine h=1 is #2 (0.2168)** — the fitter sees the sine; Pinch simply
explains more variance (fundamental + built-in odd harmonics). So the recipe
is not wrong, it is 2–3× BETTER in rms than the visually-obvious one; the
opacity is a by-product of the mechanism's structure: any correlated carrier +
Additive Shape (a global 8-term Fourier series, absolute k=1..8, inserted by
exact linear LSQ) does the spectral work. The 8-term ceiling is exactly why
sharp-edged frames fail (§7.3).

Cheap fitter-side options (not implemented, need a user call):
* **Sine prior in the beam** — always include Sine(h≈1..2) among skeleton/
  restart candidates even outside the top-2 rank (+1–2 renders). Yields
  interpretable recipes wherever the sine genuinely wins the exact score.
* **DFT skeleton competitor** — build a structurally-"human" candidate
  (fundamental from the strongest DFT bin + odd-harmonic carrier + DFT-
  initialized Additive Shape) and let it compete in the beam on exact rms.

---

## 8. Stage 3A — Additive Hi (k=9..16) + fitter speed fix (2026-12-03)

Scope note: from stage 0 (Math removal) on, the work is no longer confined to
`websim/wte-fit/` — every mechanism change touches the whole WTE stack (TS
catalog/renderer/encoder, C++ enum/catalog/renderer/wire, Rust fitter,
harness, UI). This section is part of the same multi-package work; each
package was its own commit with its own gate.

### 8.1 What

The §7.6 case study ended at a mechanism question: 8 harmonics is a ceiling.
Stage 3A extends the additive mechanism from k=1..8 to k=1..16.

* New output warp **Additive Hi** — the Additive Shape mechanism on the
  harmonic block **k=9..16**: `y = v·(1−Mix) + (v + Σ₉¹⁶ a_k·sin(2πkt))·Mix`,
  9 params (8 amplitudes `9`..`16` ∈ [−1,1] def 0 + `Mix` ∈ [0,1] def 0.5).
  Type index **14** — the slot vacated by the Math removal (stage 0), so no
  renumbering, no tombstone; `WARP_COUNT` back to 15. The catalog is
  self-describing (per-type param count), so **no wire version bump**;
  defaults = identity, so every pre-existing packet decodes byte-identically
  (GUL fixture verified: 214 B, unchanged).
* Chaining gives the full 16-term series: `Additive Shape` (k=1..8) +
  `Additive Hi` (k=9..16) in one output stack, each block solved by exact
  linear LSQ at insertion.
* Math warp removed from the whole stack (stage 0): UI, types, encoder,
  render, C++ catalog/decoder/wire, Rust fitter, harness, tests. 15 warps.

### 8.2 Fitter integration

`FitCtx` precomputes the 16 sine basis columns over the 256-pt grid and two
8×8 Gram-matrix inverses (blocks k=1..8 and k=9..16). The additive insertion
path is generalized from `ty==13` to `ty==13||14`: same 16-step Mix probe,
exact LSQ per Mix (one Gram solve), q12-snap of the solution. `OUT_CANDIDATES`
puts 14 right after 13. The coarse probe pass skips both additive types
(their defaults are identity — the LSQ does the probing).

### 8.3 Sweep clip fix (found by the parity gates)

The C++ harness "float" row is PRE-clip; the JS golden `renderWave` clips the
row to [−1,1] (render.ts), and production `WteTable::regen` clamps to int16.
So `sweep.py` now clips the float row to [−1,1] before the 3-way compare.
All pre-Additive-Hi recipes were unaffected (natural range ≤1) — the fix is
inert for them.

### 8.4 The speed regression the corpus gate caught

The naive integration (9 params treated as ordinary q12 coordinate ascent)
made **fast 3× slower** (median 20.0 s → 58.6 s on the 64-frame corpus,
8 workers) despite the quality gain — the corpus gate exists exactly for
this. Cause: the LSQ already places all 8 amplitudes at their exact
wire-grid optimum (given the best Mix on its grid); the following
9-param ascent (coarse grid + local windows) just re-discovered them.

Fix (both corpus-gated):

1. **Screen pass**: an additive warp returns immediately after the LSQ —
   the LSQ result IS the exact screen score; the refinement pass does the
   local work for survivors.
2. **Refine pass**: the 8 amplitudes skip the coarse grid entirely (the LSQ
   point is already the exact grid point) and go straight to local windows;
   Mix keeps the full grid.

Result: fast median **31.3 s** (p90 38.4, max 48.4) with quality unchanged.

### 8.5 Gates (final binary)

| gate | result |
|---|---|
| corpus fast 64 (vs pre-3A baseline) | **42 improved / 22 same / 0 regressed** (tol max(1e-4,5%)), mean rmsErr **0.1332 → 0.1217** |
| corpus precise 10 | **6 improved / 4 same / 0 regressed**, mean 0.1868 → **0.1647** |
| wte-wire round-trip (production C++ decoder) | ALL PASS, incl. new B.8 (chained 16-harm, 7.1e-5) and B.8b (all-defaults mask-0 → render == bare Sine, 7.6e-5); GUL fixture byte-identical |
| 3-way sweep | **414 recipes = 407 PASS / 7 RESIDUAL (the documented capped set) / 0 FAIL** |
| mirror (Rust↔JS) | 78 configs, max Δ 4.94e-14 |
| three-way selfcheck | rust↔js 8.6e-16, C++ 1.35e-4 |
| cargo test | 16/16 |
| svelte-check | 0 err / 3 pre-existing warn |
| ARM unit + drone-chain wasm | build OK, synced |
| wtefit wasm artifact | regenerated; Node↔native **bit-identical** metrics |
| UI (headless Chrome 146) | 15 warp types in the picker (no Math), Additive Hi row renders its 9 params with correct defaults |

Fast timing, native (64 frames, 8 workers): old median 20.0 s → v1 (no speed
fix) 58.6 s → **final 31.3 s**. Browser ≈ ×2.5–2.7 — the Import Wave hints
were updated from measured corpus times to fast ≈0.5–2 min / precise ≈2–3 min.

### 8.6 Case study 6042_02 (the §7.6 frame)

rmsErr **0.0782 → 0.0540 (−31%)** — at the DFT-16 floor (0.0538), maxErr
0.2813 → 0.2427, corr 0.9949 → 0.9975. The fitter's own recipe:
Pinch h≈0.94 + Cubed 6.9 + Cubed 2.95 + Asym Tri 11.36, output
`Additive Hi + Additive Shape + Exponent` (×3 pairs) — the 16-term series
does the spectral work; the recipe is still mechanism-shaped (no bare sine),
now at the mechanism's own floor.

### 8.7 Top corpus improvements (fast)

| frame | old | new | Δ |
|---|---|---|---|
| 04 | 0.1289 | 0.0797 | −38% |
| 24 | 0.2230 | 0.1707 | −23% |
| 52 | 0.2327 | 0.1916 | −18% |
| 42 | 0.2405 | 0.2020 | −16% |
| 34 | 0.2144 | 0.1763 | −18% |
| 02 | 0.0782 | 0.0540 | −31% |
| 07 | 0.1618 | 0.1338 | −17% |
| 20 | 0.1109 | 0.0897 | −19% |

### 8.8 What remains (measured on 6042_04)

04 is a **spectral-comb frame**: even harmonics exactly 0, odd comb
k=1,3,5,9,11,13,15,17..31; energy 87.6% in k≤8, 99% in k≤16, 100% in k≤32.
Time domain: five narrow positive peaks (h≈0.95–0.99, width 1–7% of period)
+ two narrow negatives. Honest DFT floors: k≤8 0.192 / k≤16 **0.0594** /
k≤24 0.0402 / k≤32 0.0227. The new fast fit is 0.0797 — **above the
additive floor by 0.02** (recoverable by the optimizer, → B1) and its
residual power splits 27% in k≤16 / **68% in k≥17** (unreachable by the
k≤16 mechanism; the catalog's "Spike" source is a WIDE bump, half-width
~46% — the narrowness here is comb interference, not a local feature).
→ Stage 3B: **Additive Ultra (k=17..31)** for the sharp corners; and the
per-frame ceiling badge (package C) should flag 04 as mechanism-limited.
## 9. B+ — sharp-frame package: DFT rival, feature restarts, clip diagnostics (2026-12-03)

User report on the shipped Additive Hi (package 3A): on `Roikat_6042_04`
"некоторые пики пропущены совсем, острых углов нет" — some peaks missing
entirely, no sharp corners. §8.8 had measured exactly this: 04 is a
spectral-comb frame whose fit residual carries 68% of its power in k≥17,
while the fit's OWN spectrum leaks power into k>16 the target doesn't have
(sharp shape edges → broad harmonics). The agreed package, corpus-gated in
order: B1 (DFT-skeleton competitor) → B2 (narrow-aware ranking) → B3
(extremum candidates) → B4 (restart plateau) + clip diagnostics, then
Additive Ultra (§10), then the ceiling badge (§11).

### 9.1 B1 — the DFT rival, and the two design reversals it went through

**Design A (first attempt — measured INERT).** DFT-skeleton sources
(top-k by |complex coefficient|, full A·cos+B·sin via phase) inserted into
the CMA restart pool: restarts got ~1200 evals each and inherited the
greedy warp stack, so the DFT structure was never actually optimized.
DFTSKEL=0/1/2 all gave identical 0.0797/0.0540 on 04/02.

**Design A′ (rival config — still structurally blind).** A full rival
recipe (skeleton + Additive Shape/Hi with amplitudes = the target's DFT
SINE coefficients, Mix=1) + probe render + full-budget CMA polish,
competing on true rms. Measured on the corpus: **0 frames won in 64** —
still inert. Root cause found by direct decomposition on 04: the additive
warps are SINE-ONLY (a_k·sin kt), but 04's target has a large COSINE
component (power 0.048 in k≤16, mostly at the low odd harmonics). Design A
assigned source slots by |A·cos+B·sin| (top = 1,3,5,9 — k=9's cosine is
≈0) and ZEROED the additive sine at source harmonics (throwing away
B₉=0.214). Structural floor of that recipe: **0.0924 — WORSE than the
incumbent 0.0797**. The rival was structurally doomed, not poorly tuned.

**Design B (shipped).** The source/additive split that matches the
mechanism's actual basis: each source slot carries the COSINE part of one
harmonic (a Sine source with p=0.25 is +cos, p=0.75 is −cos, g=|A_k|),
slots go to the largest |A_k| (the cosine is the only part the additive
cannot cover), and Additive Shape/Hi carry the SINE part B_k at **every**
harmonic (no zeroing — source and additive occupy orthogonal halves of
each bin). On 04 the floor drops 0.0797 → **0.0692** (ksrc=4, render
grid).

**LSQ on the render grid (found by the probe-vs-floor gap).** The first
Design-B init used DFT coefficients (2/N·Σ over t=i/N). The probe came out
0.0732 — 0.004 above the floor — because the renderer's grid is
t = i/(N−1) (256 points including the doubled period endpoint), where the
sine/cosine columns are NOT exactly orthogonal. The init is now a real
21-column least-squares solve (DC + cos(C) + sin(1..16)) ON the render
grid (`lsq_columns`, one 21×21 Gram inverse): probe 0.0732 → 0.0716, and
the init is exact up to wire quantization (q8 gain/phase, q12 amplitudes).
CMA polish on top (main-budget CMA-ES, Plateau::production) — final 04
result 0.0716 (0.0703 in the mirror combo, discarded: see §9.5).

**Gate.** `WTEFIT_DFTSKEL`: 0 off / 1 always polish / **2 ship default**
(polish only when the probe already beats the main — the rival then
cannot regress the final selection; best-of-{main, probe, CMA} on true
rms; the winner passes to the prune step like any config).

### 9.2 B2 — narrow-aware ranking: built, measured, REVERTED

The five narrow source forms (Pulse, Wave Pkt, Spike, Two Bumps, Asym Tri)
ranked on a finer φ64 coarse screen on the theory that their sub-grid
phases lose the top_pairs cut at φ16. The corpus gate rejected it in the
opposite direction of the §7 φ8 lesson: **Roikat_6042_09 went 0.0673 →
0.0905** — the finer screen PROMOTED narrow forms into the cut that the
coarse grid had correctly demoted; the promoted skeleton lost to the true
winner after full optimization (final recipe degenerated into a repeated
Additive-Shape/Formant stack). The φ16 floor is now corpus-calibrated in
BOTH directions; the per-type φ idea is documented in the source as a
trap. Kept from B2: the narrow-FEATURE census below.

### 9.3 B2′/B3 — narrow-feature restarts (kept)

`narrow_features(target)`: local extrema that are tall (|v| ≥ 0.25) AND
narrow (width @50% height ≤ 8 pts ≈ 3% of period), top-2 by |v|/width.
Each gets a Spike (h=1, peak at the feature phase, g=|v|) placed in the
LAST (weakest) slot of a copy of the greedy base — the greedy skeleton has
no mechanism to place a local bump at all, and even a φ16 rank screen can
miss a sub-grid feature's exact phase. ≤2 exact-scored renders per frame;
the candidates ride the structure-preserving CMA restarts (B3's intent —
candidates at the target's extrema — folded into this: the feature census
IS the extremum census, with a narrowness/tallness gate).
`WTEFIT_FEATREST=0` disables. Corpus: **0 frames changed** on the Roikat
corpus (none is spiky enough to trigger it) — pure safeguard, zero cost
when inert, kept default-on.

### 9.4 B4 — restart plateau floor knob

`WTEFIT_RESTART_FLOOR` (default = the production floor 3e-5, i.e. behavior
unchanged): the CMA-ES restarts may stop at a different plateau floor than
the main run. Corpus run with the default: no behavior change (gated with
the package anyway).

### 9.5 The invert/additive commutation finding (pre-existing, benign)

Instrumenting the symmetry combos exposed a latent asymmetry: `invert` is
applied BEFORE the output warps in `render`, and the Additive warps are
`v + a·Mix` — so `W(−v) = −v + a·Mix ≠ −W(v)`. An invert-combo probe can
therefore look much better than its natural-space value (04: probe
0.0703 vs natural 0.99). Pre-existing (the main pipeline also puts
additive output warps on frames); BENIGN because the final selection is
always on the natural rms — such combos simply lose. Documented on
`dft_rival`; not fixed (fixing it would change the golden semantics).

### 9.6 Clip diagnostics (mentor point 4)

Additive contract fields (old .fit.json deserialize to 0 via
`#[serde(default)]`): `targetClippedPct` / `fitClippedPct` — % of points
at/beyond the rail (|x| ≥ 0.999) in target and fit. A clipped TARGET means
the mechanism must reproduce hard rails; a clipped FIT means the
optimizer is punching peaks past the rail. Measured: 04 0.0/0.0%,
02 2.3/3.1%, 00 2.0/7.4% (fit overshoots the rail on 00 — the mechanism
cannot ring that hard without the k≥17 band).

### 9.7 Gates (final binary — DFTSKEL=2 default, featrest on, B4 default)

| gate | result |
|---|---|
| corpus fast 64 (vs pre-3A baseline) | **43 improved / 21 same / 0 regressed** (tol max(1e-4,5%)), mean rmsErr **0.1332 → 0.1213** (better than the Additive-Hi 0.1217 — the rival gains on 04 and 03) |
| corpus precise 10 | **6 improved / 4 same / 0 regressed**, mean 0.1868 → 0.1647 (identical to Additive-Hi — the rival is inert at precise on this corpus; no regression) |
| featrest-only run (isolation) | 42 improved / 22 same / 0 regressed, mean 0.1217 (= baseline — inert safeguard) |
| B2 narrow-φ64 run (isolation, REVERTED) | 09: 0.0673 → 0.0905 (1 regression — the trap that killed it) |
| cargo test | 16/16 |
| wte-wire round-trip | ALL PASS; GUL fixture byte-identical (214 B — no wire changes in this package) |
| 3-way sweep | **414 = 407 PASS / 7 RESIDUAL (documented caps) / 0 FAIL** — unchanged (no TS/C++ changes) |
| mirror (Rust↔JS) | 78 configs, max Δ 4.94e-14 (unchanged) |
| three-way selfcheck | rust↔js 8.6e-16, C++ 1.346e-4 (unchanged) |
| svelte-check | 0 err / 3 pre-existing warn |
| ARM unit + drone-chain wasm | provably unaffected — the changed files are `websim/wte-fit/src/{fit,mech}.rs` only (the fitter is not in the ARM unit or the chain worklet) |
| wtefit wasm artifact | regenerated (bindgen 0.2.130 bundler + hand-written loader restored); Node 22 ↔ native **bit-identical** (rmsErr 0.07158743647210379 both) |

### 9.8 6042_04 before/after (the user's frame)

| | rmsErr | maxErr | recipe |
|---|---|---|---|
| pre-B+ (Additive Hi) | 0.0797 | 0.3427 | Trapezoid 0.38 + Cubed 3.01 + Sharkfin 5.15 + PD Sine 10.98, out = degenerate 8-warp stack (3× Exponent, 2× Additive Hi, 3× Additive Shape) |
| B+ (DFT rival wins) | **0.0716** | 0.2660 | 4 pure-cosine Sines (k=1 g≈0.243, k=3 g≈0.165, k=5 g≈0.071, k=11 g≈0.078, all p=0.25/0.75) + Additive Shape + Additive Hi (B_k init, Mix=1) |

The recipe now LOOKS like the frame: a 16-term odd comb — the mechanism's
own structure instead of shape edges leaking into k>16. The remaining
0.0716 → 0.0534 gap (render-grid LSQ floor WITH the k=17..31 sine band) is
exactly the Additive Ultra (§10) — it converts 0.0716 → ~0.053, and the
ceiling badge (§11) then flags the rest as "механизм ограничен".

## 10. Stage 3B — Additive Ultra (k=17..31), wire v2 (2026-12-03)

The k=17..31 sine band. A new output warp type (index **15** — the LAST
one that fits the 4-bit wire type field), 16 params: 15 amplitudes
`17`..`31` ∈ [−1,1] (def 0) + Mix ∈ [0,1] (def 0.5) — the `WTE_MAX_WARP_PARAMS`
ceiling. Chained with Additive Shape + Additive Hi = a 32-partial series,
the mechanism's linear reach.

### 10.1 Why a wire version bump

The warp param mask was 9 bits wide (Shape/Hi have 9 params). 16 params
need a 16-bit mask — a **layout change**, so `WTE_WIRE_VERSION` 1→2 (magic
`0x57 0x54 0x02`, version byte checked twice in the header; the decoder
REJECTS v1 packets). Consequences:

| constant | was | now |
|---|---|---|
| `WTE_MAX_WARP_PARAMS` (doc.h) / `MAX_WARP_PARAMS` (compress.ts) | 9 | 16 |
| warp param mask | 9 b | 16 b (all 4 encode/decode sites) |
| `WTE_WIRE_COMPACT_MAX` | 8192 | 20480 (worst-case compact grew ~11→~18 KB; decode buffer only, main thread) |

The GUL fixture re-capture is a 2-byte change only: the GUL doc has NO
warps, so the compact stream (and deflate body + crc) is byte-identical —
magic/version `01 01` → `02 02`, still 214 B. Existing pre-v2 packets are
unusable by the new decoder (by design — the editor re-sends on load).

### 10.2 Full-stack sites

- **C++**: `osc_wte_doc.h` (enum `WTE_WARP_ADDITIVE_ULTRA`, `WTE_WARP_COUNT`
  16, catalog entry, `WTE_MAX_WARP_PARAMS` 16), `osc_wte_wire.h` (version 2,
  16-bit mask ×4, `wte_param_range` case, `COMPACT_MAX`), `osc_wte_render.h`
  (case 15: 15× `osc_sinf((k+17)·t)` — K-rate table regen, +15 sins/point
  over the 256-pt frame × 16 frames ≈ negligible).
- **JS golden**: `render.ts` `'Additive Ultra'` (exact mirror:
  `Math.sin(TAU·k·t)`, k=17..31, `v(1−m)+(v+a)m`), `types.ts` catalog
  (16 params) + `WARP_TYPES`/`WarpType`, `wte_compress.ts` (version 2,
  16-bit mask, `wteParamRange` case, type order).
- **Rust fitter**: `types.rs` (`WARP_TYPES` 16, `P_ADDITIVE_ULTRA`),
  `mech.rs` (`warp` case 15 + **`[f64;9]`→`[f64;16]`** at 6 type sites —
  Mix stays at `p[8]` for Shape/Hi and is `p[15]` for Ultra), `fit.rs`:
  `FitCtx` basis 16→31 sine columns + `gram_inv_ultra` (15×15, per-block
  Gram inverse via the shared `block_gram_inv` helper), additive LSQ
  generalized `ty ∈ {13,14,15}` (block size 8/8/15, `Vec`-sized rhs/a),
  `OUT_CANDIDATES` +1 (15 after 14 — the band order), the LSQ speed pattern
  extends (screen pass returns after LSQ; refine pass: amplitudes skip the
  coarse grid — the LSQ point IS the exact wire-grid point — Mix keeps the
  full grid).
- **DFT rival init**: the sine columns extend 1..16 → **1..31** (36-col LSQ:
  DC + 4 cosines + 31 sines on the render grid), and the rival gains an
  Ultra warp (amplitudes from the same solve, Mix=1) **only when the
  k=17..31 sine band is non-negligible** (any |B_k| ≥ 1e-3) — an all-zero
  Ultra warp is a render-cost identity (15 sines/point) that CMA would just
  re-zero.
- **Harnesses**: `make_packet.py` (v2 mask mirror ×3 sites + Ultra catalog
  + range), `sweep.py` (+5 recipes: 3 per-warp sets + the 32-harmonic chain
  + all-defaults), `wte-wire.test.ts` (B.9 chained 32-harm, B.9b
  all-defaults; the test's own `wteParamRange` mirror gained the Ultra case
  — see 10.4), `3way/three_way.py` (v2 packet builder, Ultra catalog,
  +`add32` selfcheck recipe).

### 10.3 Speed — the render-cost regression, and the additive fast path

**Candidate cost** (the §8 pattern, extended 2-way → 3-way). The naive
16-param coordinate ascent would have hit Ultra the same way it hit Hi. The
shipped pattern (identical to Shape/Hi):

- **screen pass**: the additive LSQ (per Mix grid point: one
  (block×block) solve against the precomputed Gram inverse + one render)
  places ALL amplitudes at their exact wire-grid optimum at once — then
  `lsq_done && !refine` **returns**, no coordinate ascent.
- **refine pass**: amplitudes skip the coarse grid (`coarse_grid =
  add_block == 0 || k == add_block` — Mix is the block's last param),
  keeping only the local ±16/±3 windows (which the wire-quantized LSQ point
  needs, e.g. when two amplitudes straddle a quantization boundary).

**The render itself got expensive anyway.** The first Ultra build (all of
the above, no fast path) was SLOWER than B+ on the corpus: fast median
29.1 s → 37.1 s (+27%), with 47/64 frames up >5 s — and every one of those
frames ended with Ultra in the recipe. The warp candidate cost was NOT the
cause (coarse-screen isolation: `WTEFIT_GRID_SCREEN=8` only saved ~12 s of
the 38 s gap on 6042_43; the `warps` stage went 7.7 s → 23.2 s while the
stack grew). Cause: Ultra recipes leave a THREE-additive-warp output stack
(Shape+Hi+Ultra = 31 sine terms/point), so EVERY subsequent render — all
CMA-ES evals, all warp rounds, both `render` and the LSQ observation pass
`render_pre_out` — became ~2× dearer. Measured on 6042_43's own snapped
recipe: 338.8 µs/render (Ultra stack) vs 183.4 µs (B+ stack) — the additive
sine terms were 75% of the render cost.

**Fix: precompute the additive sine grid (fitter-only, `mech.rs`).** In the
fitter `t` is ALWAYS the fixed grid t_i = i/(256−1), so the factors
`sin(TAU·k·t_i)` for k = 1..31 are identical on every render — only the
amplitudes change. They are computed ONCE (31×256 table, ~63 KB, `OnceLock`)
and `render`/`render_pre_out` replace the per-point `sin` calls with table
multiplies, accumulating the same Σ p[k]·row[k][i] in the same left-to-right
order and applying the same `v(1−m) + (v+a)m` expression per point. A
ONE-SHARED pool of 8 precomputed buffers serves out- and per-source
additive warps together (the corpus's fattest stack has 6 additive output
warps — 043: Ultra+Hi+Shape+Shape+Ultra+Hi; beyond the pool, the extras take
the general `warp()` path — same math, still exact). `WTEFIT_ADDFAST=0`
disables the path (calibration / identity checks).

Bit-exactness is by construction and was verified: `--render` output is
BYTE-IDENTICAL with the fast path on/off (checked on 6042_04 and
6042_43 recipes), and full fits are bit-identical to the pre-fast-path Ultra
run (config + metrics, frames 04/43 spot-checked — so the corpus gate
results of §10.5 stand unchanged).

Measured (native, single core):

| | 04 fast | 43 fast | 43 µs/render (snapped) |
|---|---|---|---|
| B+ | 17.7 s | 17.7 s | 183.4 |
| Ultra, no fast path | 24.0 s | 56.1 s | 338.8 |
| **Ultra + fast path** | **12.2 s** | **14.4 s** | **55.5 (6.1×)** |

i.e. the Ultra binary is now FASTER than B+ overall (043's `warps` stage
23.2 s → 5.0 s; its `rank`/`rescan`/CMA all run on the cheaper render too).
Corpus fast median: 37.1 s (no fast path) → **22.1 s** (with fast path —
re-run: all 64 configs + metrics bit-identical between the two Ultra runs,
quality numbers of §10.5 unchanged).

### 10.4 The B.9 failure — and the stale-bundle trap it exposed

First run of the new sweep: 3 of the 5 Ultra recipes FAILED at ~0.3–0.7
max|Δ|, while the wte-wire B.9 (TS encoder + C++ decoder + JS render) passed
at 8.2e-5. The sweep's JS side renders the recipe through
`sweep_js.bundle.mjs`, and `sweep.py`'s `ensure_bundle()` only rebuilt the
bundle when it was **missing** — it had never been rebuilt for the new
`render.ts`, so the JS golden silently lacked Ultra (unknown warp =
identity) and every amplitude recipe diverged by exactly the Ultra
additive. `ensure_bundle` now compares the bundle against `sweep_js_entry.ts`
**and the transitively-imported `render.ts`/`types.ts`** (an entry-mtime
check alone is a trap: editing the golden does not touch the entry).
Same trap in `3way/jsrender.mjs` (it reuses `mirror-test/bundle.cjs` —
rebuilt). With fresh bundles: **419 = 412 PASS / 7 RESIDUAL / 0 FAIL**
(the 7 are the documented caps, unchanged).

(The wte-wire suite caught its own twin: the test's local `wteParamRange`
mirror lacked the Ultra case, so its dequant used the default [0,1] range
and silently clamped every negative Ultra amplitude to 0 — negative q12 in
[0,1) rounds to 0. Adding the case fixed B.9 at 8.2e-5.)

### 10.5 Gates

| gate | result |
|---|---|
| corpus fast 64 (vs post-B+ baseline) | **49 improved / 15 same / 0 regressed** (tol max(1e-4,5%)), mean rmsErr **0.1213 → 0.1077** (−11.2%) |
| corpus precise 10 (vs post-B+ baseline) | **7 improved / 3 same / 0 regressed**, mean **0.1647 → 0.1476** (−10.4%) |
| cargo test | 16/16 |
| wte-wire round-trip | **ALL PASS** incl. B.9 (32-harm chain, 16-bit mask, 8.2e-5) + B.9b (all-defaults, mask=0, == bare Sine); GUL fixture re-captured (214 B, only `01 01`→`02 02`) |
| 3-way sweep | **419 = 412 PASS / 7 RESIDUAL (documented caps) / 0 FAIL** (+5 Ultra recipes) |
| mirror (Rust↔JS) | 78 configs, max Δ 1.5e-14 (fresh bundle) |
| three-way selfcheck | rust↔js 8.6e-16, C++ 1.645e-4 (the +`add32` recipe's high-harmonic LUT amplification lifts it from 1.346e-4 — under the 5e-4 gate); the real 04 Ultra recipe passes at 5.3e-5 |
| svelte-check | 0 err / 3 pre-existing warn |
| ARM unit (drone-osc ELF) + drone-chain wasm | rebuilt OK — `WTE_MAX_WARP_PARAMS` 16 grows `WTEWarpDoc.params` (45 KB doc vs 29 KB — fits, RAM-only); chain worklet link clean |
| wtefit wasm artifact | regenerated (bindgen bundler + hand-written loader restored); Node 22 ↔ native: **recipe bit-identical**, metrics agree to 2.5e-16 rel (platform libm: wasm32 has no glibc — `f64::sin` is Rust's soft-float, 1-ulp on some inputs) |

### 10.6 6042_04 — the sharp corners come back

| | rmsErr | maxErr | recipe |
|---|---|---|---|
| B+ (DFT rival) | 0.0716 | 0.2660 | 4 cosine Sines + Shape + Hi |
| **Ultra** | **0.0564** | 0.1909 | same skeleton + **Additive Ultra** (B₁₇..₃₁ from the 36-col LSQ, Mix=1) |

−21% rms, −28% maxErr, and fast ≡ precise bit-for-bit (the rival's init
already sits at the wire-grid optimum — CMA finds nothing more). Floors:
render-grid LSQ 0.0692 (k≤16) → **0.0534** (with k=17..31); the 0.003 gap
to the fit is wire quantization of the 4 source gains/phases + amplitudes.
The recipe is the full 32-term odd comb the frame actually is.

## 11. Ceiling badge — «механизм ограничен: N%» (UI-only, 2026-12-03)

The fitter cannot tell the user WHY a fit stops improving: optimizer
exhaustion vs the mechanism's structural limit. The badge answers that from
the fit result alone (display-only — nothing engine-side):

**Definition.** The mechanism's LINEAR reach is sine k=1..31 (Additive
Shape/Hi/Ultra) + cosine k=1..16 (sine sources, harmonic ≤ 16) + DC.
Everything else — **sine k ≥ 32 and cosine k ≥ 17** — cannot be produced
(nor cancelled) by the mechanism at all. `ceilingPct(target, fit)`
(`websim/app/src/lib/importWave/ceiling.ts`) computes the share of the
RESIDUAL (target − fit) power that lives in that band (DFT on the 255 unique
render-grid phases; k up to 64). Shown as
«механизм ограничен: N%» when N ≥ 5:

- **high N** → the remaining error is structurally unremovable — the
  optimizer did its job; only a larger catalog (more harmonics/forms)
  helps. For 6042_04 post-Ultra: **48%** (pre-Ultra the same diagnostic was
  68% in k≥17, §8.8 — Ultra absorbed the k=17..31 band and the badge fell).
- **low N** → most of the residual is in reachable harmonics — optimizer
  search error, more budget / another seed may still help.

Grid note: the contract `target` is sampled on t = i/(N−1) (the period
endpoint is duplicated); the DFT runs on the N−1 unique phases — the
duplicate biases the ratio by < 0.5%, irrelevant for a badge. (Reference
check: 04 → 47.8% in the module vs 48.2% in a half-weighted Python
reference; a pure sin-33 residual → exactly 100%.)

Alongside it, the metrics row now shows the B+ clip diagnostics when
non-zero: «clip цель N%» (the TARGET is clipped at the rail — a property
of the file, the fit may legitimately fall short) and «clip фит N%»
(WARNING style — the fitted recipe touches the output clip; drive/gain can
be pulled back). Both read the additive contract fields
`targetClippedPct`/`fitClippedPct` (`#[serde(default)]` — old `.fit.json`
files simply don't show them).

## 12. Budget unification — "precise" removed (2026-12-03)

After Ultra, the user asked the natural question: fast and precise came out
**identical** on 6042_04 (and a couple of other frames), and "tiny"
differences elsewhere — why does precise exist at all? The corpus data
(10 frames run in BOTH budgets, same seed) answers it:

| frame | fast | precise | Δ rms |
|---|---|---|---|
| 00, 08, 25, 32 | — | — | **bit-identical recipe** |
| 02-class (04, 16, 21, 40) | — | — | ≤ 0.0006 (noise-scale, both directions) |
| 24 | 0.1615 | 0.1533 | −0.0083 |
| 52 | 0.1836 | 0.1734 | −0.0102 |
| 60 | 0.2639 | 0.2591 | −0.0048 |

Two of ten frames gain ≤1%; the rest are identical. The cause is
structural, not accidental:

1. **The plateau stop cuts both budgets in the same basin** (window 25 /
   tol 1e-6 / floor 3e-5, §7.4): once the search converges, extra CMA evals
   do nothing — 80k vs 12k evals both stop at the same local optimum.
2. **The init got too good**: the DFT rival + per-block additive LSQ start
   near the wire-grid optimum, so the main CMA basin is entered already
   solved — there is no long-tail polish left for "precise" to buy.

Decisions:

- **One budget** (`Budget` is now a unit struct; the constants are the
  former "fast" values). `wtefit-cli --precise` is gone (`--fast` stays as
  an accepted no-op for old scripts); the wasm `fit_wav(bytes, budget)`
  signature is kept (any string maps to the single budget — old callers
  work); the contract's `budget` field is always `"fast"` now (old
  `.fit.json` files with `"precise"` keep loading — the field is
  display-only).
- **UI**: the budget `<select>` is gone; the Fit button title carries the
  time hint (≈0.5–1.5 min in the browser); the meaningless "fast" badge in
  the metrics row is replaced by the new «пол» floor badge (§13.3).
- The old precise numbers in §7–§11 stand as history; the precise corpus
  baseline is no longer tracked.

## 13. 6042_07 — the rounded corners, and the cosine-part rival (Design C)

### 13.1 The case

User report after Ultra: 07's corners are still rounded (04's came back,
07's did not). 07 fast: rmsErr 0.1223, rel 22.9%, badge «механизм
ограничен: 9%» — i.e. only 9% of the residual is structurally
unreachable, 91% lives in harmonics the mechanism CAN produce. So the
badge said "the mechanism is fine" while the fit looked visibly wrong.

Spectrum decomposition (DFT on the 255 unique grid phases):

| quantity | value |
|---|---|
| target power in the mechanism's full span (DC + cos 1..16 + sin 1..31) | **99.5%** |
| full-span LSQ floor (the best any in-span structure can do) | **0.0384** |
| DFT rival (Design B — top-4 cosines only, §9) | 0.1416 |
| main pipeline (shipped B+ / Ultra) | **0.1223** |

The target is a 32-partial sum almost exactly; the fitter is 3.2× above the
floor. The recipe: FM Sine h=0.75 + Ring Sine h=1.07 + Cubed h=3.33 +
Half Sine h=5.33 (Sum, mirror) — the greedy skeleton ranked single sources
against the FULL target, so the dominant SINES (k=1: 0.539, k=3: 0.27,
k=4: 0.233) won the four source slots, and the COSINE comb (k=2: 0.19,
k=1: 0.155, k=4: 0.109, k=5: 0.083, k=14: 0.095, k=8..10: ~0.07, … — 12–14
live cosines, 15.9% of the target power) was left in the residual. Additive
warps are sine-only by design (§9), so nothing in the recipe could add it
back.

### 13.2 Two probes (`--diag-swap`, `--diag-cos`)

**E1 — is the better recipe one discrete swap away?** `--diag-swap`
re-ranks every slot against the FINAL residual (φ16 screen → 256-φ rescan
of the top 10) and CMA-polishes the top-2 swaps. Result on 07: every slot's
re-rank lands on the same "Wave Pkt h≈8" (a local bump — the residual's
single best source match), the best swap PRE-polish is 0.133 (worse than
the base 0.122), and pre == post after 6k CMA evals (clipped flat
plateau). **The 1-swap neighbourhood is a dead end** — the fix requires a
JOINT re-assignment of the slots.

**E2 — what if the skeleton worked on the cosines?** `--diag-cos` runs the
existing greedy skeleton (Phase::Skeleton) against the target's DC +
cos(1..16) DFT projection, then measures the ideal sine stack on top:
skeleton 0.481 (weak — the cosine comb is low-amplitude), ideal additive
**0.0738**, CMA-polished skeleton 0.401. And the same ideal-additive
measurement on the MAIN skeleton (via the JS mirror): **0.1210** — no
gain. So the additive machinery is already doing everything it can for
each skeleton; **the skeleton's spectral assignment is the bottleneck**,
and a cosine-aware skeleton recovers most of the gap.

### 13.3 The shipped fix — Design C rival

`cos_rival` (step 5c of the pipeline, after the Design B rival):

1. DFT of the target → cos 1..16 coefficients, the cosine-band power
   share, and the FULL-SPAN floor (the residual after the 48-term
   DC+cos1..16+sin1..31 projection — the same number the UI's «пол» badge
   now shows; computed on the 255 unique phases, where the basis is
   strictly orthogonal).
2. **Gate** (the rival costs ~a full fit — its skeleton rank is the bulk):
   run only when `cos_share ≥ 8%` **and** `main_rms > 1.15 × floor`.
   04 (ratio 1.40, share 16.6%) → runs and wins; 21 (ratio 0.97) →
   skipped; sine-dominant frames → skipped.
3. Rival: greedy skeleton (existing machinery) on the cosine-part target,
   then the STANDARD polish — `add_warps` + CMA-ES on the FULL target
   (the additive stack takes the sines there) + `prune_warps`. Best of
   {main, rival} on true rms — it can never regress the selection.
   `WTEFIT_COSRIVAL`: 0 off / 1 always / 2 (ship default) gated.

Result on 07: **0.1223 → 0.0721** (−41%), maxErr 0.320 → 0.252, in the
shape of a 4-slot cosine skeleton (Cubed h=1.76, Ring Sine h=2.07/3.51,
Wave Pkt h=10.67) + the additive 32-partial stack. 04 also improves
(0.0564 → 0.0533 — its ratio is 1.40, the rival's cosine skeleton wins
there too).

The UI gains the floor badge («пол X%» = full-span floor as % of the
target rms, `spanFloorPct` in `ceiling.ts` — a pure-JS 48-term DFT on
`fitResult.target`, no contract change) so the two regimes are visible in
one row: 04 → rel 10.4% vs пол 7.4% (at the floor — mechanism limit),
07 → rel 22.9% vs пол 7.2% (far above — the optimizer/structure, now
addressed by the rival).

| gate | result |
|---|---|
| corpus fast 64 (vs the Ultra baseline) | **19 improved / 45 same / 0 regressed**; mean 0.1077 → **0.1017**; top: 07 −0.0502, 34 −0.0490, 31 −0.0415, 62 −0.0323, 32 −0.0278, 17 −0.0264, 29 −0.0206, 38 −0.0185, 53 −0.0174, 22 −0.0164, 33 −0.0152, 52 −0.0148 |
| wall time | median 22.7 s (Ultra baseline 22.1 s); the rival runs on 22/64 frames (the gate fires on cosine-comb material); p90 48 s / max 58 s |
| cargo test | 16/16 |
| wte-wire round-trip | ALL PASS (unchanged — no wire changes) |
| mirror (Rust↔JS) | 1.5e-14 (unchanged) |
| three-way selfcheck | rust↔js 8.6e-16, C++ 1.645e-4 (unchanged) |
| svelte-check | 0 err / 3 pre-existing warn |
| wtefit wasm | regenerated; Node↔native: recipe bit-identical, metrics ≤6e-16 rel (platform libm) |

## 14. Stage 0 — minimal voices: the recipe should use as few sources as the quality allows (2026-12-03)

User observation after §13: 6042_00 is "really one sine, nothing else", yet the
shipped recipe was Sine + FM Sine + Cubed + Cubed — "looks like nonsense".
The corpus check confirmed it was systemic: **all 64 corpus frames sat at
k=4** — the greedy skeleton's stop rule (commit a slot for ANY improvement
> 1e-4) effectively never fired, and the CMA polish kept every source alive
if it bought any sliver of rms.

### 14.1 What 00 actually is

The raw 512-pt file is NOT a pure sine: 99.5% of the power is k=1, but there
is a REAL 3rd harmonic at ~7% of the main amplitude (amp 2400 vs 34792 on the
raw samples; the 512→256 windowed-sinc resample preserves it). So the honest
minimum for 00 is k=2 (Sine + one carrier for the 3rd harmonic), not k=1 —
dropping the harmonic costs +7% rel. The shipped k=4 recipe WAS capturing it,
but jointly across three tiny sources (g=0.016/0.024/0.055 — none individually
removable, which is exactly why per-source pruning alone cannot fix it).

### 14.2 The machinery (three levers)

1. **`prune_sources`** (pipeline step 6, `WTEFIT_SRCPRUNE=0` off, tolerance
   `WTEFIT_SRCPRUNE_REL` default 0.25%): fixpoint that disables one source
   (with its per-source warp stack) at a time while the rms stays within
   `max(1e-3, 0.25%·targetRms)` — an ABSOLUTE budget on the signal, not a
   fraction of the (tiny) current error, so an excellent fit can still shed
   a voice that costs 0.1% of the signal. Handles the "CMA spread one
   harmonic across N sources so no single one is removable" case when the
   spread left an individually-removable outlier. Never prunes the last
   voice. Runs before AND after `prune_warps` (warp removals can orphan a
   source).
2. **Skeleton stop rule 1e-4 → 1e-3** (`WTEFIT_SKEL_STOP`): the greedy
   skeleton now only commits a slot that improves the skeleton by ≥ 1e-3.
3. **Minimal-voices candidates** (pipeline step 7, `srcmin` timing stage):
   the greedy skeleton snapshots its cfg after every committed slot
   (carried through the FitParts symmetry cache). Step 7 re-polishes the
   smaller-k snapshots (add_warps + CMA main + prune) and picks the winner
   over {full pipeline, snapshots} by (best rms, then fewest voices among
   candidates within the same tolerance). Cutoff (each polish costs a CMA
   budget): a snapshot is polished only while its SKELETON rms ≤
   skel(k_max) + max(0.015, 0.5·skel(k_max)) — 00's k=2 snapshot (0.0193 vs
   k_max 0.0083) passes and the additive polish then recovers the 3rd
   harmonic; on 07 all smaller snapshots fail it and the pass is free.

Plus the final combo selection (in `fit_bytes_timed`) gained the same
min-voices tie-break: a symmetry combo within the tolerance of the best
wins only if it uses fewer voices.

### 14.3 Results

- **6042_00: k 4 → 2** (Sine h=1.0 + FM Sine h=2.95 — the latter carries the
  cosine part of the 3rd harmonic, the additive stack its sine part),
  rms 0.00433 → 0.00494 (+0.08% rel — inside the 0.25% budget).
- 04/07/21 unchanged (k=4 genuinely needed there).

### 14.4 Gates

| gate | result |
|---|---|
| cargo test | 16/16 |
| corpus fast 64 (vs the cosrival baseline) | **63 same / 0 regressed** (1 "REGRESS" = 00 itself, the intended minimality cost, see below); mean 0.1017 → 0.1018 |
| voices dropped on the corpus | **7/64 frames**: 00 4→2, 20 4→1, 01/27/28/51 4→3, 37 4→3 (37's k=3 snapshot is ALSO strictly better in rms — 0.07581 → 0.07572). The rest are small helper voices (g ≤ 0.22, mostly high-h bump/noise fitters) |
| k distribution | was {4: 64} → now {1: 1, 2: 1, 3: 5, 4: 57} |
| Node↔native (wasm regen) | recipe bit-identical (00), metrics 1-ulp (platform libm), both k=2 |

Gate-tolerance note: the gate's per-frame tolerance is `max(1e-4, 5%·rmsErr)`.
On 00 the baseline error is tiny (0.0043) so 5%·rmsErr = 2.2e-4 — BELOW the
0.25%·targetRms minimality budget (1.9e-3) that 00's voice drop costs
(6.05e-4). The frame is flagged "regressed" by the gate's ruler while being
INSIDE the stage-0 budget by construction; the other six drops cost ≤ 9.3e-4
and sit under their own 5%·rmsErr tolerances (counted "same"). No frame
regressed outside the minimality budget.

## 15. Stage 1 — the 8-voice mechanism: wire v3 + 8 source slots (full-stack, 2026-12-03)

Stage 0 made recipes use the FEWEST voices they need; stage 1 widens the
mechanism to at most EIGHT voices everywhere, including the device. Fitter
k=1..8 and the variable-voice UI are stage 2 (next); this package changes no
fit quality and no UI — it is pure mechanism.

### 15.1 Wire v3 layout

```
per wave (16): combine(3) | invert(1) | mirror(1)
  src_count(4)                        # v3: packed, 0..8 — REPLACES the per-slot
                                      # 1-bit enabled flag (16 bits/wave-set -> 4)
  per ENABLED source (0..count-1):    # type(5) h(8) p(8) g(8) b(8)
      psr_count(3) + per-warp type(4) enabled(1) mask(16) + q12/param
  out_count(4) + per-warp (same warp encoding)
```

- magic `57 54 03`, version byte 0x03; the decoder rejects v1/v2 (checked
  twice, as before). GUL re-captured: 214 B -> **230 B** (+16 pre-deflate
  bits = 16 waves x +3 bits; deflate keeps the growth to 16 B).
- **4-bit count, not the planned 3-bit (1..8)**: a 3-bit field cannot encode
  an EMPTY wave (all sources disabled — representable in v2, renders
  silence). 4 bits give 0..8 directly; the cost is 16 pre-deflate bits
  (~16 B post-deflate on GUL). Deviation from the plan, noted here.
- **Packing invariant**: enabled sources must occupy slots 0..count-1. The
  C++ encoder REFUSES a gapped layout (`return 0`) and the TS encoder THROWS
  — a gapped doc would otherwise decode as a different document.
- The decoder fills slots count..7 with the disabled defaults (psr_cnt=0);
  the renderers already skip disabled slots, so rendering is unchanged for
  <=4-voice docs (bit-identical on the GUL — the round-trip gates prove it).

### 15.2 C++ (device + sim)

- `osc_wte_doc.h`: `WTE_SOURCES_PER_WAVE 4 -> 8`; `kGulRecipe` rows extended
  with 4 zero slots (`{0U, 0.f, 0.f}` x4 — `wte_default_wave` sets
  `enabled = gain > 0`, so the GUL's 3-4 real sources stay a packed prefix
  and the logical doc is unchanged). `WTEWaveDoc`/`WTEDoc` grow 4 -> 8
  slots; every consumer is constant-driven (`render_wave`'s
  `srcVals[WTE_SOURCES_PER_WAVE]` + skip-disabled loop, `combine_sources`
  already generic over count) — no other C++ change.
- `osc_wte_wire.h`: v3 encoder/decoder (see 15.1).

### 15.3 TS (web encoder)

- `wte_compress.ts`: `WTE_WIRE_VERSION = 3`, `MAX_SOURCES_PER_WAVE = 8`; the
  source loop is now GENERIC over the actual `sources` array (count =
  enabled prefix, throw on a gap) instead of the fixed 4 — so stage 2's
  8-slot model needs no encoder change. Compact buffer 8192 -> 20480 to
  mirror `WTE_WIRE_COMPACT_MAX` (it was smaller than the C++ cap since v2;
  an 8-voice worst-case doc is up to ~30 KB pre-deflate and overflows the
  20480 cap the same way the C++ encoder would — by design, the cap bounds
  the device buffer).
- `types.ts` (`SOURCES_PER_WAVE = 4`) is the EDITOR MODEL — it stays 4 until
  stage 2 adds the variable-voice UI; the wire layer is already 8-capable.

### 15.4 Fitter contract: sources are always PACKED

`prune_sources` (stage 0) disables a middle source whenever it is removable,
so a `RenderCfg` can hold a gapped layout ([on, off, on, on]). The v3 wire
cannot carry that. Fix: `RenderCfg::packed()` (mech.rs) — move the enabled
sources (with their per-source warp stacks) to the front, preserving
relative order — and `wave_config_from_render` serializes `cfg.packed()`.
The rendered frame is bit-identical (renderers skip disabled slots; the
enabled order — hence the combine order — is unchanged), and metrics are
computed before the cosmetic repack. The current corpus has no GAPS (0/64),
so the enabled prefix is unchanged on every frame. One cosmetic effect:
`packed()` builds from `RenderCfg::empty()`, so the TRAILING DISABLED slots
come back with default params (Sine h=1 g=1) instead of the stale
pre-prune values they carried in stage 0's output — 2/64 frames (20, 28)
show exactly this diff and nothing else; rmsErr is bit-identical there
(disabled slots are skipped in render AND in the wire — only enabled
sources are encoded), and defaults-on-empty-slots is the more correct
semantics for stage 2's variable-voice UI. Verified: corpus fast 64 vs the
stage-0 baseline = 64 same / 0 regressed, enabled configs bit-identical
on all 64.
`three_way.py build_packet` now ASSERTS the packed invariant loudly (a
contract violation must fail, not silently decode as a different doc).

### 15.5 Harness

- `make_packet.py`: v3 header + packed count. **Bug caught by the new c.5
  sweep recipes**: the bit-write loop still iterated `range(4)` after the
  v2->v3 edit, so an sc=8 doc announced 8 sources but wrote 4 records —
  `wte_wire_decode` failed (bitstream overflow) on all six 5/6/8-voice
  recipes while every <=4-voice recipe passed. Fixed to write exactly `sc`
  records (and the dequant list now carries `sc` sources — `renderWave`
  iterates the actual length, so the JS golden handles 8 voices too).
- `three_way.py`: v3 `build_packet` (count field, packed-assert, no bits for
  trailing slots).

### 15.6 Gates

| gate | result |
|---|---|
| ARM unit (docker make) | builds (WTEDoc 4->8 slots) |
| drone-chain wasm (make wasm) | builds + synced |
| wte-wire suite | **ALL PASS** — GUL fixture re-captured (230 B), B.1/B.5/B.7/B.8/B.9 unchanged, **B.10 k=8** (slots 4..7: type/h/p/g/b + per-source warps) 1.4e-4, **B.10b k=5** 1.2e-4 |
| sweep (3-way, v3) | **425 = 418 PASS / 7 RESIDUAL (documented caps) / 0 FAIL**; +6 c.5 multi-voice recipes (5/6/8 x Sum/Max, per-source warps on slots 4 and 7) |
| three-way selfcheck | PASS — rust<->js 8.6e-16; C++ 1.645e-4; the cpp-vs-js(WIRE) row now goes through v3 packets |
| mirror (rust<->js render) | 1.1e-14 PASS |
| cargo | 16/16 |
| svelte-check | 0 err / 3 pre-existing warn |
| corpus fast 64 vs stage-0 baseline | **64 same / 0 regressed** (mean 0.1018 -> 0.1018); enabled configs bit-identical on all 64; 2 frames (20, 28) differ only in trailing *disabled* slot params (stale prune residue -> defaults, cosmetic — see 15.4) |
| wtefit wasm | regenerated; Node<->native recipe bit-identical (00, k=2), metrics 1 ulp — `packed()` is inert on the gap-free corpus |
| headless smoke | page boots (GUL v3 packet accepted by the new engine — 0 console errors), 00 k=2 fit.json loads, 4 src-cards / 2 on, «пол 0.3%» |

B.10b trap (documented): the first version used Exponent **Power 0.5** on a
5-voice Sum. At the wave's shallowest zero crossing the pre-warp value sits
at v ~ 1.9e-4, and the sine-LUT error (~3e-5 absolute on the summed sources)
is amplified by d(sqrt(v))/dv = 1/(2 sqrt(v)) into ~1.1e-3 > FLOAT_TOL.
Same residual class as the sweep's documented LUT-amplified Exponent/FM caps
(intrinsic: JS golden uses exact sin, the device LUT is a do-not-touch
approximation) — NOT a wire bug (the same config without the output warp
round-trips at 7.96e-5). B.10b uses Power 2 (derivative 0 at the crossing;
same warp family, non-default param, no amplification).

### 15.7 What stage 2 gets

The wire, the doc struct, both renderers, the encoder and the fitter
contract all accept 8 voices now. Stage 2: fitter skeleton k=1..8 (slots
5..8 gated on the skeleton residual, beam product <= 16), `RenderCfg`
8 slots, the TS model 4 -> variable 1..8, and the variable-voice UI in the
Wavetable tab + Import Wave local editor (add/remove on the existing
SourceEdit rows). The cosine-comb frames (6042_07-class, 12-14 live
cosines) are the main expected beneficiaries: 4 sources can carry only 4
of them.

## 16. Stage 2 — fitter k=1..8 + variable-voice UI (2026-12-03)

Stage 1 widened the MECHANISM to 8 voices (wire v3, doc, renderers, fitter
contract, UI-wireable). Stage 2 lets the FITTER use the new slots and the
UI edit the variable count. User: «давай» (proceed, after the stage-1
report).

### 16.1 Fitter (Rust)

- `RenderCfg.src: [RSource; 4] -> [RSource; 8]`; every consumer loop
  (render, render_pre_out, snapped, packed, VarSpace, norm_cfg,
  prune_sources/prune_warps, add_warps, the CMA restart warp-copies,
  swap_diagnosis, the test assertions) is constant-driven on the new size.
- Greedy skeleton: the loop runs 0..`WTEFIT_MAX_VOICES` (default **8**;
  `4` = stage-1 behaviour). Voices 5..8 enter ONLY while the skeleton
  residual is still meaningful (`> WTEFIT_SKELETON_GATE`, default
  **0.03**) — a 5th voice that improves a ≤0.03-residual frame by ≥1e-3
  is chasing the quantization/noise floor (the stage-0 minimal-voices
  principle, extended to the new slots). The per-voice 1e-3 improvement
  stop is unchanged, so on quiet frames the skeleton still stops at k≤4
  and the fit is bit-identical to stage 1.
- Beam: the top-2 expansion covers the FIRST min(k,4) slots only
  (product ≤ 16, as before); slots 5..8 keep their greedy top-1 (their
  candidates are ranked against an already-small residual — weak by
  construction — and 2^8 would blow the restart pool for near-zero
  diversity).
- **Contract: `wave_config_from_render` emits the PACKED VARIABLE length
  1..8** (only enabled sources, with their warp lists). `from_wave` (the
  `--render` CLI) accepts 1..8; legacy 4-slot files (disabled tails) map
  positionally and `packed()` normalizes them out. The frontend's
  `packWave()` does the same for loaded .fit.json.
- cos_rival (Design C) is the structural beneficiary: its skeleton is the
  same greedy machinery run against the COSINE-PART target, so a
  12-14-cosine frame (6042_07) can now carry up to 8 of them in source
  slots (the additive stack keeps taking the sines, as before).
- dft_rival/dft_rival_init were already generic over `k_sources`.

### 16.2 Frontend (TS / Svelte)

- **Model**: `SOURCES_PER_WAVE = 4` (fixed, disabled tails) becomes
  `MAX_SOURCES_PER_WAVE = 8` with a VARIABLE 1..8 PACKED array —
  `WaveConfig.sources` holds only LIVE voices. `packWave()` (types.ts)
  normalizes legacy inputs (disabled entries stripped TOGETHER with their
  warp lists — renderers/wire skip them, so bit-inert). The `enabled`
  field stays in the type (always true in the model) for wire/serde
  compatibility.
- Stores: `setSourceEnabled(…, false)` now SPLICEs the voice out (the
  packed model has no disabled slots); new `addSource()` appends (no-op
  at 8, default Sine) — the same API on EditorStore and LocalRecipeStore,
  so SourceEdit/CombineEdit/WarpStack needed no store-shape change.
- SourceEdit: the per-card enable checkbox is GONE — the cards ARE the
  voices. "−" removes (disabled at 1), "+ Add" appends (disabled at 8),
  the header shows "N/8". Cards wrap in an auto-fit grid (the old fixed
  4+1 row cannot hold 8+1).
- GUL: createDefaultWave / gulWave no longer pad — each frame is its 3-4
  real voices. **Wire bytes UNCHANGED** (v3 writes the count; the disabled
  tails never carried bits) — the wte-wire GUL fixture stays 230 B,
  verified.
- The .fit.json validator accepts 1..8 sources; install packs.
- wte_compress.ts needed no logic change (stage 1 made it generic over the
  actual array); only the stale "model stays 4" comment was fixed.
- **«пол» floor badge (ceiling.ts) — stage-2 capacity**: the additive warps
  carry the SINE part of every k=1..31 and the DC, but the COSINE part at
  k≤16 needs a source slot; only 8 fit, so the floor keeps the 8
  largest-|A_k| cosines and drops the rest (orthogonal basis → dropping a
  column = zeroing its coefficient, still an exact LSQ). The old 16-cosine
  floor was UNREACHABLE with ≤8 slots — the badge was an underestimate of
  the true linear ceiling. Note a fit may sit BELOW the floor: nonlinear
  carriers (Cubed/Ring Sine/Wave Pkt/…) beat the linear span (07: fit
  7.0% < floor 16.2% — the badge then reads "mechanism limit reached",
  correctly). 07's dropped-8 cosines carry 2.11% of the target power
  (rms 14.5%) → floor 7.2% → 16.2%; verified by hand DFT.
- Fit-button time hint: ≈0.5–2 min → **≈1.5–6 min** (most frames now fit
  with 5-8 voices; see 16.5).

### 16.3 Quality (corpus fast 64 vs the stage-1 baseline `v3fast`)

**56 improved / 8 same / 0 regressed** (tol max(1e-4, 5%·old));
mean rmsErr **0.1018 → 0.0780 (−23.4%)**.

k distribution: {1:1, 2:1, 3:5, 4:57} → {1:1, 2:1, 3:1, 4:3, 6:3, 7:13,
8:42} — 58/64 frames now use 5..8 voices (the corpus' median fit residual
is ~0.08 ≫ the 0.03 gate, so the new slots engage almost everywhere; the
per-voice 1e-3 stop + stage-0's (rms, min-k) selection still keep quiet
frames lean: 00 stays k=2 bit-identical, 20 stays k=1).

Top improvements (absolute rms):

| frame | stage 1 | stage 2 | k |
|---|---|---|---|
| 6042_22 | 0.1217 | 0.0487 (−60%) | 4→8 |
| 6042_07 | 0.0721 | 0.0374 (−48%) | 4→8 |
| 6042_14 | 0.0527 | 0.0284 (−46%) | 4→7 |
| 6042_24 | 0.1481 | 0.0901 (−39%) | 4→8 |
| 6042_40 | 0.1501 | 0.0928 (−38%) | 4→7 |
| 6042_43 | 0.2010 | 0.1351 (−33%) | 4→8 |
| 6042_52 | 0.1688 | 0.1126 (−33%) | 4→8 |
| 6042_04 | 0.0533 | 0.0444 (−17%) | 4→7 |

6042_07 (the Design-C case-study frame): fit rel 7.0% sits BELOW the
stage-2 top-8 floor 16.2% — a fit below the linear floor is legal: the
winner is the MAIN pipeline's 8-slot skeleton + CMA with mixed nonlinear
carriers (Cubed / Ring Sine / Wave Pkt / Bit Crush / …), whose function
space exceeds the linear span. cos_rival (the exact 8-voice cosine split)
competed on true rms and lost; best-of wins, as designed since Design C.

### 16.4 Gates

| gate | result |
|---|---|
| cargo | 16/16 (test loops widened to 8) |
| corpus fast 64 vs `v3fast` | **56 improved / 8 same / 0 regressed**, mean 0.1018 → 0.0780 |
| mirror (rust↔js render) | 1.1e-14 PASS |
| three-way selfcheck | PASS (rust↔js 8.6e-16; C++ 1.645e-4 — unchanged) |
| wte-wire suite | **ALL PASS** — GUL fixture UNCHANGED at 230 B (no padding bits were ever written); B.10/B.10b k=8/5 unchanged |
| sweep (3-way) | unchanged 425 = 418/7/0 (C++ + JS golden + make_packet all untouched by stage 2) |
| svelte-check | 0 err / 3 pre-existing warn |
| wtefit wasm | regenerated; Node↔native config bit-identical on 07 (k=8) and 00 (k=2) |
| headless smoke | GUL boot (frame 0 = 3 voice cards); Wavetable "+ Add" 3→4 / "−" 4→3; k=2 fit.json → 2 cards; LEGACY 4-slot fit.json (2 enabled + 2 disabled tail) → 2 cards (packed); 8-voice 07 fit.json → 8 cards + «пол 16.2%» + «механизм ограничен: 67%»; local add/remove 2→3→2; **0 console errors** |

### 16.5 Notes / traps

- **Time cost**: median 84 s per frame native (was 22.7 s — the corpus'
  median residual ~0.08 passes the 0.03 gate almost everywhere, so most
  frames now pay for 4 extra skeleton rank/rescan passes, a higher-
  dimension CMA, and up to 7 srcmin re-polishes). Browser ≈ ×2.2–2.5 →
  the hint says ≈1.5–6 min. `WTEFIT_MAX_VOICES=4` restores stage-1 speed
  (bit-identical fits) if that ever matters.
- CMA dimension grows with the voice count (8 sources × 4 = 32 + warp
  params): the same 12k-eval budget spreads thinner, which is why the
  8-voice path is slower per eval AND runs more srcmin candidates. The
  0.03 skeleton gate + the stage-0 (rms, min-k) selection (tol
  max(1e-3, 0.25%·targetRms)) keep the lean recipe in when the extra
  voices buy < 0.25% of the signal — no frame regressed.
- No k=5 frames in the corpus: a 5th voice that passes the 1e-3 stop on
  these targets is almost always followed by a 6th (the residual after 5
  is still > 1e-3) — the skeleton jumps 4 → 6/7/8 in one go.
- The stage-2 JSON contract is packed variable length; old .fit.json files
  (4-slot, disabled tails) keep loading — the validator accepts 1..8 and
  `packWave()` normalizes (verified by the smoke's legacy-00 case).

## 17. Native fit service + intra-fit parallelism: the browser wasm fitter is gone (2026-12-03)

### 17.1 What changed and why

One wave fit took ≈2 min in the browser (median 84 s native × ~2.2–2.5 wasm
slowdown — the stage-2 corpus is 5-8-voice frames, REPORT §16.5). The
decision: **retire the in-browser `wtefit_bg.wasm` fitter entirely** and run
the fitter as a **native Rust service** the browser calls over HTTP, with
**intra-fit thread parallelism** (bit-identical output). Not a priority:
batching 8 waves in 8 workers — the pain is ONE wave.

Two independent halves:

1. **Parallelism** (fitter-only, `WTEFIT_THREADS`, default 4): every
   embarrassingly-parallel site in the pipeline gets a scoped-thread pool;
   determinism is by construction, the corpus is the safety net.
2. **The service** (`wtefit-server` bin + UI rewire + serve.sh sidecar):
   the browser becomes a plain HTTP client; the old worker/blobshim/
   `<svelte:head>` bootstrap and `app/static/wtefit/*` are deleted (from git).

### 17.2 Parallelism design — determinism by construction

`WTEFIT_THREADS` (env; 1 = the sequential reference, same code paths).
Every parallel site follows the same two rules:

- **fixed slots**: results are collected into slots indexed by the
  ORIGINAL candidate order (a `par_collect(n, workers, f)` helper: pool
  threads claim indices round-robin, results land in slot `i`);
- **in-order stateful updates**: everything with order semantics — RNG
  draws (CMA z-samples stay sequential in `sample()`), best-tracking,
  winner reduction, tie-breaks (strict `<`, first-wins) — replays in the
  original sequential order AFTER the parallel reduce.

Per-thread state: the scratch row is `thread_local! FIT_ROW` accessed via a
`with_fit_row(|row| …)` callback (a returned `RefMut` does not type-check);
`FitTiming` gained `merge` (bucket sums are order-independent; the
first-seen key order is diagnostic-only).

Parallel sites (all in `fit.rs` + `cmaes.rs`):

| site | shape |
|---|---|
| CMA-ES population | `cmaes.rs` refactored `run`/`step` into `gen`/`sample`/`commit`/`tail` + `run_sync` (parallel population: `par_eval` fans the samples over the pool, round-robin claim, fixed slots; `sample` keeps the RNG sequential, `commit` + best-tracking + plateau stop replay in order). The sequential `run` is unchanged and still the WTEFIT_THREADS=1 path. |
| skeleton rank (30 types) / rescan (top pairs) / score (≤5) | `par_collect` per list |
| add_warps screen + refine (output warps AND per-source warps) | candidate list fanned; survivors refined independently; winner reduced in survivor order |
| cmaes_polish main + restarts | main → `run_sync`; restarts fan the seed list (each seed = its own base + own seeded RNG = independent runs); winner reduced in seed order; a shared `AtomicUsize` eval counter replaces the per-eval cell |
| dft_rival CMA | `run_sync` |
| pass-1 symmetry combos (4) / pass-2 survivors | `par_collect` (per-thread `FitTiming`, merged; the per-thread target is a 256-f64 copy) |
| **srcmin snapshot re-polish** | the big structural one: the re-polish of the smaller-k skeleton snapshots is a PURE function of the snapshots (it never reads the main chain's output — only the final selection does). So it is pre-launched in a `std::thread::scope` that spans steps 3–7: the snapshot jobs run on the pool WHILE the main chain (combine → warps → CMA → rivals → prune) runs on the main thread; the (rms, min-k) selection replays over {main, snapshots-by-index} exactly as before. `fit_one`'s tail (steps 3–7) was factored into `fit_tail` for this (a scoped pool built around a value-`move`d closure does not type-check against the shadowed outer `cfg`; the proven shape is a non-`move` scope closure over locally-mutated state — the `par_collect` pattern). |

Corpus-gated result: **WTEFIT_THREADS=1 is bit-identical to the pre-parallel
build on all 64 frames** (JSON compare excluding `ms`), and **WTEFIT_THREADS=4
is bit-identical to WTEFIT_THREADS=1** (spot 00/04/07 + full corpus).

### 17.3 The service — `wtefit-server`

New `[[bin]]` in the crate (`src/bin/server.rs`), **zero external
dependencies** (`std::net::TcpListener` + a minimal HTTP/1.1 reader,
thread per request):

- `GET /health` → `{ok, version, threads}` (the UI's liveness probe);
- `POST /fit` — body = raw .wav bytes; optional `x-fit-seed` header
  (u64, default **12345** — the exact default of the retired wasm
  `fit_wav`, i.e. `fit_bytes(&data, None, Budget, 12345)`); → 200 FitOutput
  JSON (the SAME contract — `validateFitJson` and .fit.json files keep
  working) / 400 `{error}` (parser `WavError::Display`).
- `OPTIONS *` — CORS preflight; `Access-Control-Allow-Origin: *` on
  everything (the sim is another origin/port; no SharedArrayBuffer is
  involved, so a plain cross-origin `fetch` works from the COOP/COEP page).

Crate changes: `src/wasm.rs` deleted, `wasm32`/`cdylib` target + the
wasm-bindgen/js-sys dependency gates gone from Cargo.toml (`crate-type =
["rlib"]`, plain `rand` with `small_rng`); `fit_threads()` is now `pub`
(health reports it). One OS thread per request, each with the full
intra-fit pool — several simultaneous fits just work.

### 17.4 UI + serve.sh

- `ImportWave.svelte`: `runFit()` is now a `fetch(FIT_URL + '/fit')` (URL
  overridable via `VITE_WTEFIT_URL`, default `http://127.0.0.1:8001`).
  Liveness = `pingFitService()` (1.5 s `AbortController` timeout) checked on
  mount (publishes `{ok, version, threads}` → the «fit-сервис … · N тр.»
  badge) and re-checked before every fit; a dead sidecar is a fast,
  friendly fitError («fit-сервис не запущен (URL) — serve.sh поднимает его
  сам»), never a hang (same contract as the old worker ping-verify).
  Deleted: the module-scope worker machine (blob shim, ping/adopt, ~150
  lines), the `<svelte:head>` document-start bootstrap,
  `app/static/wtefit/*` (4 artifacts, git rm); `relink-glue.mjs` now also
  sweeps `build/client/wtefit/` (stale precompressed copies).
  FitOutput JSON, all badges (rmsErr/rel/maxErr/corr/пол/механизм/clip/
  «сид N B»), A/B listen, `.fit.json` drop — unchanged.
- `serve.sh`: step 4 rebuilds the crate (`cargo build --release`) when
  `src/`/`Cargo.toml` are newer than the binary, kills any stale instance
  on `WTEFIT_PORT` (default 8001), starts the sidecar, verifies
  `/health`, and a trap kills it with the sim (Ctrl+C reaches both via the
  process group; the trap covers node exiting on its own). The old
  final `exec node build` became a foreground `node build` under the trap.
- The Chrome-146 worker gotchas (module workers after the audio worker,
  the document-start bootstrap — CLAUDE.md «Known limitations») are now
  IRRELEVANT: no worker hosts the fitter anymore.

### 17.5 Timings

Full 64-frame corpus (Roikat_6042), same contention setup for the two
new-code runs (par_old: 8 sequential fits in flight; par_seq: 8 × T=1;
par4: 2 fits × T=4 = all 8 logical cores). Per-frame wall time (the
JSON `ms` field, incl. ~100 ms process startup):

| | median | mean | worst | best | corpus total |
|---|---|---|---|---|---|
| old code, sequential (the browser path was ×2.2–2.5 of this) | 88.8 s | 88.9 s | 146.3 s (07) | 22.1 s (00) | 94.9 min |
| new code, WTEFIT_THREADS=1 | 79.9 s | 80.4 s | 136.9 s (22) | 20.5 s (00) | 85.8 min |
| **new code, WTEFIT_THREADS=4** | **19.1 s** | **19.4 s** | 33.9 s (32) | 5.9 s (06) | **20.7 min** |

Speedup T=4 vs T=1 (same code, same contention): **median ×4.2**
(79.9 → 19.1), **min ×2.9** (62), **max ×7.2** (54: 96.7 → 13.4 s).
T=1 vs the old code is ≈×1.1 median — the two are the SAME algorithm
(the T=1 path IS the pre-parallel code paths; the ~11% gap is contention
noise: the par_old run overlapped my HTTP smoke fits).

Spot frames (T=1 → T=4, old code in parentheses):
- 00 (k=2, quiet): 20.5 s → 6.1 s (old 22.1) — the browser smoke's 5.5 s
  end-to-end (incl. fetch + JSON parse) is this frame.
- 07 (k=8, cosine comb, the pain): 113.2 s → **30.5 s** (×3.7; the honest
  standalone old baseline was 77.3 s → ×2.5).
- 22/32/04 (5-8-voice heavy): 136.9/125.0/107.4 s → 31.9/33.9/31.6 s
  (×3.4–4.3).

What the 4 threads buy, per stage: pass-1 skeleton rank/rescan ≈×3.5
(the 30-type fan-out), add_warps screen/refine ≈×3.5, main CMA ≈×3
(population λ≈25 on 4 lanes, sharing cores with the srcmin pool),
srcmin re-polish ≈ FREE (it overlaps the main chain — wall time is
max(main chain, longest snapshot polish), not the sum), rivals ≈×3.
The ~34 s floor of the heavy frames is the SEQUENTIAL part: the greedy
skeleton slot loop (each slot needs the previous residual) and the CMA
generation loop (λ is small — a GPU round-trip per generation would cost
as much as it saves; see §17.7).

Browser delta: the old in-browser wasm paid ×2.2–2.5 on top of the old
native times (07 ≈ 3 min); the service path is native + ~100 ms HTTP —
**07: ≈3 min → ≈25–30 s; quiet frames: ≈30–40 s → ≈6 s**.

### 17.6 Why not the GPU (yet)

The render itself is only ~5–10 s of a heavy frame's wall time; the rest
is SEARCH STRUCTURE (how many renders get issued). A GPU (Vulkan/wgpu in
the native service) would batch the screen fan-outs (thousands of
independent candidates → one kernel) and maybe the CMA populations:
realistically ×2–4 on the whole frame, for months of infra (drivers,
headless validation) — AND it breaks the bit-identity contract (GPU
reduction order ≠ CPU f64 order), so it could only ship as a separately
quality-gated engine, not a drop-in. The cheaper CPU levers that keep the
contract (the next iterations): a base-row cache in the warp screens
(render the base recipe once per candidate, re-apply only the tested warp
per grid point — bit-identical, ~×1.5–2 on the whole frame), moving
dft_rival's CMA to overlap the main chain, `target-cpu=native`+LTO, and
early exit when the fit is already at the mechanism floor.

### 17.7 Gates

- cargo 16/16; corpus 64: T=1 ≡ pre-parallel build (bit-identical JSON
  minus `ms`), T=4 ≡ T=1; spot 00/04/07 via the HTTP service ≡ sequential
  CLI (recipe + metrics bit-identical; `source` is null as in the old wasm).
- svelte-check 0 err / 3 pre-existing warn; wte-wire/mirror/3-way formally
  untouched (no wire, no renderer changes).

## 18. Warp-scan base-row cache: stop re-rendering the frozen recipe (2026-12-04)

### 18.1 What was slow and the fix

After §17 the per-frame wall time is dominated by SEARCH STRUCTURE, not
render cost. The single biggest structural waste was in `optimize_warp`
(the warp SCREEN and REFINE passes): every grid point of a warp-parameter
coordinate-ascent re-rendered the WHOLE recipe (up to 8 sources + their
warp chains + up to 8 out warps, ~200 µs on a fat frame) although only ONE
warp's params change between grid points.

Fix (bit-identical by construction): precompute the frozen part ONCE per
`optimize_warp` call and per grid point re-evaluate only the tested warp +
the cheap pointwise tail. The tested warp is always the LAST of its chain
(`add_warps` appends) and always enabled — both call sites verified.

- **Out scan** — `base = render_pre_out(snapped_cfg, skip 1)` (already in
  the code base, used by the additive LSQ): the exact pre-warp line of the
  tested (last) out warp, unclipped, in final (mirror-reversed) order. Per
  eval: `warp(t, base) + clip` (or the additive fast expression, §18.2).
- **Per-source scan** — `source_rows(snapped_cfg, tested warp disabled)`:
  each enabled source's final contribution row (shape → g/b → its full
  frozen warp chain), in enabled-slot order — the exact rows `render` feeds
  to `combine_sources` (per-(source, point) computation is pure, so the
  source-major build yields the same f64 values as `render`'s point-major
  loop). Per eval: the tested source's warp + `combine_sources` + invert +
  the frozen out warps + clip + mirror — `render`'s tail verbatim.
- The tested warp's params are snapped with `snap_warp_param` per eval —
  exactly what `snapped()` does inside the old per-eval full render (the
  probes use off-grid mid points; snapping is applied the same way).
- `WTEFIT_WARPCACHE=0` disables the cache and restores the old full-render
  evaluator (calibration / A-B; read once, no hot-path env allocs).

New code: `mech.rs` `source_rows` / `src_eval` / `out_eval` +
`frozen_out_add_parts`; `fit.rs` `Cwe` + the reworked `obj` closure (which
must take `c: &RenderCfg` as a PARAM — a capture of `cfg` would clash with
the scan closures' `&mut` borrow, E0502).

### 18.2 The additive-fast-path trap (first version was SLOWER)

First version routed every warp application in the cached tail through the
generic `warp()`. On frame 04 (out stack: 4 additive + 4 Bitcrush) that
meant the frozen additive warps re-computed their harmonic part per POINT:
Ultra = 15 libm `sin`s × 256 points ≈ 350 µs/eval — 1.5–2× more expensive
than the full fast-path render it replaced (clean T=1: 57.9 s cache-ON vs
47.0 s cache-OFF — measured regression, bit-identical but slower).

Fix: the cached evaluators must go through `render`'s own fast path:

- frozen additive OUT warps in the per-source tail: `AddParts` buffers
  filled ONCE per `optimize_warp` call by the SAME `fill_add_part`
  (oi ascending, fresh pool — `render` fills out warps first too, so slot
  assignment and every buffer value are bit-identical), applied per point
  via the SAME `apply_add_part(w, adds[slot][i], o)` call;
- an ADDITIVE tested warp in the out scan: the harmonic part is refilled
  per eval with the scanned amplitudes (same `k`-outer/`i`-inner
  accumulation) and applied with the exact `apply_add_part` expression —
  the amplitudes are precisely what the scan varies, so the buffer must be
  per-eval; the 15 `sin`s are what the cache exists to avoid;
- `WTEFIT_ADDFAST=0` is honored: the cached path falls back to `warp()`
  exactly as `render` does, so both calibration switches compose.

Per-eval cost after the fix: ~1–2 µs (additive: block-FMA refill +
`apply_add_part`; non-additive: one `warp()` + clip).

### 18.3 Timings

Spot frames, clean (no contention), T=1:
- 04: 47.5 s (cache off) → 34.2 s (cache on) = ×1.39;
- the warp stage itself (FitTiming `warps` bucket, 04): 9708 → 1399 ms =
  ×6.9; the Design-C rival's polish (which runs `add_warps`) fell
  5111 → 883 ms = ×5.8.
- What the bucket split shows (04, T=1): the warp stage was only ~21% of
  the frame — `rank` (26.4 s, the 30-type skeleton scan) and
  `cosrival_skel` (14.3 s, the Design-C rival's greedy skeleton) are the
  giants, and both are already type-parallel (§17), so they only shrink
  with `WTEFIT_THREADS`, not with this cache.

Full corpus (64 frames, same contention setup as the §17 baselines:
T=1 → 8 fits in flight; T=4 → 2 fits × 4 threads), per-frame wall time
(JSON `ms`, incl. ~100 ms process startup):

| | median | mean | worst | corpus total |
|---|---|---|---|---|
| T=1, cache OFF (par_seq) | 79.9 s | 80.4 s | 136.9 s (22) | 85.8 min |
| **T=1, cache ON (cw_seq)** | **44.2 s** | 45.6 s | 80.3 s (34) | 48.6 min |
| T=4, cache OFF (par4) | 19.1 s | 19.4 s | 33.8 s (32) | 20.7 min |
| **T=4, cache ON (cw_par4)** | **11.2 s** | 11.3 s | 19.3 s (32) | 12.1 min |

**All 64 frames are faster in BOTH comparisons** (no regressions): T=1
median ×1.81 (max ×2.34 frame 54, min ×1.31); T=4 median ×1.70 (max
×2.34 frame 14, min ×1.21). Spot frames T=4: 00 (k=2, quiet): 6.1 →
**4.0 s**; 07 (k=8, the pain): 30.5 → **16.6 s**; 04 (7-voice heavy):
31.6 → **17.8 s**. mean rmsErr = 0.0780 in all four runs.

Cumulative vs the pre-§17 in-browser wasm fitter: a heavy frame was
≈3 min in the browser; it is now ≈17 s through the service (×~10).

Follow-up lever measured but NOT taken: `rank` (26 s of a heavy T=1
frame) re-renders each (type, h, φ) single-source row in EVERY skeleton
slot although the row itself is slot-invariant (only the residual
changes) — a cross-slot row cache or LUT-rotation φ scan could cut it
~2×, at the cost of a new structural project with its own corpus gate
(the φ16 calibration, §13/B2, makes any φ-grid change forbidden without
a full corpus re-gate). Deferred.

### 18.4 Gates

- **corpus 64 bit-identity: cache OFF ≡ cache ON — T=1: 64/64
  `par_seq` ≡ `cw_seq`; T=4: 64/64 `par4` ≡ `cw_par4`** (JSON minus
  `ms`); mean rmsErr 0.0780 in all four runs.
- Spot A/B (WTEFIT_WARPCACHE=0 vs =1, T=1): 00/04/07 bit-identical
  (final code, incl. the fast-path fix).
- cargo 17/17 (the `run_sync ≡ run` regression still green).
- WTEFIT_ADDFAST=0 composes with the cache (both calibration switches
  fall back to the generic `warp()` path, as `render` does).

## 19. Sharp teeth: the tip metric + coordinate-walk corner polish (2026-12-04)

User report: «я хочу чтобы ты сосредоточился на том чтобы острые углы стали
по-настоящему острыми, а не как сейчас». Frames: 6042_04 and 07 — «зубцы
сглаженные»; 6042_11 — «половина высоты у зубьев отрезается»; 6042_13 —
«получились острыми, проанализируй почему». Fitter-only, env-knobbed,
corpus-gated (plain rms never regresses beyond a small budget).

### 19.1 What the eye actually measures — the tip metric

Perception correlates with the TIP of each tooth: its depth and its
narrowness, NOT the steepest flank slope. Per-tip metrics
(`tip_ratios()`, pure function of target row + fit row):

- target tips = local extrema with |depth| ≥ 0.15 vs the local ±10 base,
  min spacing 5 samples, cap 24 deepest (deterministic);
- per-tip DEPTH RATIO = (fit's same-sign depth in the same ±8..±10 window)
  / (target's depth): ≈1.0 = sharp, 0.5 = the tooth is half cut off;
- badness = Σ max(0, 1 − ratio) over the tips (0 = perfect);
- stage gate (a frame is polished only when it visibly suffers): ≥2 bad
  tips (ratio < 0.85) OR one with ratio < 0.70.

The 13-vs-others answer (why 13 "is sharp" while the others are not):

| frame | fit tips w50-ratio (fit/target) | total tip-height ratio | reading |
|---|---|---|---|
| 13 | ≤ 1.25 (narrow, like the target) | 0.66 | narrow tip reads as SHARP even at partial depth |
| 11 | 3.3–4.7 (WIDE, target w50 = 2–3 samples) | 0.63 | wide shallow notch = "half cut off", smeared |
| 04 | 0.67–1.55, tooth @30 = 56% depth + flat bottom | 0.79 | the comb period ≈ 7 samples (k≈34 — outside the linear span) |

So sharpness is a width/depth question at the tip, and the shipped recipes
were under-converged on the wire grid — see below.

### 19.2 The additive span is a dead end (measured, ruled out)

The "clean" full-span recipe (top-8 |c_k| cosine sources + the exact
render-grid DFT sines 1..31 in the additive warps, Mix=1) is WORSE than
the shipped splatter recipes on plain rms AND on the gradient-weighted
J_w:

| frame | span rms | shipped rms | span J_w / shipped J_w |
|---|---|---|---|
| 04 | 0.0516 | 0.0444 | 1.15× |
| 07 | 0.0903 | 0.0374 | 6.65× |
| 11 | 0.1208 | 0.0948 | ~2× |
| 13 | 0.1432 | 0.0935 | ~2× |

`WTEFIT_DFTSKEL=1` (always-polish the DFT rival) → all four frames
bit-identical (the rival's CMA polish also loses to the shipped
recipes). The «пол» floor badge overestimates reachability: it ignores
the 8-cosine-slot limit and wire snapping. The splatter in the shipped
recipes is not waste — it is the mechanism's only way to reach the
inexpressible band.

### 19.3 Cancellation balance — why CMA-ES cannot move at all

The winner sits on a CANCELLATION BALANCE: the non-linear warps' splatter
is cancelled by finely tuned additive amplitudes, so ANY single-parameter
deviation is catastrophic in plain rms. Measured on 04 (100 single-grid-
step probes over all 100 additive params):

- Additive Shape Mix 0.25 (vs the balanced 0.687) → rms ×6.7;
  Mix 1.00 → rms ×4.3; amplitude scale 1.5 → rms ×4.0;
- the base point is a strict local minimum of J_w (gradient weights, W=16);
- yet 22/100 single-step moves IMPROVE J_w (some improve plain rms too:
  −3.5e-5/step) → the shipped recipe is simply under-converged on the
  wire grid. The CMA plateau stop (window 25 × λ≈17) killed it early.

Corner-polish v1 (main CMA, plateau production, gradient J_w) → 0%
improvement in 400–425 evals on all four frames. v2 (main + 4 restart
seeds: kicks σ 0.15/0.30, additive-push Mix=1 current-amps, additive-push
LSQ-amps; plateau disabled; 7565 evals) → STILL 0%, bit-identical on all
four. CMA's σ=0.15 normalized jumps land in the catastrophic basin and
cannot follow the gentle multi-step ridge to the sharper point.

### 19.4 The coordinate walk (the shipped stage)

A deterministic multi-scale COORDINATE ASCENT on the wire grid
(`corner_polish` in `fit.rs`, runs last in `fit_bytes_timed`):

- variables: the full `VarSpace` (source h/p/g/b + every enabled warp
  param), fixed order;
- step: exactly ONE wire-grid step per variable — q8: 16/255, 1/255,
  2/255, 2/255; q12: (hi−lo)/4095; Bitcrush `Bits`: 1.0 (integer);
  enum params skipped — the walk only ever lands on real grid points;
- probes: ±{1,2,4,8} steps per variable; keep the best probe that lowers
  J_w AND stays inside the plain-rms budget; N sweeps (default 3, stops
  on a moveless sweep) — a move in one param changes the optimum for the
  next (04: 12 moves in sweep 0, 1 in sweep 1, 0 in sweep 2);
- objective: J_w = Σ w_i·e_i²/Σw_i with w_i = 1+Wtip (default 64) inside
  every BAD TIP's ±8 window, 1 elsewhere — the search spends its plain-
  rms budget exactly where the teeth are rounded;
- acceptance: badness improved ≥2% relative AND plain rms ≤ +3%
  (`WTEFIT_CORNER_BUDGET`); the accepted metrics are recomputed from the
  new row;
- no RNG, sequential → deterministic by construction, T-invariant.

Python proof-of-concept first (`/tmp/opencode/polish_test.py`, 4-step
base probes): 04 ACCEPT (badness 1.798→1.252, +2.7% rms), 13 ACCEPT
(4.35→4.06, rms −0.6%), 07/11 REJECT. The Rust port with exact 1-grid-
step probes found what the coarser Python walk missed: 07 and 11 now
ACCEPT too.

Results (Rust, T=1, `WTEFIT_CORNER=1`, vs the shipped pre-§19 recipes):

| frame | badness | plain rms | total tip-height | notable tips |
|---|---|---|---|---|
| 04 | 2.419 → 1.590 (−34%) | 0.04435 → 0.04469 (+0.8%) | 0.79 → 0.81 | @30: 0.56→0.63; @22: 0.74→0.91; @37 narrows (w-ratio 1.55→0.82) |
| 07 | 1.712 → 1.460 (−15%) | 0.03738 → 0.03808 (+1.9%) | 1.08 → 1.08 | @62 width 0.35→0.47 of target |
| 11 | 8.783 → 5.981 (−32%) | 0.09476 → 0.09383 (−1.0%) | 0.63 → 0.76 | all 8 teeth deepen; narrowest @14: 0.39→0.50 AND narrows (w-ratio 4.67→0.67) |
| 13 | 5.718 → 5.314 (−7%) | 0.09353 → 0.09464 (+1.2%) | 0.66 → 0.70 | stays narrow — the user's "sharp" control stays sharp |

6042_11 is the user's «половина высоты у зубьев отрезается» frame: every
tooth got deeper and the narrowest got narrower — the cut/smeared look is
gone (and it is a pure plain-rms IMPROVEMENT, −1.0%).

### 19.5 Knobs

- `WTEFIT_CORNER` — ON by default; `=0` disables the stage → output
  bit-identical to pre-§19 (gate for A/B);
- `WTEFIT_CORNER_W` — tip-window weight (default 64);
- `WTEFIT_CORNER_BUDGET` — plain-rms cost cap (default 3%);
- `WTEFIT_CORNER_SWEEPS` — sweeps (default 3);
- `WTEFIT_CORNER_DIAG` — 1 → gate/walk/acceptance trace on stderr.

Contract: additive `metrics.cornerGain` (relative badness reduction the
polish bought; 0 = untouched, `#[serde(default)]` — old .fit.json load
unchanged). No wire, no renderer, no UI changes.

Cost: ≈1–2 s per gated frame (≈2000 renders × ≈300 µs); ungated frames
pay only the tip census (24 × 256).

### 19.6 Known limits

- 6042_11's narrowest teeth (target w50 = 2–3 samples → k≈40–80) are
  partly in the mechanism's inexpressible band (6.9% of the target's
  power there): the polish deepens them but CANNOT restore the true
  width — structural limit, the same band the «механизм ограничен» badge
  reports (11: 93% of the residual power is inexpressible).
- The walk only moves within the current recipe's mechanism (same voices,
  same warps); it does not add or remove structure.
- Rust 1.96.1 (2026) removed the `f`/`%` format traits: `{:.5f}` /
  `{:.0%}` no longer compile — the crate uses `{:.N}` and manual ×100.

### 19.7 Gates

Corpus 64 (Roikat_6042), T=4, NPROC=2 (the §18 contention protocol:
2 fits × 4 threads = 8 = nproc; an accidental NPROC=8 run looked 3.7×
slower — pure oversubscription, the walk itself costs <1 s, see FitTiming
`corner` bucket = 91 ms on 05):

- **quality: 25 unchanged / 39 changed / 0 violations** — unchanged
  frames bit-identical (config + target + metrics minus the additive
  `cornerGain`); changed frames: target bit-identical, plain rms within
  the +3% budget (max +3.00%), `cornerGain` > 0. Mean rms delta over the
  39 changed = +1.68%; mean `cornerGain` 0.153. Corpus mean rmsErr
  0.0780 → 0.0787 (+0.96%) — the whole corpus trades <1% plain rms for
  visibly sharper teeth on 39 frames.
- **timing: median 11.2 s → 11.2 s, mean 11.3 s → 11.6 s** (T=4). Only
  11/64 frames are >10% slower — the frames with 18–24 bad tips run all
  3 sweeps over ~80 vars (worst: 15: 10.5 → 17.1 s). The walk is
  sequential by design (determinism), so it cannot use threads.
- **determinism: T=1 ≡ T=4 bit-identical** on 04/07/11/13 (JSON minus
  `ms`) — the walk has no RNG and no parallel reduction.
- **no-op: `WTEFIT_CORNER=0` bit-identical to the pre-§19 baseline** on
  00/04/07/11/13/20 (the stage returns before doing anything).
- cargo 17/17. No wire/renderer/UI changes (fitter-only diff; the
  `cornerGain` field is additive, `#[serde(default)]`).
- Headless UI smoke (Chrome 146, new server binary): load 04.wav →
  in-page Fit through the native service (29.3 s under corpus
  contention) → page config **bit-identical to the corpus CLI output**
  (modulo `name`: the service has no file name → "Fitted Wave", the
  documented §17 behaviour), rmsErr + cornerGain bit-identical, badges
  «сид 187 B», «rel 8.2%», «механизм ограничен: 68%», «пол 7.4%» all
  rendered, 0 console errors / 0 exceptions.

## 20. Rank row cache: the single-source rows are slot-invariant (2026-12-04)

The deferred §18 lever, taken: the skeleton rank scan re-renders each
(type, h, φ) single-source row in EVERY skeleton slot, although the row is
a pure function of those three arguments (frame 0, g=1, b=0 — independent
of the slot's residual, the target, the seed, the budget). On a heavy frame
that is 30 types × 254 h × 16 coarse φ ≈ 122k rows × up to 8 slots ≈ 1 M
renders: rank = 26.4 s of a 44.2 s T=1 frame (60%), and the biggest single
bucket everywhere.

### 20.1 Design

`RankRows` (fit.rs): a process-global `OnceLock` table of ALL rank rows —
30 × 254 × 16 slots × 256 f64 = 248 MB — plus per-row sums (Σrow, Σrow²).
Rows are built once per process (the first rank call; the build is fanned
over the worker pool, ~0.15 s at T=4) and shared across every skeleton
slot, every `fit_one`, every frame, every server request (read-only after
build → thread-safe). NOISE rows are stored at ci=0 only (the legacy loop
evaluates noise once per q — the phase does not enter the seed — so the
pairs list keeps its exact shape).

Per slot, each (ty, q, ci) then pays only:

- t1 = Σ residual[i]·row[i] (one 256-MAC dot),
- `lsq_solve(s0, s1, t0, t1, n)` — the 2×2 closed form,
- `lsq_sse(residual, row, g, b)` — the 256-MAC residual pass,

≈1 µs vs the ≈14 µs render+lsq of the legacy path. `lsq_solve`/`lsq_sse`
are the exact tails of `lsq_gb` factored out (the legacy function now calls
them — one code path, no drift).

Bit-identity is by construction: the rows come from the SAME
`lut_row_fast`/`shape_row` code the legacy loop called; the row sums use
the SAME ascending-i accumulation as `lsq_gb`'s first pass; the per-slot
t0 (Σ residual) is the same value the legacy loop recomputed inside every
`lsq_gb` call (now computed once per slot); the dot t1 keeps the same
ascending-i order; the arithmetic is unchanged. Same scores → same stable
sort → same `top_pairs` cut → same downstream. The φ16 grid is untouched
(the §13/B2 calibration stays valid — this cache reuses, never re-tunes).

Knob: `WTEFIT_RANKCACHE` (default ON; `=0` → the legacy loop, bit-identical
to §19). If a cache built with a different `cphi` already exists
(`WTEFIT_COARSE_PHI` calibration override), the legacy path is used
instead of corrupting the scores.

### 20.2 Results

| | T=1 (05, quiet) | T=1 (04, heavy) | corpus T=4 median |
|---|---|---|---|
| rank bucket | 10.25 s → **1.94 s** (×5.3) | 26.4 s → **4.05 s** (×6.5) | — |
| frame total | 12.54 s → **4.25 s** (×2.95) | 44.2 s → **12.5 s** (×3.5) | **11.2 s → 6.4 s** (×1.75) |

Corpus 64 (T=4, NPROC=2): **ALL 64 frames faster, zero regressions**,
top gains 16: 17.0→5.2 s (×3.28), 14: 8.3→2.8 (×3.01), 15: 17.1→6.4
(×2.68); worst-case frame 2× (43: 12.3→8.3 s). Corpus timing range now
2.1–9.6 s (was 4.0–19.3 s). The frame total win is smaller than the rank
bucket win because `rescan` (the exact 256-φ pass over the top pairs) is
now the largest bucket on heavy frames (4.0 s on 04 T=1) and `cmaes`/
`symfit` are already thread-parallel.

### 20.3 Gates

- **corpus 64 BIT-IDENTICAL: `cp4rc` (cache ON) ≡ `cp4` (cache OFF, the
  §19 output)** — JSON minus `ms`, T=4 NPROC=2; mean rmsErr 0.0787 in
  both.
- T=1 spot 00/04/07/11/13/20: cache OFF ≡ ON bit-identical (6/6).
- cargo 17/17. No wire/renderer/UI changes (fitter-only; the only UI edit
  is the Fit-button time hint: ≈4–20 s → ≈2–10 s, corpus-measured).
- svelte-check 0 errors / 3 pre-existing warnings.
- Server restarted onto the new binary (rank cache warms on the first
  request, ~0.15 s at T=4).

## 21. Rescan row cache: tried and REVERTED — the working set does not repeat (2026-12-04)

The §20 follow-up predicted an on-demand (ty, q) → 256-φ row cache for the
rescan (the new #1 bucket) would cut it several-fold. It was built
(bit-identical, `WTEFIT_RESCAN_CACHE` knob, 320-entry ≈160 MB cap, Arc
entries, lock released during builds) and **measured to be a dead end**:

- **Within one fit: 17% hit rate.** `--diag-rescan` on the heavy frame 04:
  lookups=2400, hits=408, builds=1992. The 2400 lookups are the 4 symmetry
  combos × ~15 skeleton passes × 40 top pairs; 1992 of them are UNIQUE
  (ty,q). The rescan only re-scans its OWN top-40 pairs, and those differ
  per slot (different residual) and — decisively — per symmetry combo
  (invert/mirror re-rank the (type, harmonic) pairs, so the 4 combos' top
  sets are ~83% disjoint).
- **Build cost = legacy render cost.** Building one (ty,q) entry renders the
  same 256×256 `shape` calls the legacy loop would have made, so each miss
  costs as much as the work it avoids. Net single-fit T=4 gain: 4.36 s →
  4.26 s (**2.3%**), T=1 frame 04: rescan 3.87 s → 3.54 s (8.5% of that
  bucket only).
- **Server cross-frame reuse: 0%.** The real user path is the long-lived
  sidecar (many fits, one process), where cross-wave reuse was the hoped-for
  win. A/B with the SAME 5-frame sequence (04 05 06 07 08), server at T=4,
  rank cache ON in both: RESCAN_CACHE=1 walls 4.22/0.96/0.58/3.71/3.13 s
  vs RESCAN_CACHE=0 walls 4.40/0.96/0.57/3.70/3.13 s — IDENTICAL. The fast
  05/06 (~0.6–1 s) are simply quiet frames (4–6 voices, early skeleton
  stop), not cache hits. (All 5 server outputs BIT-IDENTICAL to the T=4
  CLI, so the A/B was on identical recipes.)

**Why §20 worked and §21 did not:** the rank cache is effective because rank
re-scans the FULL 30×254×16 grid in every slot — the same 122k rows repeat
8× (once per slot) and across combos, so an entry is paid back many times.
The rescan re-scans only its own top pairs, which by construction do not
repeat (that is what makes them the "top"). A row cache is only worth it
when the working set is re-read; here the working set is the whole cost.

**Reverted:** the `RescanEntry`/`RESCAN_ROWS`/`rescan_entry` machinery, the
rescan-loop cache branch, and the `--diag-rescan` flag were removed; the
rescan loop is byte-for-byte the §20 code (plus a NOTE comment recording
this). Verified: T=1 spots 04/05 bit-identical to the §20-state output,
cargo 17/17, and the T=4 server A/B above. A NOTE comment at the rescan
loop keeps the lesson in-tree.

### 21.1 Where the T=4 wall actually goes (WTEFIT_WALL=1)

With the rank cache in, the single-fit T=4 wall splits as:

| | pass1 (skeleton, 4 combos par) | pass2 (full, n_full combos par) | corner+select | total |
|---|---|---|---|---|
| 04 (heavy) | 1.47 s | 2.77 s | 0.18 s | 4.4 s |
| 05 (quiet) | 1.23 s | 0.38 s | 0.10 s | 1.7 s |

Quiet frames are pass1/rescan-dominated (rank is now cached); heavy frames
are pass2/CMA-dominated (cmaesEvals = 33 824 on 04 vs the 12 000 per-combo
budget — ~3 of 4 combos survive the loose 3×+2e-2 skeleton cutoff and each
gets a full CMA). The thread-SUMMED stage buckets (symfit 16.3, cmaes 15.4,
…) do NOT map to wall time — nested parallelism (4 outer combo threads ×
4 inner pool threads) double-bills overlapping work; only WTEFIT_WALL
measures the real split.

**Thread count A/B (bit-identical, T-invariant):** T=2 / T=4 / T=8 on 04
→ 4.76 / **4.27** / 4.72 s; on 05 → 1.72 / **1.55** / 1.66 s. T=4 is already
optimal: T=8 costs ~10% (16→36 runnable threads on 8 cores, oversubscription),
T=2 costs ~11% (less parallelism). Proper outer/inner thread partitioning
would recover at most ~5% — not worth the `threads`-param refactor through
`fit_one`.

### 21.2 The inverted combos collapse in natural space (a correctness-level finding, not a speed lever)

`--diag-sym` + a `WTEFIT_STAGE_RMS=1` probe (per-stage rms inside `fit_tail`,
plus per-combo natural-space rms in pass 2) show, on 04 and 07:

- All 4 combos fit their TRANSFORMED target well: skeleton 0.088–0.101,
  and after combine/warps/CMA in transformed space all reach ~0.044–0.046.
- But the two INVERTED combos (i=true), once the `invert` modifier is
  re-applied and measured in NATURAL space, collapse to ~0.99 (04: 0.995 /
  0.986; 07: 0.952 / 0.951). The natural combos stay ~0.044 and win.

The collapse is NOT visible before or during the CMA (the transformed-space
fit is good throughout `fit_tail`) — it appears only in the final
natural-space render. So the inverted combos legitimately burn a full CMA
budget (12k evals each) that can never win, but there is no cheap early
signal to skip them: the skeleton in natural space is fine (0.094–0.101),
and the collapse is introduced by the full pipeline's warps interacting with
the re-applied `invert` (the modifier does not commute with the nonlinear
warp stack — `render(invert·c) ≠ −render(c)`).

Why this is not a clean speed lever:

- **Early-termination is impossible** without running the CMA (the collapse
  is only measurable after it).
- **Tightening the skeleton cutoff** to drop the inverted combos would also
  drop valid candidates — on 07 the WINNER (f,t, full 0.03738) has a
  non-best skeleton (0.10425; the best-skeleton combo (f,f) 0.09428 gets
  0.04006). The winner is not always the best-skeleton combo, so any
  skeleton-based exclusion risks a quality regression → corpus gate required.
- **CMA budget tiering** (best-skeleton gets 12k, the rest 6k) has the same
  07-style risk: the winner can be a lower-ranked-skeleton combo.
- **Fixing the non-commutativity** (making `invert`/`mirror` commute with
  the warp stack so the inverted combos become valid ~0.044 candidates) is a
  correctness change to the symmetry machinery — it would change which combo
  wins on some frames and is out of scope for a speed task (and would need
  its own full corpus quality gate + re-verification of the sharp-teeth
  results).

So the ~2-of-4 wasted CMA on heavy frames stays for now; it is the price of
the (correct) best-of-4 symmetry selection with a loose, corpus-gated
skeleton cutoff.

### 21.3 Remaining levers (all search-algorithm changes, each needing its own 64-frame corpus quality gate per the §13/B2 discipline)

- **Rescan exact-φ screen 256 → 128 + local refine** (~40% rescan cut).
  128 is above the h≤16 Nyquist (no aliasing), but the selected φ index can
  still shift → gate required. QUANTIFIED RISK: it cuts phase resolution on
  exactly the sharp-tooth frames (04/07/11/13) the user prioritized — the
  two harmonics that form a tooth are sensitive to ~1° phase, so this is the
  highest-risk lever for the §19 results. Expected gain is also smallest
  there (heavy frames are CMA-dominated, rescan is only ~1 s of the 4.4 s).
  On quiet frames (the majority of the corpus) the gain is larger
  (~30%) and the sharp-teeth risk lower — but it is one knob for all frames.
- **Smaller `top_pairs` pool (40 → N):** proportional rescan cut, same
  pair-selection risk class as the coarse-φ lesson (§13/B2: a cut pair can
  be the true winner).
- **Fewer CMA restarts / evals:** the plateau stop already cuts quiet
  frames (3 985 of 12 000 evals); heavy frames consume the full budget, so
  cutting it trades polish quality directly.

**Net:** the rank cache (§20) was the last large bit-identical win. The
rescan cache (§21) is a documented dead end. Further speed now means
accepting a corpus-gated quality risk on the search, with the rescan φ-screen
being the riskiest for the sharp-teeth frames. No further speed change was
made in this session beyond the (reverted) rescan cache; the shipped state
is rank-cache-ON / rescan-cache-OFF, bit-identical to the §20 corpus
baseline (cp4rc), mean rmsErr 0.0787.

## 22. Worker pool + parallel corner walk + CMA budget 12000 → 1000 (2026-12-04)

User request: «давай попробуем ещё увеличить скорость» → safe package
(1: parallel corner walk, 2: CMA budget probe, 4: outer/inner thread split).
All three shipped; the last one is the big one.

### 22.1 Global heavy-worker pool with an OUTER/INNER split (the first version REGRESSED)

The §17 parallel sites nest: 4 symmetry combos × fit_one × {rank, rescan,
warp, CMA, …}. The raw spawned-thread count is a product of nesting levels —
4 combos × 4 inner workers = 16 runnable on 8 cores (~3–5% wall loss, §21.3).
The pool holds `nproc` tokens; a worker takes one right before `f(i)` and
returns it right after, so at most `nproc` threads are inside an evaluator
machine-wide (process-global — concurrent server requests share the budget).

**The trap (measured):** the first version gated EVERY `par_collect`,
including the PARENT combo fan-outs. A parent parks in `join()` — not
runnable — while its children work, but it still HELD its token for the
whole pipeline. Result: 4 combos held 4 of the 8 tokens for the entire fit,
leaving the inner rank/rescan/CMA phases 4 runnable threads instead of the
16 before → a **+26–29% REGRESSION** (04: 4.27 → 5.38 s, 05: 1.55 → 2.00 s
at T=4; still bit-identical — only the scheduling had changed).

**The fix — outer/inner split:** parents (the symmetry-combo fan-outs at
pass1/pass2, the CMA restart-seed fan) use `par_fan` (bare threads, no
token); only LEAF sites gate on the pool — `par_collect` (rank, rescan,
score, warp screen/refine, corner probes) and cmaes's `par_eval` (via the
pub(crate) `with_worker_token`). After the split the runnable count is
exactly `min(leaf demand, nproc)` = 8: every phase runs saturated, no
oversubscription, no idle cores. Bit-identity is preserved by construction
(fixed slots, per-core f64 ops, reduction order all unchanged). Deadlock-
free: a token holder only runs a leaf `f(i)` that never spawns workers or
waits for a token; parents hold no token while waiting on their token
workers — no wait cycle. T=1 is untouched (`workers <= 1` returns the
sequential loop, no tokens).

Gates: spot 00/04/05/07/11/13/20 — T=1 AND T=4 BIT-IDENTICAL to the shipped
cp4rc state, T=1 ≡ T=4 (T-invariance); wall restored (04: 4.34 s, 05: 1.59 s,
11: 3.56 s, 13: 3.33 s ≈ the pre-pool numbers).

### 22.2 Parallel corner walk (the §19 stage was sequential by habit, not by need)

`corner_polish`'s 8 probes per parameter (m = 1,2,4,8 × sgn = ±, legacy
order) are pure functions of (cfg, space, u, i, slot) — now evaluated with
`par_collect(8, nproc())` and reduced in SLOT ORDER with the EXACT legacy
selection (strict `<`, first wins) → bit-identical to the sequential loop,
T-invariant (part of the §22.1 spot gate). The diagnostic `probes` counter
recomputes the legacy in-range test without the renders (same range check
and du expression). Wall: the probe part runs ~8× faster; absolute gain is
small (corner ≈ 0.06–0.11 s of a 3–4 s fit — it is the LAST stage, all other
threads are free, and most frames stop at the `rms0 < 0.015` early-exit),
but the walk no longer serializes on the worst frames (11: 18–24 bad tips).

### 22.3 CMA budget: 12000 was a vestigial cap — the plateau stop does the real work

**The null probe (a lesson).** `WTEFIT_CMA_EVALS=9000` and `=6000` were run
on the full 64-frame corpus: 64/64 BIT-IDENTICAL (both) — and the wall
times were IDENTICAL to the default (200 s / 198 s corpus totals). First
suspicion: load noise. Direct A/B on frame 04 exposed the truth:
`cmaesEvals` = 33 824 for 12000, 9000 AND 6000 — **the env knob had no
effect in that region**. The budget never binds below ~6000 per symmetry
fit: a bit-identical probe that does not change the eval counter gates
NOTHING. (An extreme value, 500, moved the evals to 10 099 — the knob is
alive, the 6000–12000 band was simply inert.)

**Why.** The plateau stop (window 25 generations, tol 1e-6 × max(1,
baseline), floor 3e-5) converges EVERY CMA instance on the corpus in
~500–800 evals. Frame 04's 33 824 evals = ~20 CMA instances (4 combos ×
main+restarts + cos_rival + dft_rival) × their natural plateau length. Once
a run stalls, no eval can improve the winner by more than ~25×tol ≈ 2.5e-5
rms — the extra 11 000 evals at the 12000 cap were polishing a plateau that
was already flat. The 12000 default was set in the stage-1 era («the saved
wall-clock is redirected into polish») before the plateau stop + the cheap
pre-stages made the mains converge in hundreds of evals.

**The wall ladder (T=4 spot, frame 04 / 11 / 13 / quiet 05):**

| B (per-combo) | main | 04 | 11 | 13 | 05 |
|---|---|---|---|---|---|
| 12000 (shipped) | 4800 | 4.37 s | 3.56 s | 3.33 s | 1.59 s |
| 3000 | 1200 | 4.27 s | 3.47 s | 3.35 s | 1.52 s |
| 2000 | 800 | 4.13 s | 3.38 s | 3.26 s | 1.58 s |
| **1000** | **500** | **3.74 s** | **2.91 s** | **2.77 s** | 1.53 s |
| 500 | 500 | 3.45 s | 2.68 s | 2.51 s | 1.59 s |

The cliff is between main_budget 800 and 500: the heavy-frame mains plateau
in 500–800 evals, so everything below 2000 is free until it cuts a main that
genuinely stalls late — which the corpus gate now answers. Quiet frames are
unaffected (they plateau in ~4k evals total, already below 6000).

**Gates (the decision):** full 64-frame corpus, T=4, NPROC=2:
- `WTEFIT_CMA_EVALS=1000` → **64/64 STRICT bit-identical** (mean rmsErr
  0.078711 unchanged), corpus wall 166 s (was ~200 s, −17%);
- `WTEFIT_CMA_EVALS=500` → **64/64 STRICT bit-identical**, 153 s (−23%).

**Shipped: default 1000** (`Budget::cmaes_evals()`). It gives main_budget
500 — the SAME as 500 (the `.max(500)` floor) — while keeping the restart
mechanism LIVE at a minimal ~83 evals/seed (the corpus says those restarts
add nothing today, but the path stays alive and tunable via
`WTEFIT_CMA_EVALS`; `=500` skips them outright for ~0.3 s less on heavy
frames). The 6000/9000 null probe is documented here so the next speed
investigation starts from the eval counter, not the JSON diff.

UI: the Fit-button time hint is now ≈2–5 s (corpus-measured: median 5.1 s
under NPROC=2 contention, max 7.8 s; solo heavy frames 2.5–3.7 s).

### 22.4 Net (vs the shipped pre-§22 state, T=4 solo)

| frame | pre-§22 | post-§22 | |
|---|---|---|---|
| 04 (heavy, 8-voice) | 4.27 s | 3.74 s | −12% |
| 07 | 4.26 s | 3.98 s | −7% |
| 11 (sharp) | 3.56 s | 2.91 s | −18% |
| 13 (sharp) | 3.33 s | 2.77 s | −17% |
| 05 (quiet) | 1.55 s | 1.53 s | ≈ |

Corpus 64 (NPROC=2): median 6.4 → 5.1 s. Combined with §17 (×4.6 vs the
in-browser wasm) and §20 (×1.75 rank cache), a heavy frame is now ~×11
faster than the original in-browser wasm fit.

Gates summary: cargo 17/17; new-default spot 00/04/05/07/11/13/20 BIT-
IDENTICAL (T=1 and T=4, T-invariant); corpus 64 @ B=1000 and @ B=500 both
64/64 strict bit-identical to cp4rc; svelte-check 0 err / 3 pre-existing
warnings; headless smoke GREEN — page fit ≡ corpus CLI (rmsErr 0.044694035713781076
bit-equal, cornerGain 0.3428713720992862, «сид 187 B» badge,
`configBitIdentical: false` = the documented `name` field only, 0 console
errors, end-to-end fit ~4 s on the page).

### 22.5 What was NOT touched

- Rescan φ-screen 256 → 128+refine (§21.3) — still the one remaining
  corpus-gated search change, still the highest risk for the sharp-teeth
  frames (04/07/11/13). Not taken: the budget cut bought the heavy-frame
  wall without touching the phase resolution.
- The 2 inverted symmetry combos still burn a full (now 500-eval) CMA each
  and collapse to ~0.99 in natural space — correctness-level, unchanged
  (§21.2).

## 23. Spikiness: cheap target classifier + spiky-aware search (2026-12-04)

User ask: «для шипастых волн один подход, для волн с маленьким кол-вом
шипов — другой» — a cheap (µs-scale, pre-search) classification of the
TARGET plus spiky-aware search, in three levels: (A) classifier + UI
badge, (B) a J_w tip-weighted CMA candidate for spiky frames, (C) a
tooth_rival spike-carrier skeleton. Discipline: smooth frames stay
bit-identical, spiky frames never hard-regress (budgeted best-of), no
branching of existing stages (the §13/B2 calibration of φ-grids /
top_pairs / budgets stays untouched), every branch env-knobbed with a
bit-identical off-switch.

### 23.0 (A) The target descriptor

`target_tips(target)` (fit.rs) refactors the §19 target-side tip logic out
of `tip_ratios` into a shared `TargetTip {idx, depth, sign, w50}` set —
bit-identical: same extrema test, same 0.15 depth gate against the local
±10 base, same depth-desc stable sort, same 24 cap, same min-spacing-6
dedupe, same per-tip (depth, sign) recompute. The only new data is
`w50` — the half-width at half-depth (samples, both flanks, cap 12/flank,
base = x[i] − s·depth, the tips.py convention): w50 ≤ 8 reads as a sharp
tooth (§19.2).

`target_descriptor(target)` computes, once per fit in natural space (µs-
scale: one moment pass + the tip set + a 256-pt DFT via phasor recursion,
~32k MACs):

| field | meaning | sine reference |
|---|---|---|
| `tips` | significant tips (the §19 set) | 2 |
| `narrow` | tips with w50 ≤ 8 | 0 |
| `crest` | max\|x\| / rms(x) | 1.41 |
| `kurtosis` | m4 / m2² (raw moments) | 1.5 |
| `hiBand` | DFT power share at k ≥ 32 (the inexpressible sine band — the additive warps reach only sine k ≤ 31) | 0 |
| `spiky` | the class flag (§23.1) | false |
| `tipW50` | per-tip widths, tip order | — |

All quantities are even under invert (x → −x) and mirror (reversal), so
the class is well-defined in natural space although the search branches
work on transformed copies. Contract: additive top-level `descriptor`
(`#[serde(default)]`, camelCase) on `FitOutput` — old .fit.json files load
unchanged; the UI `.fit.json` validator is additive-compatible. UI badge
in the Import Wave metrics row: «шипы N (узких M) · spiky» (title: the
full descriptor + what the class enables).

### 23.1 The class rule — calibrated on the corpus

First rule (`narrow ≥ 2 || (crest ≥ 2.0 && narrow ≥ 1)`) classified
55/64 Roikat_6042 frames as spiky: the farm's frames are toothed by
nature, the gate selected nothing. Two observations drove the shipped
rule: (i) the two branches serve different situations, so they get
INDEPENDENT triggers; (ii) `hiBand` cleanly separates the frames whose
teeth live in the inexpressible band (11: 0.074, 13: 0.051, rest ≤ 0.002
until the next cluster at 0.012–0.019).

Shipped rule (env-tunable for no-rebuild calibration):

- **B trigger** (gates the J_w CMA candidate, §23.2): teeth the mechanism
  CAN represent but the search smooths → `narrow ≥ WTEFIT_SPIKY_NARROW`
  (default **4**) — 48/64 frames.
- **C trigger** (gates tooth_rival, §23.3): teeth in the inexpressible
  band → `hiBand ≥ WTEFIT_TOOTH_HI` (default **0.03**) — 13/64 frames
  (11, 13, 18, 21, 23, 25, 26, 50, 51, 59, 60, 61, 63; all 13 ⊆ B on this
  corpus).
- `spiky` = B ∨ C = **48/64**; smooth = **16/64**
  (00, 01, 03, 05, 06, 12, 14, 16, 28, 29, 30, 32, 35, 45, 49, 56).
- `WTEFIT_SPIKECLASS=0` = master safety knob: never spiky → all branches
  off → bit-identical pre-§23 pipeline.
- crest/kurtosis stay in the descriptor for the UI/diagnostics; they do
  not drive the class (they separate poorly on this corpus).

Key frames classify as intended: 04 (narrow 8), 07 (9), 11 (21), 13 (20)
→ spiky; 00 (0 tips), 05 (2 narrow) → smooth.

### 23.2 (B) The J_w CMA candidate

`cmaes_polish` gains a `spiky` parameter (plumbed from the descriptor
through `fit_one` → `fit_tail`; rival pipelines pass `false`). For spiky
frames, after the main CMA + restarts, one extra CMA-ES run: start = the
current winner u (all restart bases share the main VarSpace layout),
σ0 = **0.002** (≈ 8 wire-grid steps, the §19.4 survivable-basin width),
deterministic seed (seed+777), own budget `WTEFIT_SPIKECMA_EVALS`
(default 1500; the plateau stop ends it at ~400), objective = the §19
J_w (weight 1+64 inside every significant target tip's ±8 window — all
tips, so the objective is fit-state-independent).

Three measured findings shaped it:

1. **Strict best-of-plain-rms is a NO-OP by construction** (v1): the
   winner is a plain-rms local minimum, so a weighted point can only win
   by trading global rms for sharper teeth — 0/6 corpus frames changed.
   Acceptance is now the §19 corner discipline: the J_w point must
   improve J_w by ≥ 1e-4 rel AND cost ≤ `WTEFIT_SPIKECMA_BUDGET`
   (default 3% plain rms — the SAME bound the corner walk ships).
2. **σ0=0.15 collapses the population** (the production CMA σ0): the
   cancellation balance (§19.4) has a ~1–8-grid-step basin; σ0=0.15
   (≈ 600 steps) throws the whole population into a catastrophic basin
   — measured jw ×8–9 in ~400 evals, run useless (jw 0.065 → «best»
   0.57). The ladder: 0.01 still drifts (plain cost +30–170%, 0 accepts);
   0.005 drifts at the edge (+13–69%, 0 accepts); **0.002 stays inside**
   and finds real J_w gains within budget (07: a PURE improvement, plain
   −3.1%). 0.002 is the shipped default (`WTEFIT_SPIKECMA_SIGMA`).
3. The run fires per symmetry combo (4 combos → 4 parallel J_w runs,
   each in its own winner; the inter-combo selection on plain rms
   stays the final arbiter). Cost: 0.3–1.3 s wall on spiky frames at
   T=4 (in parallel with the sibling combos).

**Corpus result** (64, T=4, NPROC=2, vs the pre-§23 baseline):
**58 bit-identical / 1 improved / 5 trade (≤ +3%) / 0 violations** — all
16 smooth frames strict bit-identical, all 6 changes on spiky frames:

| frame | rel plain rms | final tip badness (Σ deficit) |
|---|---|---|
| 15 | **−3.35%** (pure gain) | 2.89 → 2.46 (−15%) |
| 13 | +1.41% | 5.31 → 4.66 (−12%) |
| 41 | +2.23% | 1.98 → 1.76 (−11%) |
| 54 | +1.16% | (improved) |
| 39 | +1.66% | 2.89 → 2.93 (FLAT — the documented wash case: the 3% budget was spent without perceptual gain) |
| 53 | +0.62% | (improved) |

Mean over changed: +0.62%. The J_w run and the corner walk are
complementary: CMA moves the point along the gentle ridge (moves larger
than the walk's ±8-grid-step probes), the walk then polishes on top of
the J_w point — 13's gain (5.31 → 4.66) is the combined effect.

Knobs: `WTEFIT_SPIKECMA` (0 = off → bit-identical pre-§23.2),
`WTEFIT_SPIKECMA_SIGMA` (0.002), `WTEFIT_SPIKECMA_EVALS` (1500),
`WTEFIT_SPIKECMA_BUDGET` (3%), `WTEFIT_SPIKECMA_DIAG` (1 = per-run
jw/plain/cost/acceptance line).

### 23.3 (C) tooth_rival — the spike-carrier skeleton

Design (mirror of cos_rival, §13): for C-triggered frames, run the
greedy skeleton against the SHARP part of the target (target minus its
DC + {cos,sin} 1..16 projection — the teeth, body removed, so the rank
screen's slots all go to high-band-rich shapes: a Spike/Saw/Square/Wave
Pkt source carries spectral content far above k = 31, unlike a sine),
then the standard polish (add_warps + CMA-ES on the FULL target — the
additive stack re-adds the body) + prune; best-of {main, rival} on TRUE
rms → can never regress. `WTEFIT_TOOTHRIVAL`: 0 / 2 (hiBand gate) / 1
(always); the inner skeleton uses `Phase::Skeleton` (stops before
`fit_tail` — no recursion into the rival).

### 23.4 tooth_rival: measured dead end on the Roikat corpus — shipped OFF

Two measurements, both negative:

1. **Probe** (temporary example, deleted): hand-rolled Spike(h,p) + 3
   DFT sines, (h,p) grid + LSQ (g,b) — best over ~5k variants per frame:
   2–3× WORSE than the shipped fit on every C frame
   (11: 0.214 vs 0.094; 13: 0.197 vs 0.095; 21: 0.421 vs 0.181; 25:
   0.505 vs 0.178; 51: 0.281 vs 0.158; 61: 0.454 vs 0.179; 59: 0.611 vs
   0.219). The teeth vary in depth/width (11: mixed narrow/wide, depths
   0.15–0.9), so one equal-amplitude spike comb (a Spike source's
   structural constraint) is a poor model.
2. **Full rival** (greedy skeleton on the sharp part — the honest test,
   any of 30 shapes per slot): won **0/13** gated frames (0/64 corpus);
   the skeleton ends up in the main pipeline's basin, polish can't close
   the gap. Wall cost would have been +4–6 s per gated frame at T=4.

Precedent: Design A (§9) — a structurally-motivated rival that the
corpus gate killed. Shipped DEFAULT OFF (`WTEFIT_TOOTHRIVAL` default
"0"); the code and knob stay for other corpora where the teeth might be
a cleaner comb. The OFF path is an exact no-op (gate check + return —
no DFT, no render): verified 64/64 bit-identical to the B-only corpus.

### 23.5 Gates summary

- **Corpus 64** (T=4, NPROC=2, final defaults: B on, C off) vs pre-§23:
  58 strict bit-identical / 1 improved / 5 trade ≤ +3% / **0
  violations**; all 16 smooth frames bit-identical; mean over changed
  +0.62%; wall median 5.2 s, total 164 s (the J_w runs ride the parallel
  combo fan-out).
- **Phase-0 gate** (descriptor + `tip_ratios` refactor only, search
  untouched): 64/64 strict bit-identical (excluding the new `descriptor`
  field) — the refactor is clean.
- **tooth_rival OFF** = exact no-op: 64/64 bit-identical to the B-only
  corpus (the only field-level diff in any pair is `ms`).
- **T-invariance**: spot 00/04/05/07/11/13/20 T=1 ≡ T=4 bit-identical
  (the J_w run uses the same `run`/`run_sync` pair as the main CMA —
  T-invariant by construction, §17.2).
- **Off-switches**: `WTEFIT_SPIKECMA=0` → bit-identical pre-B (verified
  on all 7 spot frames); `WTEFIT_TOOTHRIVAL=0` (the default) → bit-
  identical; `WTEFIT_SPIKECLASS=0` → all branches off.
- Descriptor determinism: all non-`spiky` descriptor fields
  bit-identical across the three code generations (first rule / final
  rule / +tooth_rival) — the tip set, moments and DFT are stable.
- cargo 17/17; svelte-check 0 err / 3 pre-existing warnings; headless
  smoke GREEN (fit ≡ corpus CLI on 04, «шипы 16 (узких 8) · spiky»
  badge rendered, «сид 187 B», 0 console errors); server restarted onto
  the new binary (:8001).

## 24. The DC rival fix + the per-peak teeth probe: the measured case for a wire-v4 "Teeth" source (2026-12-04)

### 24.1 The question

User: «how much accuracy can we still squeeze out of spiky waves?
`Roikat_6042_19.wav` — every tooth got averaged away» and, widened:
«is the current parameterization (8 sources from 30 shapes + warps) a
good basis, or should we roll back to some other method entirely?».
The answer, measured on the 64-frame Roikat corpus rather than argued:

**Two different stories.**

1. **Low band (k ≤ 31, smooth/mid frames) — the system is at its
   optimum.** Ruler = the *realistic floor*: the best QUANTIZED linear
   recipe (DC + top-8 |C_k| cosines as Sine sources p=0.25/0.75 with
   q8-snapped gains, bias-compensated; sines 1..31 via the additive
   warps, q12), rendered through the production CLI. **60/64 frames
   sit at or BELOW that floor** — the nonlinear carriers (Sinc/Cubed/
   Pinch/Wave Pkt) beat the best quantized linear recipe (07: 0.43×,
   00/01: 0.10× of the linear floor). There is nothing to win in the
   low band; replacing the mechanism there would only lose.
2. **Teeth (k ≥ 32, the spiky class) — a measured 2–12× ceiling.**
   No one of the 30 templates carries "a comb of N independent narrow
   peaks with free position/depth/width". A per-peak probe (below)
   wins on **48/48** spiky frames by 2–12×.

Replacing the whole paradigm (control lattice / splines — strong on
smooth material where we are already at the floor, structurally
incapable of 1–2-point teeth; wavelets / a learned basis — the same
narrow-peak bank, dearer on DSP and without morphing) is NOT
justified. The per-peak Gaussian is the sweet spot: universal for
teeth (probed), cheap on DSP (exp / parabola), morphable (position /
amplitude / width all interpolate). The fix is therefore not a new
method but ONE new primitive: a **Teeth source** (wire v4), with the
existing mechanism as its base.

### 24.2 The spike probe (upper bound) and the data-integrity correction

Probe model: target tips (§19 convention: local extrema, depth ≥ 0.15
vs the ±10 base, spacing ≥ 5, cap 24) + circular-Gaussian columns
(free position ±3 refine, σ grid, amplitude via a joint 48-dim LSQ
with the full linear span DC + cos 1..16 + sin 1..31 on the render
grid). This is the UPPER BOUND of any per-peak mechanism.

**Correction (data integrity).** An interim message in this
conversation reported «probe 0/48, the ceiling is reached» — that was
read from a TRUNCATED `<background-result>` block (it showed the
ascending tail of the 48-frame list, not the summary). Two clean
re-runs agree with each other and with the saved output
(`probe_clean.txt`): the probe wins **48/48** spiky frames. Numbers
must always be re-verified from the saved output file, never from a
truncated harness echo.

Top wins (fit → probe, relative % of target rms):

| frame | fit | probe | gain |
|---|---|---|---|
| 22 | 7.89% | 0.67% | 12× |
| 15 | 11.22% | 1.30% | 8.6× |
| 47 | 13.31% | 1.90% | 7× |
| 42 | 29.43% | 4.39% | 6.7× |
| 24 | 14.82% | 2.28% | 6.5× |
| 04 | 8.23% | 2.33% | 3.5× |
| 07 | 7.12% | 2.00% | 3.6× |
| **19** (the reported frame) | **14.94%** | **8.40%** | **1.8×** |

Frame 19 is the *hardest* of the class even for the upper bound:
78% of its residual power sits at sine k ≥ 32 (52% at k ≥ 48) — the
teeth are so narrow that even a free Gaussian bank only captures
~55% of the tooth energy. Every other spiky frame is 2× better off.

### 24.3 The `dft_rival` DC-bias bug (the Tier-0 fitter fix)

The 4 frames sitting ABOVE the realistic floor (06 1.53×, 03 1.39×,
05 1.18×, 20 1.16×) are all COSINE-COMB frames whose exact-LSQ rival
init was silently poisoned:

* The bias grid has NO zero (127.5 offset, q8): `0.0` snaps to
  **+0.003922**.
* `dft_rival_init` put the full DC into source 0's bias and
  `b: 0.0` into the rest — with 8 enabled sources the quantized row
  carried **(k−1)·0.003922 ≈ +0.027 of spurious DC**.
* The init therefore landed at ~6% instead of the 1.4% quantized
  floor on 06 — WORSE than the main fit — and the probe gate
  (`init must beat main, else return main`) KILLED the rival before
  its exact DFT structure was ever polished.

**Fix** (1 line + a capacity change, both in `dft_rival_init` /
`dft_rival`):

1. Pre-subtract `(n_active − 1) · zero_bias` from the DC carrier's
   bias before snapping, so the snapped total DC ≈ the true DC.
2. The rival is a structurally-different candidate — it deserves the
   FULL slot capacity, not the main skeleton's k (a 4-voice main
   skeleton that dropped 4 real cosines is exactly what the rival
   should catch: 06 at 4 slots = 1.97% vs 8 slots = 1.38%).
3. Greedy slot count: build the init for k = 0..=8 and keep the best
   QUANTIZED-rms one. Unconditional top-8 is wrong in the other
   direction — cosines below the gain grid's half-step (0.0039) snap
   to the wrong side of their grid cell and ADD error.

The corpus gate caught the trap: the first version (DC fix + blind
top-8) improved 6 frames but REGRESSED 35 (0.02467 → 0.02541).
Diagnosis — it was not a bad init at all: the DC-compensated rival
improved the mirror combo's candidate (3 voices) enough to trigger
the DESIGNED minimal-voices tie-break (§14): +0.00074 rms (≤ the
`max(1e-3, 0.25%·targetRms)` = 0.00162 budget) bought 4→3 voices.
The greedy-k version changed nothing on 35 (bit-identical) — the
"regression" stands as a §14-class trade (same category as frame 00's
k4→2), documented, not a bug. Greedy-k DID help 05 in the right
direction: same rms (0.017686), 7→3 voices.

**Corpus 64 (dcf2 vs f23): 57 identical / 6 improved / 1 trade /
0 violations.**

| frame | before | after | rel | voices |
|---|---|---|---|---|
| 06 | 0.01086 | **0.00747** | −31% | 4→8 |
| 03 | 0.02157 | 0.01774 | −18% | 8→7 |
| 05 | 0.01989 | 0.01769 | −11% | 6→3 |
| 04 | 0.04469 | 0.04316 | −3% | 7 |
| 30 | 0.03348 | 0.03298 | −1.5% | 7→8 |
| 20 | 0.05058 | 0.04994 | −1.3% | 1→4 |
| 35 | 0.02467 | 0.02541 | +3% (trade) | 4→3 |

06 now sits at 1.45% — the quantized floor for that frame is 1.38%
(hand-made grid-aligned recipe), i.e. within 5% of the mechanism
limit. All four above-floor frames are at or near the floor now.

### 24.4 The teeth probe, phase A (fitter-only diagnostic)

`WTEFIT_TEETH=1` adds a `teeth` field to `FitOutput` (additive
contract; `TeethProbeJson { ideal, real, peaks[] }`, default-empty on
old files and in the default (probe-off) service runs). Two numbers
per frame:

* `ideal` — the §24.2 upper bound, in Rust (48-dim span + free peaks,
  LSQ + 3 coordinate-refine passes).
* `real` — the DEVICE-REALISTIC estimate: the SHIPPED fit row + a
  top-16 peak bank under the quantizations a wire-v4 Teeth source
  would carry (position on the q8 phase grid, width on a 9-step
  σ grid 0.3..9, amplitude q12 [−1,1]); the fitter optimizes
  position/width ON those grids and the amplitudes come from the LSQ.
  For recipes whose out-warps are the additive (linear-in-v) ones,
  post-hoc peak addition is EXACTLY what the device would render;
  recipes with Bitcrush are mildly optimistic.

**Class results (48 spiky / 16 smooth of the corpus):**

| model | spiky | smooth |
|---|---|---|
| `ideal` | **48/48** win, median ratio 0.427 (min 0.074) | — |
| `real`  | **47/48** win, median ratio 0.754, range 0.602..1.092 | 14/16 win, max ratio 1.000 |

The device-realistic model improves **every spiky frame by 8–40%**
(median −25%) on top of the current best fit, and it never harms a
smooth frame (the quiet frames' tiny tips get near-zero amplitudes).
Spots: 07 −40% (7.1%→4.3%), 22 −34%, 04 −28% (8.2%→5.9%), 19 −21%
(14.9%→11.8%). The single loss (42, −9%): the narrowest teeth of the
corpus (narrow=18, w50 2–3 pts) with a Bitcrush-carrying base recipe —
the POC's frozen-base model is suboptimal there; the phase-B rival
optimizes the base AND the peaks jointly, and the best-of gate simply
drops the candidate if it does not win.

### 24.5 Decision: phase B = the wire-v4 "Teeth" source

The probe is the go/no-go: **GO.** Scope (full-stack pattern of
Stages 1/2):

* **Mechanism**: new source type **30** ("Teeth") — the 5-bit wire
  type field has room (30 of 32 used). N = **8 fixed slots** ×
  (position q8, width 3-bit index into the 9-step σ grid, amplitude
  q12 [−1,1]) = 24 params + the 5 standard source params. Fixed slot
  count with **amplitude = 0 ⇒ peak off** is the morph-stability
  constraint: teeth appear/disappear continuously, no pop.
* **Wire v4**: magic `57 54 04`; the C++ decoder rejects v3;
  self-describing catalog entry (param count/ranges) like Additive
  Ultra (v2). Pre-existing ≤29-type packets decode unchanged.
* **Rendering**: circular-Gaussian peaks summed in the source slot
  (C++: `osc_expf`-class cheap exp; JS mirror `Math.exp`; parity via
  the 3-way sweep like every other shape).
* **Fitter**: `teeth_rival` for spiky frames (the §23 descriptor gate):
  peaks initialized from `target_tips` (pos/σ), amplitudes from the
  LSQ against the residual, coordinate refinement on the wire grids,
  then CMA-ES over the extended VarSpace; best-of {main, rival}.
* **UI**: a `SourceEdit` card for the Teeth type (N×3 param rows,
  compact); the «сид» badge picks the wire bytes up automatically.
* **Expected** (honest, device-quantized — the `real` column): spiky
  class median −25% relative error; 19: 14.9% → ~11–12%; 04: 8.2% →
  ~6%. The remaining gap to the `ideal` upper bound is quantization
  + the 8-peak cap + the frozen-base model — phase B's joint
  optimization recovers part of it.

Not done: the q12-gain idea (gain grid q8→q12 would help the quiet
frames 03/05/30) — subsumed: it needs a wire bump anyway, and v4 is
now spent on the higher-leverage Teeth source.

### 24.6 Gates (this package)

* cargo test 17/17 (the new `run_sync ≡ run` regression test still
  passes; no CMA changes).
* **Corpus 64 (dcf2 vs f23)**: 57 identical / 6 improved / 1 trade
  (35, the §14-class min-voices trade, documented) / **0
  violations**.
* **Greedy-k inertness** (dcf2 vs the blind-top-8 dcf): 63
  bit-identical / 1 change (05: identical rms, 7→3 voices — an
  improvement under the min-voices rule).
* **Probe inertness** (teeth64 vs dcf2 with `WTEFIT_TEETH=1` on):
  **64/64 bit-identical** — the probe is diagnostic-only, never
  touches the fit or its metrics.
* **T-invariance**: 03/04/05/06/20/30/35/00/19 — T=1 ≡ T=4
  bit-identical (9/9; the greedy-k loop is sequential, the probe is
  after all parallel stages).
* No wire/renderer/TS changes in this package (fitter-only) —
  ARM unit, drone-chain wasm, wte-wire, sweep, three-way formally
  untouched; UI unchanged (the `.fit.json` validator is
  additive-tolerant — `teeth` passes through).
* Server restarted onto the new binary (:8001); headless smoke: fit
  ≡ corpus CLI on 06 (rms + config bit-identical), `teeth` field
  default-empty in the service response, 0 console errors.

## 25. Wire v4 — the "Teeth" source: the per-peak Gaussian bank lands (full-stack, 2026-12-04)

User trigger: «начинай сразу phase b» — the §24 POC had justified a
per-peak device mechanism (spike probe 48/48 win, 2–12× headroom on the
spiky class; device-realistic N=8 frozen-base POC: 47/48 win, median
ratio 0.862); Phase B builds it for real.

### 25.1 The mechanism

A new source **type 30 "Teeth"**: a bank of **N = 8 fixed peak slots**,
each `(pos, width, amp)`:

* **pos** — q8 phase [0,1); the peak center is the grid point
  `round(pos·(points−1))`.
* **width** — σ in render-grid points, a **3-bit index into the 9-step
  device grid** `0.3 / 0.5 / 0.75 / 1.0 / 1.5 / 2.2 / 3.5 / 5.6 / 9.0`
  (first grid value ≥ σ; catalog default idx 3 = σ 1.0).
* **amp** — q12 [−1,1]. **amp = 0 is a first-class OFF state** (peak
  absent) — appearance/disappearance morphs without slot reassignment.

Row = `Σ_j amp_j · exp(−0.5·(d_j/σ_j)²)`, `d_j` = the circular point
distance to the peak center, then the standard source tail (× gain +
bias, per-source warps, combine, modifiers, output warps, clip). The
bank is deliberately LINEAR in the amps: the 8 peaks are 8 basis
functions the fitter can LSQ-fit (and the C++/JS/Rust renders all agree
to ~1e-16 — the Gaussian is `Math.exp` / `wte_exp_neg_pos` / `std exp`).

### 25.2 Wire v4

* Magic `57 54 04`, version byte 4; the C++ decoder rejects v3 (and the
  TS/Python encoders emit v4). `WTE_WIRE_COMPACT_MAX` stays 20480 (the
  worst-case single wave — 8 peaks all non-default — adds ≤ 24 mask
  bits + 24×13 value bits ≈ 0.4 KB raw, still deflate-small).
* Per type-30 source, AFTER the standard 5+4×8 source bits: a
  **24-bit non-default mask** (peak-major, field pos→width→amp) then the
  non-default values ascending (pos 8-bit / width 3-bit / amp 12-bit).
  Default = (pos 0.0, width idx 3, amp 0.0). Classic shapes carry **no
  extra bits** — verified: the GUL fixture (16 waves, no Teeth) is
  byte-identical to v3 except the two magic/version bytes (230 B, wte-
  wire A).
* **Default-omission semantics** (the wire's standing rule, Key Learning
  #7) sharpened for the OFF state: a peak param whose quantized value
  equals its default's q decodes to the EXACT default — for amp that is
  **0.0, not dequant(2048) = +4.9e-4**. An off peak must contribute
  exactly 0.0 in every renderer, or the morph leaks. Mirrored 1:1 in
  C++ (`wte_teeth_dequant`), TS (`wte_compress.ts`), Rust (`snapped()`),
  and the two JS snap mirrors (`jsrender.mjs` / `mirror.mjs` — the same
  default-omission snap, so Rust.quantized ≡ JS.snapped bit-exactly).

Self-describing catalog pattern (the Additive Ultra precedent): no wire
version semantics change beyond the magic — pre-v4 docs of classic
shapes decode byte-identically.

### 25.3 Full-stack sites

* C++: `osc_wte_doc.h` (WTE_SOURCE_COUNT 31, `WTE_SOURCE_TEETH`, the grid
  + default, `WTESourceDoc.teeth[24]`), `osc_wte_wire.h` (v4 magic both
  sides, teeth block enc/dec, disabled-slot zeroing), `osc_wte_render.h`
  (the Teeth branch — libm-free, `wte_exp_neg_pos`).
* TS: `types.ts` (Source 'Teeth', `TEETH_SIG_GRID`, `TeethPeak`,
  `defaultTeeth`), `render.ts` (the GOLDEN branch — f64 `Math.exp`,
  `SOURCE_FNS` is now `Record<Exclude<SourceType,'Teeth'>>`),
  `wte_compress.ts` (VERSION 4, the teeth block in `writeWaveBits`),
  both stores (`setTeethPeak`, `setSourceType` re-creates the bank),
  `SourceEdit.svelte` (the Teeth card: 8 rows × pos-slider · σ-select ·
  amp-slider · off-badge; the render-inert Harmonic/Phase sliders are
  hidden for Teeth), `ImportWave.svelte` (the `.fit.json` validator
  accepts the 8-peak bank).
* Harness/tests: `make_packet.py` (catalog + teeth enc/deq + **the v4
  header** — the stale-v3-header trap would have rejected every sweep
  packet), `sweep.py` (c.6 ×6 Teeth recipes), `three_way.py` (v4 + teeth),
  `mirror-test/` (bundle + 5 TEETH configs), `wte-wire.test.ts` (GUL
  re-capture + B.11).
* Rust fitter: `types.rs` (`teeth: Option<Vec<TeethPeak>>` in the
  contract), `mech.rs` (`RSource.teeth[24]`, `teeth_value`, the 3 render
  call sites, `snapped()` default-omission), `fit.rs` (the §25.4 rival +
  the VarSpace/corner-walk extensions).

### 25.4 The fitter: `teeth_rival` (spiky-gated, best-of, never regresses)

Pipeline step 5e in `fit_tail` (after the main CMA polish), gated on the
§23 spiky flag (`WTEFIT_TEETHRIVAL=0` off, `=1` force on smooth frames):

1. **Init** — the main cfg's render is the frozen base; the residual
   (target − base) gets a bank from the top-8 target tips (the §23
   `target_tips`, depth-desc): pos = tip → q8 phase, σ = w50/1.177 →
   nearest grid value, amps = joint LSQ over the 8 peak columns (re-
   balanced by 3 sweeps of `teeth_refine_peak`: pos ±{1,2,3} + the full
   σ grid, the whole bank re-solved at every candidate).
2. **The candidate** = main sources + the Teeth voice (or the weakest
   source replaced, when the main already fills all 8 slots) — packed,
   rendered through the FULL device path (combine → warps → clip).
3. **CMA-ES polish** over the candidate's extended space (all sources +
   warps + the 24 peak fields; `WTEFIT_TEETHRIVAL_EVALS` default 500,
   plateau stop). The objective renders the snapped cfg through
   `render` = the device model, so it optimizes what the device
   actually plays.
4. **Best-of plain rms** against the main — a losing candidate is
   discarded. The §19 corner walk (which now ALSO steps the teeth
   fields: pos = one q8 step, amp = one q12 step, width = one adjacent
   σ-grid step) polishes the winner's tips afterwards.

**VarSpace extensions** (bit-inert on non-Teeth cfgs): `Var::Teeth
{slot, j}` × 24 per Teeth source; h/p are SKIPPED for a Teeth source
(render-inert — the space stays lean); `norm_cfg` mirrors the order.

### 25.5 What the POC forecast missed — and two traps

* **The POC `real` column over-predicted.** It evaluated the bank
  LINEARLY ON TOP OF THE FROZEN BASE (`base_row + Σ amps·cols`), i.e.
  post-warp and unclipped. The real device path applies the main
  recipe's additive output-warp stack to `(base + bank)` — a 32-term
  series MODULATES the bank — and clips the tips. Net: on frames where
  the main's cancellation balance already spends the full 8-voice +
  additive budget, a small-amplitude bank (±0.02…0.11) often nets
  NEGATIVE in true rms. The rival's best-of makes the downside zero;
  the upside lands where the residual really is inexpressible high-band
  energy. POC median 0.862 → realized median over all 64 = 1.000
  (bit-identical) with 22 winners at 0.811…0.998. The POC star frames
  15/19/22/47 ended up BIT-IDENTICAL (the rival ran, measured, and
  honestly lost — e.g. 22: rival init 0.0606 vs main 0.0487 in the
  natural combo).
* **CMA-ES at the production σ0 = 0.15 does nothing on these frames**
  (measured on 04: 4×425 evals, best = the init, runs wander to
  0.55…0.60 — the §19.4 cancellation balance again: any single-param
  jump is catastrophic in plain rms). Kept anyway (it is near-free and
  can jump basins where the walk can't); the RIDGE-FOLLOWING on the
  winner is the corner walk's job — which is why the walk gained teeth
  stepping.
* **Stage-probe gotcha (diagnostics only)**: `stage_rms_probe` inside
  `fit_tail` prints TRANSFORMED-space rms for the mirror/invert combos
  (it renders the pre-modifier cfg against the transformed target).
  Those numbers do NOT transfer to natural space once the modifiers are
  applied — the invert modifier does not commute with the nonlinear
  warp stack (§21.2, documented). The inter-combo selection has always
  used the true natural-space metrics; the probe just looked like a
  free 0.033 on 22. Read combo probes only on the natural combo.

### 25.6 Corpus 64 (T=4, NPROC=2) vs the pre-Phase-B `dcf2` baseline

* **22 improved / 42 bit-identical / 0 trade / 0 violations** (best-of
  guarantee held). Mean rmsErr 0.078588 → 0.076551 (−2.6%).
* Winners (22 frames, all carrying a Teeth source now): 20 −18.9%,
  08 −17.9%, 10 −17.0%, 57 −11.2%, 07 −9.1%, 61 −8.2%, 18 −8.1%,
  09 −6.7%, 50 −6.4%, 04 −5.4% (the §19/§20 case study: 0.0432→0.0408,
  all 8 peaks live at ±0.02…0.11 — the high-band glue between the
  additive comb's 32 partials), … down to 62 −0.75%. Median winner
  −5.4%, mean −6.6%.
* The 42 identical frames include every smooth frame (the spiky gate
  keeps the rival off) and the spiky frames where the rival lost —
  bit-for-bit, no metric drift.
* Timing: corpus total 193 s (T=4, NPROC=2) — the rival adds ≈0.3–1 s
  per spiky frame (the CMA polish is parallel over the 4 combos).

### 25.7 Gates

* **cargo 17/17** (lib unit tests).
* **Mirror test** (Rust fitter render vs JS golden): TEETH group
  (single / multi / wrap / 8-full / mixed) unq 5.6e-17, quant
  1.1e-16; overall 1.7e-14. Rust.quantized ≡ JS.snapped = 0.0 exactly
  on the teeth fixtures (the default-omission snap in both JS mirrors).
* **wte-wire (JS-only per user — rendering check, not quantization
  round-trip)**: A. GUL fixture 230 B, only `57 54 03 03` → `57 54 04
  04` moved (body byte-identical → classic shapes unaffected); B.11
  teeth golden render vs an independent spec reference — all 5 cases
  max|Δ| = 0.0 (incl. the all-off bank EXACTLY = bias at every point,
  the off-peak fast path). The C++ harness round-trip (B.1…B.10) is
  unchanged code-wise and skipped for this package; the C++ decoder +
  renderer were verified by a standalone compile/round-trip render at
  the start of the package.
* **svelte-check 0 err / 3 warn** (pre-existing).
* **T-invariance**: 04/07/11/20/22/60 — T=1 ≡ T=4 bit-identical (6/6).
* **C++ compile gates**: ARM unit (Docker) links `drone_osc.elf`;
  drone-chain `make wasm` builds + syncs the glue.
* Server restarted onto the new binary (:8001, /health ok, 4 threads).
* **Headless smoke (Chrome, rebuilt sim) — ALL GREEN**:
  * `.fit.json` drop (04, carries the Teeth source): loaded, no error, 8
    voice cards incl. **1 Teeth card with 8 peak rows** (σ-select values
    1/3.5/9/1/1/1/1/1.5 = the fitted widths), 0 off-rows (all 8 peaks
    live), badges `rel 7.5%` / `шипы 16(узких 8)· spiky` / `механизм
    ограничен: 74%` / `пол 7.4%` / `сид 145 B`; type-switch Sine→Teeth
    initializes the bank (8 rows rendered), switch-back removes them;
    amp-slider to 0 dims the row (`.teeth-row--off`) + `off` badge. 0
    console errors.
  * **LIVE fit path**: dropped 04.wav → Fit (native service, 8.5 s wall)
    → **rms 0.04084910078854594 BIT-IDENTICAL to the corpus CLI output**,
    1 Teeth source in 8 voices, all badges + the Teeth card rendered, 0
    console errors.

### 25.8 Smoke-test trap: the synthetic `change` event must BUBBLE

The first smoke version dispatched `new Event('change')` (the default
`bubbles:false`) and the type-switch "did nothing" — 3 hours of
diagnosis (store-direct probe, compiled-runtime walk) before the cause
surfaced. Svelte 5 does NOT `addEventListener` per element: handlers are
stored in a per-element symbol map and invoked by a DELEGATED walker on
`window`+`document` (bubble phase). A non-bubbling event never reaches
the walker → the handler silently never runs. Per the HTML spec a REAL
select change DOES bubble ("Fire an event named change at element, with
the bubbles attribute initialized to **true**"), so real user interaction
always works and only the synthetic event was wrong. Fix:
`new Event('change', { bubbles: true })`. (A Svelte-5 smoke test that
drives a `<select>` or `<input type=checkbox>` without `bubbles` is a
no-op by construction.)

* Note: `window.__importWave.store` (the local recipe store) was added to
  the debug hook to make the store-direct probe possible; it is
  test-only and harmless in production.

## 26. Speed package: CMA restarts out, rival budget halved, off-peak walk skip (2026-12-04)

### 26.1 The complaint, and what the slowdown actually was

User: after Phase B the spiky frames fit much better, but the overall fit
speed dropped. Measured (solo, warm, T=4, no contention — the only honest
ruler; the first corpus comparison was thrown out because it ran while a
Docker build was on the same machine, inflating deltas to +3–4 s/frame):

- **Quiet frames: unchanged** (00: 1.91 → 1.93 s).
- **Spiky frames: +0.15…+0.8 s** (07 +0.26, 19 +0.15, 24 +0.80).
- Per-phase attribution on frame 24 (CPU, new vs base `02a475c9`): the
  Phase-B additions are the corner walk over the teeth vars (0 → 455 ms —
  the teeth winner newly fires the §19 gate) and the teeth_rival
  init+refine+CMA (≈180 ms); the giants (`rank` 6.8 s, `cmaes_main` 7.4 s
  CPU) are identical to the base — pre-existing, not a regression.

So "the overall slowdown" = the spiky-only machinery (§23 spike-CMA +
corner walk, Phase-B rival + teeth-corner-walk) stacked on exactly the
frames the user was testing.

### 26.2 Levers — all corpus-gated (64-frame Roikat_6042, T=4, NPROC=2)

1. **CMA restarts out of the default** — `WTEFIT_CMA_EVALS` default
   1000 → **500**. With total = 500 the main keeps its floor
   (`max(0.4·total, 500) = 500`, unchanged) and the restart budget is 0,
   so `per = 0` fails the `per > 50` gate and the whole restart fan is
   skipped. The plateau stop (25 gen / tol 1e-6) converges every main CMA
   on the corpus in ~500–800 evals, and the restarts **never changed the
   corpus winner in three generations of the corpus** (pre-§23 — §22,
   post-§23, post-Phase-B): gate = 64/64 STRICT bit-identical to the
   teethv4 baseline. Wall: the `cmaes_restart` bucket (up to 3.2 s CPU on
   frame 24) is gone.
2. **`WTEFIT_TEETHRIVAL_EVALS` 500 → 250** — the rival's CMA plateaus
   below 250 evals on the entire corpus: 64/64 bit-identical (the `tr250`
   run, which also corpus-verified the skip below).
3. **Off-peak corner-walk skip** (the §25.9 code): for a peak whose amp
   snaps to EXACTLY 0.0 (the wire default-omission, `q12_param(amp,−1,1)
   == q12_param(0,−1,1)` — the same test `snapped()` uses), the pos/width
   probes render a bit-identical row (0·exp = 0.0, the fast path), can
   never beat the incumbent (strict `<`), and are skipped without
   rendering. The `probes` diag counter keeps the legacy semantics
   (counts in-range candidates regardless of the skip). On the current
   corpus it saves nothing — all 22 teeth winners finish with 8 LIVE
   peaks (the walk ignites the off ones) — pure insurance for
   off-peak-heavy recipes.
4. **T=8 re-verified and rejected**: 8 frames × 2 reps = 35.85 s (T=4)
   vs 38.82 s (T=8) = **+8.3%**. Even with the nproc-token pool (§22) the
   CMA population fans and cross-phase syncs lose on this machine. T=4
   ships.
5. **`WTEFIT_SPIKECMA_EVALS` 1500 → 500**: 64/64 bit-identical, but saves
   zero wall (the plateau ends before 500) — left unchanged; the knob
   stays for tuning.

### 26.3 Result

Final corpus (new defaults, no env): **64/64 bit-identical to teethv4**
(metrics + config). Solo wall, best of 2, warm:

| frame | base (§23) | teethv4 | **final** |
|-------|-----------|---------|-----------|
| 00    | 1.87 s    | 1.85 s  | **1.83 s**|
| 04    | 5.81 s    | 5.03 s  | **4.16 s**|
| 07    | 5.89 s    | 6.08 s  | **5.47 s**|
| 19    | 3.88 s    | 4.10 s  | **3.62 s**|
| 24    | 5.48 s    | 6.11 s  | **5.44 s**|

- vs teethv4: sum 23.17 → 20.52 s (−11%) — every spiky frame reclaims its
  Phase-B regression.
- vs the pre-improvement base: 23.35 → 20.52 s (−12%) — the final
  configuration is **faster than the baseline Phase B replaced**, while
  carrying its quality.

Service smoke: restarted onto the final binary (:8001); 04.wav over HTTP
= 5.8 s (includes the one-time rank-cache warm on the first request after
restart) and 07.wav warm = 5.7 s — **metrics bit-identical** to the
corpus CLI in both (only `name`/`source` differ, the documented service
behavior). UI Fit hint updated: ≈2–6 s (quiet ~2 s, spiky 8-voice up to
~6 s).

### 26.4 What remains, honestly

The spiky-over-quiet premium is now mostly the §23 sharp-teeth machinery
(spike-CMA ~0.2 s + corner walk ~0.2–0.4 s) plus the teeth rival
(~0.1–0.2 s) — the price of the quality the user accepted. The giants
(`rank`, `cmaes_main`) are untouched since the committed state; the next
real lever there would be a corpus-gated search change (rescan φ-screen
§21.3) with the usual sharp-teeth risk.

## 27. Seed compression: ε-prune, the template verdict, and wire v5 entropy coding (2026-12-04)

Goal: store as many fitted wavetables as possible in the OSC unit's 48 KB
firmware budget («за каждый байт стоит бороться»). Per table = one 16-wave
«сид»: 16 fits packed into the DEVICE wire document. Two independent levers:
make the RECIPES smaller (fitter) and make the PACKING tighter (wire format).

### 27.1 Levers tried, in order

1. **ε-prune** (fitter-only) — shipped.
2. **Template mode** (shared mechanism across the 16 waves) — measured DEAD.
3. **Field coding** (entropy-code the bitstream) — prototype measured
   −14–15% on real tables → became wire v5, full-stack.

### 27.2 size_prune (shipped, fitter-only)

`fit.rs`: after the main pipeline, a greedy fixpoint on the SNAPPED cfg
removes parameters whose removal changes the row by ≤ ε in L∞, lowest-delta
first, fixed scan order, strict `<` on ties, no RNG (deterministic; T-
invariant). Shipped default is the RELATIVE budget
`ε = max(WTEFIT_SIZEPRUNE_ABS=1e-3, WTEFIT_SIZEPRUNE_REL=5e-3·targetRms)` —
an absolute signal budget (a fraction of the tiny current rmsErr would be a
fraction of a fraction; the absolute form survived the corpus gate, the
fraction-of-rmsErr form did not). `WTEFIT_SIZEPRUNE=0` → bit-identical to
pre-§27. Contract: additive `MetricsJson.sizePruned` (number of params
pruned, `#[serde(default)]`).

Corpus gate (64, T=4, NPROC=2 vs the pre-prune run): mean rel +0.015 pp,
worst +0.328 pp, 7 improved / 34 same / 23 worse (all within the ε budget) —
accepted. The pruned recipes are strictly smaller in wire bytes; the quality
cost is below the fit's own plateau tolerance.

### 27.3 Template mode — killed by data

Hypothesis: the 16 waves of a table share a mechanism (same source types /
harmonic layout), so fit wave i against an ANCHOR layout (mean recipe) with
only per-wave scalars free. `wtefit-template` bin: `wtefit-template
<anchor.fit.json> [--opt <dir>] -- <frame.wav>...` writes FitOutput-shaped
`<frame>.template.json`.

Measured on the first table (anchor = the mean-recipe fit) AND on the 6042
corpus (anchor = frame 0): **mean rel +73.32 pp** (anchor-fit vs free-fit),
16/16 table waves worse, 63/64 corpus frames worse, and the fitted layouts
came back **distinct in 16/16 (table) and 63/64 (corpus)** of the cases —
the mechanism does not share. The wavetable's 16 frames are 16 genuinely
different mechanisms (that is the point of a wavetable). Template mode is a
measured dead end; the bin stays as a diagnostic.

### 27.4 Field-coding prototype → wire v5

The v4 seed bitstream is dominated by near-constant fields: source types
(repeat over 16 waves), warp types, warp-param values near catalog defaults,
teeth masks that are mostly zero. Prototype (TS-only, offline) measured:
- byte compressors (deflate/lzma over the v4 bytes) — at the Shannon limit,
  nothing to win (the v4 stream is already raw-deflated once);
- inter-wave deltas — no win (waves are too different, §27.3);
- **field-level entropy coding: −14–15% on real tables** → wire v5.

### 27.5 Wire v5 spec (full-stack: C++ / TS / Python×2 / Rust-consumed)

Magic `57 54 05`, version 5; the C++ decoder REJECTS v4. Header is the
same 11 bytes (magic 3 | version 1 | flags 1 | crc32 4 LE over the COMPACT
stream | raw_len 2 LE). The compact stream:

1. **Huffman code-LENGTH tables**: 31 source symbols × 4 bits + 16 warp
   symbols × 4 bits = 188 bits (0 = absent). The canonical CODES are rebuilt
   identically on both sides from the lengths (the DEFLATE construct —
   RFC 1951 §3.2.2), so only the lengths travel.
2. Per wave: `combine(3) | invert(1) | mirror(1) | source_count(4)`.
3. Per source: `HUFF(srcType) | harmonic(8) | phase(8) | gain(8) | bias(8)`,
   then for type 30 (Teeth) the teeth block, then `psr_count(3)` + per-source
   WARPs, and finally `out_count(4)` + output WARPs.
4. **WARP** = `HUFF(type) | enabled(1) | SPARSE-MASK | Δ-VALUES`.
   SPARSE-MASK: `flag(1)`; flag=1 → `k(4)` + k × 4-bit set-bit indices
   (encoder uses sparse iff k ≤ 3); flag=0 → raw 16-bit mask.
   Δ-VALUES (per set param, ascending): `D = q − qdef ≠ 0`, coded
   `01|sign(1)|mag(5)` (|D| ≤ 31), `10|sign(1)|mag(7)` (≤ 127), `11|raw(12)`.
   (qdef = the param's catalog default quantized in its [lo,hi) range;
   D = 0 is exactly the mask-omitted case → decodes to the EXACT default.)
5. **Teeth block** = SPARSE-MASK (flag=1 → `k(5)` + k × 5-bit indices, else
   raw 24) then per set param (peak-major pos/width/amp): `pos raw 8`,
   `width raw 4` (v5 — §27.8), `amp Δ-coded` (qdef = q12(0.0) = 2048; an
   omitted amp decodes to EXACTLY 0.0 — the Phase B «or the morph leaks»
   semantics, mirrored 1:1 in every decoder).

`WTE_WIRE_COMPACT_MAX` stays 20480. Classic (non-Teeth) documents are
smaller or equal in every measured case; the GUL classic fixture shrank
230 → 229 B (v4 → v5, outer-deflate win, §27.6).

### 27.6 Hybrid outer deflate

The coded stream is already near the document's entropy, so a second
deflate pass usually adds overhead — except on zero-heavy documents where
the Huffman tables + run of empty waves compress further. Measured:
GUL raw v5 = 301 B vs deflated = **229 B** (deflate wins); fit tables raw
wins (deflate adds ~+5 B). Decision: **hybrid** — the TS encoder picks the
SMALLER of raw vs pako raw-deflate (level 9, windowBits −15) per document
and sets flags bit0. The C++/Python encoders ALWAYS emit raw (no deflate
compressor on the device side — miniz tinfl is inflate-only), so device-
produced packets are always flags=0; the decoder handles both via the flag.
CRC and raw_len always describe the COMPACT stream (post-inflate), so the
integrity check is format-independent.

### 27.7 Canonical Huffman — and the bug the cross-check caught

Code assignment: `next_code[1] = 0; next_code[len+1] = (first_code[len] +
count[len]) << 1`, symbols in index order within a length; the length
builder's merge tie-break is (frequency asc, creation-order asc) so the
same multiset of frequencies yields the same tree on every implementation.
The first attempt used a wrong `next_code` recurrence — the TS↔C++
cross-check (compact byte-identity via `wte_harness --reencode`) caught it
on the first 5-document run; after the fix all 5 documents byte-identical.
Lesson: with three implementations of a bit format, a byte-identity cross-
check is the only real spec — keep it in the tree (`v5_cross.mjs`,
`v5_py_cross.mjs`).

### 27.8 Teeth width 3 → 4 bits: the silent truncation bug

v4 wrote the teeth WIDTH (the index into the 9-entry σ grid 0.3…9.0) in
**3 bits**. `put(8, 3)` truncates: idx 8 (σ = 9.0) → `000` = idx 0 (σ = 0.3)
— a 30× narrower peak. All four encoders (C++/TS/Python×2) truncated
identically, both decoders read back the truncated value, and the fitter
actually USES idx 8 (frame 04's widest peak) — so every byte-identity check
passed while the device rendered a corrupted peak.

Found by three_way triage: 04.json FAILED at 3.386e-2 (far beyond LUT
noise). The C++-decoded doc showed peak-2 width = 0.3 while the config said
9.0 — yet the re-encode was byte-identical. A bit-level walk of the stream
(independent Python reader + direct C++ decode probe) showed the stream
itself contained `000`: the corruption happened in the ENCODERS, not the
decoder. Fix (v5, before ship — the format is free to change): width field
**4 bits** in all four implementations; the C++ decoder clamps the index to
< 9 for corrupt-data robustness. After the fix: 04 3.386e-2 → 6.6e-5,
07 2.992e-2 → 1.1e-4 (three_way), corpus re-encoded, all cross-checks back
to byte-identity. (The fitter and JS golden always kept the full 9-entry
grid — only the wire truncated; that asymmetry is exactly what made the
bug visible to a 3-way parity gate and invisible to every byte check.)

### 27.9 Default-omission semantics and the JS wire-snap model gap

Wire semantics (Key Learning #7): a param whose q12 equals its catalog
default's q12 is OMITTED and decodes to the EXACT default — not
dequant(qdef). For the [−1,1] additive amplitudes the default 0.0 sits at
qdef = 2048 whose dequant is +1/4095 ≈ 2.44e-4: an omitted amp decodes to
exactly 0.0, while a naive dequant gives 2.44e-4.

The C++ decoder and the Python dq (sweep golden) implement this; the
jsrender.mjs **'wire' snap did not** (it dequantized qdef → 2.44e-4). That
model gap, not any C++ bug, produced the remaining three_way FAILs:
`fm` 5.65e-3 (the FM Ratio default q → ΔRatio 2.44e-4 amplified by the FM
gain Index·TAU·TAU ≈ 23×), `add16` 8.8e-4 / `add32` 7.1e-4 (additive amps
on the default grid, amplified by Mix), `04` 1.05e-3 (three Ultra amps of
2.44e-4). Fix: the 'wire' snap now applies the omission semantics
(`snapNum(..., wire=true)` → returns the exact catalog default when
q == qdef). The **fitter** snap (Rust, and the 'fitter' JS snap) DELIBERATELY
does NOT apply them — the documented 1-q12-step self-consistency detail
(≤ ~8e-3, Key Learnings/known limitations); changing it would move every
fit and is not part of this package.

### 27.10 three_way.py gate restructure

With the wire snap device-faithful, the comparisons split cleanly:

- **parity gate** = C++ vs JS(wire): both sides now model the device →
  ≤ `TOL_CPP = 5e-4`, OR ≤ the recipe's documented residual cap.
- **mirror gate** = Rust vs JS(fitter-snap): bit-tight (< 1e-9) — both are
  the fitter's own model.
- **informational** = C++ vs {Rust, JS(fitter-snap)}: bounds the fitter's
  device model (the documented 1-q12 detail amplified by warp gains — up to
  5.65e-3 on `fm`); a C++ formula bug still shows in the parity row.

`recipe_caps` mirrors `sweep.py::recipe_caps` (FM LUT-amplified
THRESH + Index·TAU·LUT_ERR; Exponent p>1 THRESH + p·LUT_ERR; Waveshape-Tahn
3e-2; 'Bit Crush' source 2⁻³ + THRESH) plus one GENERALIZATION: the
Bitcrush warp level-straddle cap `2^(1−bits) + THRESH` applies to ANY bit
count. sweep.py restricts it to bits ≤ 4.5 only because its recipe set never
straddled a bin boundary at higher bit counts; the class is
bit-count-independent — corpus frame 11 (Bits=8) demonstrates it: the
whole diff is exactly one bin (2⁻⁷ = 7.8125e-3) at one point (the f32
pre-crush value and the f64 pre-crush value land in adjacent bins).

Result: 17 recipes = **16 PASS + 1 RESIDUAL** (11.json, Bitcrush bits=8,
measured 7.812e-3 ≤ cap 8.312e-3). Parity row is at LUT level everywhere
(≤ 1.69e-4 on the corpus fits).

### 27.11 Gates (all green)

- **Cross-checks** (compact byte-identity TS ↔ C++ `--reencode` ↔ Python):
  GUL 229 B (deflate=1), first-table 2013 B (raw), corpus-64 first-16
  1112 B compact / 1123 B packet (raw), all-empty 17 B, edge-mix 79 B —
  5/5 docs; Python mirror 4/4 (290 / 2002 / 1112 / 113 B, incl. a
  handcrafted rich-single doc exercising multi-length Huffman in both
  symbol sets, sparse k=0..3 + raw masks, all three Δ classes, teeth
  sparse + off-peaks, a disabled warp, enums).
- **Sweep 441 = 434 PASS / 7 RESIDUAL / 0 FAIL** (`sweep_results_v5w.txt`;
  the 7 = c2_FM_1/2 LUT-amplified, c2_Waveshape_0/1 + c4_stairs_tahn +
  c4_wavefold_bitcrush4_tahn Tahn/do-not-fix, c2_Exponent_3 LUT-amplified —
  the same documented caps as every previous green run).
- **wte-wire ALL PASS**: A GUL fixture re-captured at **229 B**
  (`5754050501b40254ae…`); B.12a–d v5 compact byte-identity (290 / 95 / 84 /
  50 B); B.11a–e teeth bit-exact (σ-grid round-trips, off-peak = exactly 0.0,
  incl. 4-bit width); all B.x render round-trips.
- **three_way**: 17 = 16 PASS + 1 RESIDUAL (§27.10).
- **Compile**: ARM unit (Docker) clean; drone-chain `make wasm` clean
  (the audio bundle now carries the v5 decoder).
- **svelte-check**: 0 errors / 3 pre-existing warnings.
- **Seed re-encode**: Prisma id=1 ("29 Vocal-ish 20") refreshed to the
  current pipeline (rel-ε + sizePrune re-fits, 16 waves) and re-packed in
  v5: **2013 B** (was 2206 B in v4, −9%); per-wave 134–188 B; mean rel
  31.81% / worst 37.65% (unchanged vs the v4 row).
- **Headless smoke (Chrome, rebuilt sim)** — 15/15: audio bundle ready
  (v5 decoder in the worklet), GUL boot → debounced setWteDocument with no
  [wte] warnings, Wavetable tab canvas, .fit.json drop → «сид 134 B»
  (4-bit width) + rel 7.5% + «шипы 16(узких 8)· spiky» + ceiling + floor
  badges + 1 Teeth voice in the local recipe, **live Fit via :8001 in 3.7 s
  → rmsErr 0.040926151238298784 bit-identical to the corpus CLI**, k=8,
  0 console errors / exceptions.

### 27.12 Budget outlook

First table (v4 2206 B → **v5 2013 B**); 6042 corpus first-16 (v4 1434 B →
**1123 B**, −21%). OSC 48 KB, `.bin` 26,968 B → ~21 KB free; the v5 decoder
is a one-time ~3–5 KB. With v5+rel-ε+sizePrune: **~9–11 tables** fit in the
OSC budget (vs ~8 on v4). The 100-table batch runs LAST with this exact
fitter + encoder (DB keeps the JSON recipes, so re-encoding after any future
wire change is seconds, not re-fits).

Known limitations carried into v5: the Rust fitter snap still lacks the
default-omission semantics (documented ≤ ~8e-3 detail — §27.9); three_way
reports C++-vs-fitter-snap as informational for exactly that reason.
