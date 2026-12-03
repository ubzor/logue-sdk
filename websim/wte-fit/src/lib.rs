//! wte-fit — parametric WTE wavetable fitter.
//!
//! One .wav (a single waveform period, typically 512 PCM16 samples) in, a
//! `WaveConfig` recipe (the exact JSON shape of
//! `websim/app/src/lib/editor/types.ts`) out — the recipe that renders the
//! waveform with maximum fidelity through the wavetable-editor mechanism
//! (30 source shapes, 6 combine methods, 15 warps), with every parameter
//! snapped to the wire quantization grids (8-bit source params, 12-bit warp
//! params).
//!
//! Modules:
//!   * `types`     — data model + catalogs + quantization (mirror types.ts)
//!   * `mech`      — the renderer (mirror render.ts) + metrics
//!   * `wav`       — RIFF/WAVE parser (mirror wavimport.cc)
//!   * `resample`  — 512→256 decimation (windowed-sinc FIR)
//!   * `fit`       — the fit pipeline (greedy skeleton, combine, warps, CMA-ES)
//!   * `cmaes`     — the CMA-ES optimizer
//!   * `wasm`      — wasm-bindgen exports (wasm32 target only)
//!
//! Public entry points:
//!   * [`fit::fit_bytes`] — the fitter (native + wasm share this code)
//!   * [`mech::render`] / [`mech::RenderCfg::from_wave`] — the render utility
//!     used by the CLI `--render` mirror-test mode

pub mod cmaes;
pub mod fit;
pub mod mech;
pub mod resample;
pub mod types;
pub mod wav;

#[cfg(target_arch = "wasm32")]
pub mod wasm;
