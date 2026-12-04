#pragma once
#include <cstdint>
/*
 *  File: osc_wte_doc.h
 *
 *  Wave-Table-Editor document — the C++ data model of the web editor at
 *  /editor (websim/app/src/lib/editor/types.ts).
 *
 *  A document is 16 WAVEs (morph frames). Each wave is a RECIPE that turns
 *  up to four sources into a single waveform through a combine step and an
 *  ordered warp stack:
 *
 *      for i in 0..3 (enabled sources):
 *          s[i](t) = shape(t; harmonic, phase, gain, bias)   // per-source shape
 *                   -> perSourceWarp[i]                      // per-source warp stack
 *      combined(t) = combine(s0..s3)                         // one of 6 methods
 *                   -> modifiers: mirror (t -> 1-t), invert (v -> -v)
 *                   -> outputWarp                            // output warp stack
 *
 *  This header carries ONLY the document structures + the metadata catalogs
 *  (30 source shapes, 14 warp types with their parameter specs) that the
 *  renderer (osc_wte_render.h) and the generator (osc_wte.h) consume. It is
 *  the C++ mirror of the TypeScript model — keep it in sync with
 *  docs/editor-model.md and src/lib/editor/types.ts.
 */

// ---- Catalog constants (mirror types.ts) -----------------------------------

// Number of waves (morph frames) in the document.
static constexpr uint8_t WTE_WAVE_COUNT = 16U;
// Number of source slots per wave. 8 voices (v3 wire carries an explicit
// packed source count; the doc keeps the per-slot enabled flags, so a
// 4-voice GUL frame is simply 4 enabled + 4 disabled slots).
static constexpr uint8_t WTE_SOURCES_PER_WAVE = 8U;
// The 31 usable source shapes (index == type id, order matches types.ts):
// the 30 classic shapes + Teeth (type 30, wire v4 — the per-peak bank for
// spiky waves, REPORT §24/§25).
static constexpr uint8_t WTE_SOURCE_COUNT = 31U;
static constexpr uint8_t WTE_SOURCE_TEETH = 30U;

// The Teeth source (type 30): a bank of N narrow circular-Gaussian peaks —
// the per-peak primitive the Roikat corpus probe measured a 2–12× headroom
// for on the spiky class (REPORT §24). Each peak carries (position on the
// q8 phase grid, width = a σ-grid index, amplitude q12 [-1,1]); the source
// row is Σ_j amp_j · exp(−0.5·(d/σ_j)²) with d the circular point distance.
// Fixed N with amplitude 0 ⇒ peak OFF keeps tooth appearance/disappearance
// continuous across the morph (no slot pop).
static constexpr uint8_t WTE_TEETH_PEAKS = 8U;
// 24 = 3 (pos / width / amp) × 8 peaks. Parameter index = peak·3 + field
// (0=pos phase 0..1, 1=width σ float (a grid value), 2=amp −1..1).
static constexpr uint8_t WTE_TEETH_PARAMS = 3U * WTE_TEETH_PEAKS;
// The width grid (σ, in render-grid points): 9 steps, 3-bit index on the
// wire. v4 FORMAT CONSTANT — mirrored 1:1 in types.ts (TEETH_SIG_GRID) and
// wte-fit (types.rs TEETH_SIG_GRID); changing it is a wire format change.
static const float kTeethSigGrid[9] = {0.30f, 0.50f, 0.75f, 1.00f, 1.50f, 2.20f, 3.50f, 5.60f, 9.00f};
// The catalog default width index (σ = 1.0) — the default-omission anchor.
static constexpr uint8_t WTE_TEETH_SIG_DEFAULT = 3U;

// Quantization rule (deterministic, mirrored 1:1 in types.ts / wte-fit):
// the index of the FIRST grid value that is >= sig (exact grid values map to
// themselves; midpoints round UP; below the grid → 0, above → 8).
inline uint8_t wte_teeth_width_idx(float sig)
{
  for (uint8_t i = 0; i < 9U; i++)
    if (sig <= kTeethSigGrid[i]) return i;
  return 8U;
}
// The 15 warp types (index == type id, order matches types.ts).
static constexpr uint8_t WTE_WARP_COUNT = 16U;
// The 6 combine methods.
static constexpr uint8_t WTE_COMBINE_COUNT = 6U;
// Maximum warps stored per stack. The TS model has no hard cap, but the C++
// document is a fixed-size struct (no allocation, table + doc in RAM):
// stacks longer than this are truncated on import (the editor UI in practice
// never builds more than a handful).
static constexpr uint8_t WTE_MAX_WARPS_PER_STACK = 8U;
// Maximum parameters per warp (Additive Ultra has 16: '17'..'31' + 'Mix').
// NOTE: the wire param mask width follows this constant (see
// osc_wte_wire.h) — raising it is a WIRE FORMAT CHANGE (version bump).
static constexpr uint8_t WTE_MAX_WARP_PARAMS = 16U;

