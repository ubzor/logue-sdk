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

De-facto CMA-ES: budget 6,000 evals (fast) / 80,000 (precise) incl. restarts
(3–5 restarts when rms > 0.05). Wall ≈ 18–25 s fast, ≈ 89 s precise — the CMA-ES
stage dominates both.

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
