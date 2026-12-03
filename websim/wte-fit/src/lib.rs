//! wte-fit — parametric WTE wavetable fitter.
//!
//! One .wav (a single waveform period, typically 512 PCM16 samples) in, a
//! `WaveConfig` recipe (the exact JSON shape of
//! `websim/app/src/lib/editor/types.ts`) out — the recipe that renders the
//! waveform with maximum fidelity through the wavetable-editor mechanism
//! (30 source shapes, 6 combine methods, 14 warps), with every parameter
//! snapped to the wire quantization grids (8-bit source params, 12-bit warp
//! params).
//!
//! Modules:
//!   * `types`     — data model + catalogs + quantization (mirror types.ts)
//!   * `mech`      — the renderer (mirror render.ts) + metrics
//!   * `wav`       — RIFF/WAVE parser (mirror wavimport.cc)
//!   * `resample`  — 512→256 decimation (windowed-sinc FIR)
//!   * `fit`       — the fit pipeline (greedy skeleton, combine, warps, CMA-ES)
//!   * `cmaes`     — the CMA-ES optimizer (sequential + threaded population)
//!
//! Public entry points:
//!   * [`fit::fit_bytes`] — the fitter (shared by the CLI and the HTTP
//!     sidecar; the browser is an HTTP client of the sidecar — the old
//!     wasm32 target was retired 2026-12-03, REPORT §17)
//!   * [`mech::render`] / [`mech::RenderCfg::from_wave`] — the render utility
//!     used by the CLI `--render` mirror-test mode

pub mod cmaes;
pub mod fit;
pub mod mech;
pub mod resample;
pub mod types;
pub mod wav;