// Combine methods (0..5).
enum : uint8_t
{
  WTE_COMBINE_SUM = 0U,
  WTE_COMBINE_MULTIPLY,
  WTE_COMBINE_MIN,
  WTE_COMBINE_MAX,
  WTE_COMBINE_AM,
  WTE_COMBINE_WRAP,
};

// Warp types (0..15), in the SAME order as WARP_TYPES in types.ts.
// NOTE: the wire type field is 4 bits (0..15) — index 15 (Additive Ultra)
// is the LAST one that fits. A 17th warp type is a wire format change.
enum : uint8_t
{
  WTE_WARP_WAVEFOLD = 0U,
  WTE_WARP_HARD_SYNC,
  WTE_WARP_FM,
  WTE_WARP_WAVESHAPE,
  WTE_WARP_BITCRUSH,
  WTE_WARP_EXPONENT,
  WTE_WARP_CZ_RESO,
  WTE_WARP_BEND,
  WTE_WARP_PWM,
  WTE_WARP_ASYM,
  WTE_WARP_FORMANT,
  WTE_WARP_SPECTRAL_TILT,
  WTE_WARP_RING_MOD,
  WTE_WARP_ADDITIVE_SHAPE,
  WTE_WARP_ADDITIVE_HI,
  WTE_WARP_ADDITIVE_ULTRA,
};

// Waveshape modes (WTE_WARP_WAVESHAPE param 'Mode'): 0..3.
enum : uint8_t
{
  WTE_WAVESHAPE_TAHN = 0U,
  WTE_WAVESHAPE_ATAN,
  WTE_WAVESHAPE_CUBIC,
  WTE_WAVESHAPE_SIN,
};

// CZ Reso windows (WTE_WARP_CZ_RESO param 'Window'): 0..2.
enum : uint8_t
{
  WTE_CZ_WINDOW_SAW = 0U,
  WTE_CZ_WINDOW_TRI,
  WTE_CZ_WINDOW_TRAP,
};

// ---- Parameter specs ---------------------------------------------------------

// Declares one warp parameter: its key (index into WarpItem::params), kind
// ('number' / 'mode' / 'window') and its default. Numeric params are stored
// as raw float in WarpItem::params[0..8]. Enumerated params (Waveshape Mode,
// CZ Reso Window) store the enum value (0..3 / 0..2) in the same slot.
struct WteParamSpec
{
  float def;      // default value
  uint8_t kind;   // 0 = number, 1 = mode, 2 = window
};

// One warp-type catalog entry: its parameter count and specs, in the SAME
// key order the TypeScript WARP_META lists them. The renderer reads params
// positionally (p[0], p[1], ...) in this order.
struct WteWarpMeta
{
  uint8_t param_count;
  WteParamSpec params[WTE_MAX_WARP_PARAMS];
};

