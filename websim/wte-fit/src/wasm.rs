//! wasm-bindgen exports for the browser Web Worker target.
//!
//! Both functions are SYNCHRONOUS — the UI calls them from a Web Worker, so
//! the main thread is never blocked. `fit_wav` returns the fixed JSON
//! contract (see `fit::FitOutput`) as a string.

use crate::fit;
use js_sys::Uint8Array;
use wasm_bindgen::prelude::*;

/// Fit one .wav (a single waveform period) to a WaveConfig recipe.
///
/// `bytes` — the full .wav file bytes.
/// `budget` — accepted for compatibility; there is a single budget now
/// (the old "precise" was removed — REPORT §12). The returned contract's
/// `budget` field is always "fast".
/// Returns the JSON string of the fit result; `Err` on unparseable/unsupported
/// wav input.
#[wasm_bindgen]
pub fn fit_wav(bytes: &Uint8Array, budget: &str) -> Result<String, JsValue> {
    let data: Vec<u8> = bytes.to_vec();
    let b = fit::Budget::parse(budget);
    let out = fit::fit_bytes(&data, None, b, 12345).map_err(|e| JsValue::from_str(&e.to_string()))?;
    serde_json::to_string(&out).map_err(|e| JsValue::from_str(&e.to_string()))
}

/// Crate version. (Returns `String` — wasm-bindgen cannot return a borrowed
/// `&'static str`.)
#[wasm_bindgen]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}