// Full catalog of the 16 warps with their parameter specs + defaults.
// Keep in sync with WARP_META in src/lib/editor/types.ts.
inline const WteWarpMeta &wte_warp_meta(uint8_t type)
{
  static const WteWarpMeta kMeta[WTE_WARP_COUNT] = {
      // Wavefold: Gain (0-4, 1), Bias (-1..1, 0)
      {2, {{1.f, 0}, {0.f, 0}}},
      // Hard Sync: Ratio (0-4, 1)
      {1, {{1.f, 0}}},
      // FM: Ratio (0-8, 1), Index (0-4, 0.5)
      {2, {{1.f, 0}, {0.5f, 0}}},
      // Waveshape: Mode (Tahn, enum), Drive (0-4, 1)
      {2, {{0.f, 1}, {1.f, 0}}},
      // Bitcrush: Bits (1-16, 8), Rate (0-1, 1)
      {2, {{8.f, 0}, {1.f, 0}}},
      // Exponent: Power (0.1-8, 1)
      {1, {{1.f, 0}}},
      // CZ Reso: Reso (0-1, 0.5), Window (Saw, enum)
      {2, {{0.5f, 0}, {0.f, 2}}},
      // Bend: Amount (-1..1, 0)
      {1, {{0.f, 0}}},
      // PWM: Width (0-1, 0.5)
      {1, {{0.5f, 0}}},
      // Asym: Amount (-1..1, 0)
      {1, {{0.f, 0}}},
      // Formant: Shift (-1..1, 0)
      {1, {{0.f, 0}}},
      // Spectral Tilt: Tilt (0-2, 0.5), Mix (0-1, 1)
      {2, {{0.5f, 0}, {1.f, 0}}},
      // Ring Mod: Freq (0-8, 1), Depth (0-1, 1)
      {2, {{1.f, 0}, {1.f, 0}}},
      // Additive Shape: 1..8 (-1..1, 0 each), Mix (0-1, 0.5)
      {9, {{0.f, 0}, {0.f, 0}, {0.f, 0}, {0.f, 0}, {0.f, 0}, {0.f, 0},
           {0.f, 0}, {0.f, 0}, {0.5f, 0}}},
      // Additive Hi: 9..16 (-1..1, 0 each), Mix (0-1, 0.5)
      {9, {{0.f, 0}, {0.f, 0}, {0.f, 0}, {0.f, 0}, {0.f, 0}, {0.f, 0},
           {0.f, 0}, {0.f, 0}, {0.5f, 0}}},
      // Additive Ultra: 17..31 (-1..1, 0 each), Mix (0-1, 0.5) — 16 params,
      // the WTE_MAX_WARP_PARAMS ceiling. Chained with Shape+Hi = 32 partials.
      {16, {{0.f, 0}, {0.f, 0}, {0.f, 0}, {0.f, 0}, {0.f, 0}, {0.f, 0},
            {0.f, 0}, {0.f, 0}, {0.f, 0}, {0.f, 0}, {0.f, 0}, {0.f, 0},
            {0.f, 0}, {0.f, 0}, {0.f, 0}, {0.5f, 0}}},
  };
  return kMeta[(type < WTE_WARP_COUNT) ? type : 0U];
}

// Build the default params for a warp type from the catalog (mirror of
// defaultWarpParams in types.ts).
inline void wte_default_warp_params(uint8_t type, float *out, uint8_t n)
{
  const WteWarpMeta &m = wte_warp_meta(type);
  const uint8_t cnt = (n < m.param_count) ? n : m.param_count;
  for (uint8_t i = 0; i < cnt; i++)
    out[i] = m.params[i].def;
  for (uint8_t i = cnt; i < n; i++)
    out[i] = 0.f;
}

// ---- Document structures -----------------------------------------------------

// One source within a wave. Always present (4 slots per wave);
// enabled == 0 means "this slot is empty" (the renderer skips it).
struct WTESourceDoc
{
  uint8_t enabled;  // 0/1
  uint8_t type;     // 0..30 (WTE source shape; 30 = Teeth)
  float harmonic;   // 1..16 (dominant partial / repetition factor)
  float phase;      // 0..1 (phase offset, fraction of a period)
  float gain;       // 0..2 (amplitude multiplier)
  float bias;       // -1..+1 (vertical DC offset)
  // Teeth-only (type 30): peak j (0..7) at [3j] = position (phase 0..1, q8
  // grid), [3j+1] = width σ (a kTeethSigGrid value), [3j+2] = amplitude
  // (-1..1, q12 grid). Unused (zero) for the classic 30 shapes — the
  // renderer never reads it for them. The fitter/UI convention for a Teeth
  // source: h=1 p=0 g=1 b=0 (identity post-processing).
  float teeth[WTE_TEETH_PARAMS];
};

// A warp instance. Order in the stack = order of application (top to
// bottom, like the TS WarpItem list). params holds at most
// WTE_MAX_WARP_PARAMS floats in wte_warp_meta(type) key order; enum params
// (Waveshape Mode / CZ Reso Window) store their enum value in the same slot.
struct WTEWarpDoc
{
  uint8_t enabled;   // 0/1
  uint8_t type;      // 0..14 (WTE_WARP_*)
  uint8_t param_count; // valid params (0..WTE_MAX_WARP_PARAMS)
  float params[WTE_MAX_WARP_PARAMS];
};

// One wave = one morph frame of the wavetable (a full recipe).
struct WTEWaveDoc
{
  WTESourceDoc sources[WTE_SOURCES_PER_WAVE];
  uint8_t combine;    // 0..5 (WTE_COMBINE_*)
  uint8_t invert;     // 0/1: flip the combined signal vertically
  uint8_t mirror;     // 0/1: mirror the combined signal horizontally (t -> 1-t)
  WTEWarpDoc psr[WTE_SOURCES_PER_WAVE][WTE_MAX_WARPS_PER_STACK]; // per-source warp stacks
  uint8_t psr_cnt[WTE_SOURCES_PER_WAVE];                        // warp count per source (0..8)
  WTEWarpDoc out[WTE_MAX_WARPS_PER_STACK];                      // output warp stack
  uint8_t out_cnt;                                              // output warp count (0..8)
};

// The full editor document: 16 waves.
struct WTEDoc
{
  WTEWaveDoc waves[WTE_WAVE_COUNT];
};

// ---- Factories (defaults) -----------------------------------------------------
//
// The DEFAULT document is a 16-frame DRONE-GUL wavetable. The A+B voices read
// this table at a SHARED morph position (wte_morph = 7.5 at rest -- the table
// middle, frame 7/8 -- when the Wave LFO is off). So the "default sound" is
// the MIDDLE waves, and the LFO sweep moves across the rest.
//
// DESIGN GOAL: a low, sub-bass-heavy "drone gul". Every frame carries an
// explicit SUB-BASS source (harmonic 0.25 = f/4 or 0.5 = f/2) with a dominant
// gain, plus one or two mid-low character sources (harmonic <= 1, occasionally
// a quiet h=2 colouring). The 16 frames are 16 DIFFERENT waveform recipes
// (drawn from the 30 source-shape catalog) so a full Wave-LFO sweep audibly
// morphs through distinct low timbres instead of crossfading one shape.
//
// Fractional harmonics: the wavetable's phase phasor runs at the note rate, so
// a fractional harmonic reads as a sub-octave partial of the SAME note. Only
// 0.25 and 0.5 are used here because they quantize EXACTLY in the 8-bit wire
// format (harmonic step = 16/255; 0.25 -> q 4 -> 0.249, 0.5 -> q 8 -> 0.502),
// bit-stable across the web-sim -> wasm round-trip. (f/3 does NOT: 0.333 ->
// q 9 -> 0.566, a different pitch.)
//
// Gains are divided by a per-frame normalizer (sum of the enabled source
// gains) so every frame peaks in roughly [-1, +1] (the renderer clips at
// +/-1) -- the morph stays level-stable (no loudness "breathing").
//
// Source-type ids below match SOURCE_TYPES in websim/app/src/lib/editor/types.ts
// (index == type id): 0=Sine, 1=Triangle, 3=Square, 4=Pulse, 5=Half Sine,
// 6=Parabola, 7=Bell, 8=S-Curve, 9=Trapezoid, 10=Stairs, 11=Sine^2,
// 12=FM Sine, 13=Sinc, 15=Wave Pkt, 18=Spike, 21=Two Bumps, 23=Pinch,
// 26=Organ, 27=Sync Saw, 29=Ring Sine.
//
// Mirrored 1:1 in the web editor (createDefaultWave in
// websim/app/src/lib/editor/store.svelte.ts) -- keep the two in sync.

// One source slot of the default recipe: shape id, harmonic, pre-norm gain.
struct WteDefaultSrc
{
  uint8_t type;
  float harmonic;
  float gain;
};

// The 16-frame FAT-BASS GUL recipe. Frame 8 is the RESTING frame (morph 7.5
// sits between frames 7 and 8, so both carry the "classic gul"). Every frame
// has DOMINANT sub-bass sources (f/4 and/or f/2, boosted ~1.5x so the f/2 +
// f/4 pair carries ~80-95% of each frame's normalized level -- a clearly
// bass-forward balance), plus one or two character sources with HIGHER
// harmonics (h>=1, kept at base level) for top-end sparkle and audibly
// distinct timbres across the morph.
static const WteDefaultSrc kGulRecipe[WTE_WAVE_COUNT][WTE_SOURCES_PER_WAVE] = {
  // 0: deep throb -- fat f/4 + f/2, quiet bell h2 sparkle
  {{0U, 0.25f, 1.80f}, {1U, 0.50f, 1.05f}, {7U, 2.00f, 0.15f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}},
  // 1: breathing bass -- fat f/4, FM wobble f/2, sine h3 shimmer
  {{0U, 0.25f, 1.65f}, {12U, 0.50f, 0.75f}, {0U, 3.00f, 0.15f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}},
  // 2: rounded moog-ish -- triangle f/2 + parabola h1, fat f/4, sine h2
  {{1U, 0.50f, 0.90f}, {6U, 1.00f, 0.40f}, {0U, 0.25f, 1.35f}, {0U, 2.00f, 0.15f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}},
  // 3: asymmetric growl -- half-sine f/2, fat f/4, sine h2, sine h4 pinch
  {{5U, 0.50f, 0.85f}, {0U, 0.25f, 1.35f}, {0U, 2.00f, 0.20f}, {0U, 4.00f, 0.10f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}},
  // 4: square-ish drone -- pulse f/2, fat f/4, sine h3
  {{4U, 0.50f, 0.65f}, {0U, 0.25f, 1.50f}, {0U, 3.00f, 0.15f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}},
  // 5: organ drone -- fat f/4, organ h1 (built-in h2/h3), FM f/2
  {{0U, 0.25f, 1.50f}, {26U, 1.00f, 0.50f}, {12U, 0.50f, 0.55f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}},
  // 6: squared-sine mid-low -- sine^2 f/2, fat f/4, sine h2
  {{11U, 0.50f, 0.85f}, {0U, 0.25f, 1.30f}, {0U, 2.00f, 0.20f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}},
  // 7: ringing low -- triangle f/2, fat f/4, ring sine h2
  {{1U, 0.50f, 0.85f}, {0U, 0.25f, 1.35f}, {29U, 2.00f, 0.20f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}},
  // 8: CLASSIC GUL (resting) -- fat f/4 + f/2 + fundamental + breathing h2
  {{0U, 0.25f, 1.50f}, {0U, 0.50f, 1.05f}, {0U, 1.00f, 0.50f}, {12U, 2.00f, 0.20f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}},
  // 9: stepped drone -- stairs f/2, fat f/4, bell h2
  {{10U, 0.50f, 0.75f}, {0U, 0.25f, 1.40f}, {7U, 2.00f, 0.15f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}},
  // 10: trapezoid hum -- trap f/2, fat f/4, sine h3
  {{9U, 0.50f, 0.85f}, {0U, 0.25f, 1.35f}, {0U, 3.00f, 0.15f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}},
  // 11: smooth S -- s-curve f/2, fat f/4, sine h2
  {{8U, 0.50f, 0.85f}, {0U, 0.25f, 1.35f}, {0U, 2.00f, 0.18f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}},
  // 12: saw hint -- sync saw f/2 (buzz), fat f/4, sine h4
  {{27U, 0.50f, 0.55f}, {0U, 0.25f, 1.50f}, {0U, 4.00f, 0.12f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}},
  // 13: bumpy low -- two bumps f/2, fat f/4, bell h3
  {{21U, 0.50f, 0.75f}, {0U, 0.25f, 1.40f}, {7U, 3.00f, 0.15f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}},
  // 14: pinched -- pinch f/2, fat f/4, sine h2
  {{23U, 0.50f, 0.85f}, {0U, 0.25f, 1.35f}, {0U, 2.00f, 0.18f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}},
  // 15: asymmetric close (mirror of 3) -- triangle f/2, fat f/4, FM h3
  {{1U, 0.50f, 0.85f}, {0U, 0.25f, 1.35f}, {12U, 3.00f, 0.15f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}, {0U, 0.f, 0.f}},
};

// Per-frame normalizer (sum of the enabled source gains) so the table is
// level-stable across the morph.
inline float wte_default_norm(uint8_t index)
{
  float n = 0.f;
  for (uint8_t i = 0; i < WTE_SOURCES_PER_WAVE; i++)
    n += kGulRecipe[index][i].gain;
  return (n > 0.f) ? n : 1.f;
}

// The default drone-gul wave at frame `index` (0..15). Sum combine, no
// modifiers, empty warp stacks. See the comment above kGulRecipe.
inline void wte_default_wave(uint8_t index, WTEWaveDoc *w)
{
  const float norm = wte_default_norm(index);
  for (uint8_t i = 0; i < WTE_SOURCES_PER_WAVE; i++)
  {
    WTESourceDoc *s = &w->sources[i];
    const WteDefaultSrc &r = kGulRecipe[index][i];
    s->enabled = (r.gain > 0.f) ? 1U : 0U;
    s->type = r.type;
    s->harmonic = r.harmonic;
    s->phase = 0.f;
    s->gain = (norm > 0.f) ? (r.gain / norm) : 0.f;
    s->bias = 0.f;
    for (uint8_t p = 0; p < WTE_TEETH_PARAMS; p++) s->teeth[p] = 0.f;
  }
  w->combine = WTE_COMBINE_SUM;
  w->invert = 0U;
  w->mirror = 0U;
  for (uint8_t i = 0; i < WTE_SOURCES_PER_WAVE; i++)
    w->psr_cnt[i] = 0U;
  w->out_cnt = 0U;
}

// All 16 default waves (mirror of createDefaultWaves).
inline void wte_default_doc(WTEDoc *doc)
{
  for (uint8_t i = 0; i < WTE_WAVE_COUNT; i++)
    wte_default_wave(i, &doc->waves[i]);
}