#pragma once
/*
 *  File: osc_wte_render.h
 *
 *  C++ port of the web editor's wave renderer (websim/app/src/lib/wavetable/
 *  render.ts). Turns ONE WTEWaveDoc into a row of `points` samples in
 *  [-1, +1]. This is the 1:1 copy of the /editor mechanism: same 30 source
 *  shapes, same 15 warp types, same combine methods, same modifiers, same
 *  signal flow (source shape -> per-source warp stack -> combine -> invert ->
 *  output warp stack -> clip -> mirror), same Noise seeding (mulberry32).
 *
 *  Deterministic pure math; called from WteTable::regen() at K-rate ONLY
 *  (16 waves x 256 points x sources/warps ~= a few M flops — sub-millisecond
 *  on the STM32H725 hard FPU, and trivial in the web sim). NO libm in this
 *  file except the fast helpers from utils/float_math.h (osc_sinf,
 *  fastertanh2f) — the same family the rest of the unit uses. Everything
 *  else this port needs (floor/frac for negative args, a 1.8e-7 atan kernel,
 *  exp(-x) up to x=18, a 1e-6-class pow(x,p) for x >= 0) is implemented
 *  below as committed, libm-free helpers (wte_*). The fastatanf kernel and
 *  the wte_log2_1pt / wte_pow2frac polynomial coefficients were fitted and
 *  verified in drone-chain/wte_harness/fit_coefficients.py (max|delta| vs
 *  math.atan / log2 / 2^x measured there and re-verified against libm in
 *  verify_fixes.cc).
 *
 *  The TS "CZ Reso" is a stateless approximation (v * (1 - reso*0.5)) — the
 *  C++ port keeps the SAME stateless approximation (window param stored but
 *  unused, exactly as in TS).
 */

#include "utils/float_math.h" // osc_sinf, fasttanf, fasterpowf, fastertanh2f
#include "osc_wte_doc.h"

#include <cstdint> // uint8_t, uint32_t, uint64_t, int16_t, int32_t
#include <cstring> // memcpy (wte_powf bit tricks)

namespace wte
{

// ---- small helpers (mirror render.ts) -------------------------------------

// frac(x) = x - floor(x), for any finite x (positive inputs in practice).
  inline float fracf(float x)
  {
    const float i = static_cast<float>(static_cast<int32_t>(x));
    return x - i;
  }

  inline float clipf(float x, float lo, float hi)
  {
    return (x < lo) ? lo : (x > hi) ? hi : x;
  }

// tri(t) = 1 - 4*|frac(t) - 0.5|  (unit triangle, peak +1 at frac = 0.5)
  inline float trif(float t)
  {
    const float u = fracf(t) - 0.5f;
    const float au = (u < 0.f) ? -u : u;
    return 1.f - 4.f * au;
  }

// exp(-x) for x >= 0, via a 4th-order Taylor series in e^(-x). The values we
// actually need are x in [0, ~2.5] (the Wave Pkt / Two Bumps Gaussian widths
// at t in [0,1]); the series is accurate to <1e-5 relative over that range —
// far below audibility for a table regenerated at K-rate. No libm expf (it
// would be an unresolved dynamic symbol on the device; fasterexpf is a
// bit-trick that is poor for small |x|).
  inline float exp_neg_pos(float x)
  {
    const float x2 = x * x;
    const float e = 1.f - x + x2 * 0.5f - x2 * x / 6.f + x2 * x2 / 24.f;
    return (e < 1e-6f) ? 1e-6f : e;
  }

// atan approximation — ODD-POLYNOMIAL kernel on |x| <= 1:
//   k(x) = x * P(x^2),  P degree 7 (coeffs fitted by Remez, see
//   drone-chain/wte_harness/fit_coefficients.py — committed, deterministic).
// Measured (verify_fixes.cc, vs libm atan, f32 end-to-end):
//   max|fastatanf(x) - atan(x)| = 2.4e-7 on [-4, 4]  (was ~1e-2 before: the
//   old A&S rational fit x*(1351+54x^2)/(1459+8x^2) is only ~1e-4 on [-1,1]
//   and degrades fast, which is what made Waveshape-Atan diverge).
// The reduction structure is UNCHANGED from before: clamp +/-1000,
// atan(x) = pi/2 - atan(1/x) for |x| > 1, odd extension. (The S-Curve /
// Smooth Sq / Waveshape-Atan arguments reach at most ~8; 1/x then lands in
// [0.125, 1] where the kernel error <= 2.5e-7.)
  inline float fastatanf(float x)
  {
    const float kPiOver2 = 1.5707963267948966f;
    if (x > 1000.f) return kPiOver2;
    if (x < -1000.f) return -kPiOver2;
    if (x > 1.f) return kPiOver2 - fastatanf(1.f / x);
    if (x < -1.f) return -kPiOver2 - fastatanf(1.f / x);
    // P(x^2) = p0 + p1*x^2 + ... + p7*x^14 (Horner, f32-rounded fit coeffs):
    const float x2 = x * x;
    float P = -0.004612561780959368f;
    P = P * x2 + 0.02387705072760582f;
    P = P * x2 - 0.05881664156913757f;
    P = P * x2 + 0.09855323284864426f;
    P = P * x2 - 0.1399242877960205f;
    P = P * x2 + 0.1996353417634964f;
    P = P * x2 - 0.333313912153244f;
    P = P * x2 + 0.9999997615814209f;
    return x * P;
  }

// atan2 via fastatanf (no libm atan2f). All quadrants; exact at the axes:
//   atan2(y, 0) = +/-pi/2 (y != 0),  atan2(0, x<0) = +pi,  atan2(0,0) = 0.
  inline float wte_atan2f(float y, float x)
  {
    const float kPi = 3.141592653589793f;
    const float kPiOver2 = 1.5707963267948966f;
    if (x > 0.f) return fastatanf(y / x);
    if (x < 0.f)
    {
      const float a = fastatanf(y / x);
      return (y >= 0.f) ? (a + kPi) : (a - kPi);
    }
    if (y > 0.f) return kPiOver2;
    if (y < 0.f) return -kPiOver2;
    return 0.f;
  }

// JS floor/frac (Math.floor / x - Math.floor(x)) for args that CAN be
// negative (Wavefold, Wrap-combine). The common fracf() above truncates via
// (int32_t) and is only valid for x >= 0 — leave it for the positive-only
// paths (it is bit-faster). wte_floorf mirrors osc.h fast_floorf (no libm
// floorf — it is an unresolved ELF symbol on the device); every arg here is
// bounded (|x| < 20 in practice), so the guarded trunc path is exact.
  inline float wte_floorf(float x)
  {
    if (x > -1e7f && x < 1e7f)
    {
      const int32_t i = static_cast<int32_t>(x); // truncates toward zero
      const float xi = static_cast<float>(i);
      return (x < 0.f && x != xi) ? xi - 1.f : xi;
    }
    return 0.f; // unreachable for WTE arguments
  }

  inline float wte_fracf(float x) { return x - wte_floorf(x); }

// osc_sinf() for arguments that CAN be negative. The LUT (osc_api.h) wraps
// via `x - (uint32_t)x`, which is only valid for x >= 0 — negative args
// return garbage (measured: osc_sinf(-0.25f) = -1.29e6). WTE sites whose
// cycle argument can dip below 0 (Sinc, FM Sine, PD Sine, the FM / Bend /
// Waveshape-Sin warps) wrap into [0, 1) first — identical bit-for-bit for
// x >= 0, and exact (sin is 1-cycle periodic) for x < 0.
  inline float wte_sinf(float x) { return osc_sinf(x - wte_floorf(x)); }

// exp(-x) for x in [0, 18] (Wave Pkt x = 8*d^2 <= 2; Two Bumps
// x = 32*d^2 <= 18). Piecewise: exp(-x) = (e^-1)^k * exp(-r), x = k + r,
// k = floor(x) in [0,15] (repeated f32 multiply of exp(-1), chain rel err
// <= ~2e-6 at k = 15), r in [0,1) via an 8th-order Taylor (alternating,
// error <= r^9/9! <= 2.7e-7). Max abs error vs exp(-x) on [0,18] ~ 3e-7
// (verify_fixes.cc). x >= 16 -> 0 (exp(-16) = 1.1e-7, below any tolerance).
// The legacy 4th-order exp_neg_pos() above is kept untouched (per task) but
// its WTE call sites now use this wider-range helper.
  inline float wte_exp_neg_pos(float x)
  {
    if (x >= 16.f) return 0.f;
    const float kInvE = 0.36787945f; // exp(-1), f32
    const float r = x - wte_floorf(x);
    float f = 1.f;
    float term = 1.f;
    for (int32_t i = 1; i <= 8; i++)
    {
      term *= -r / (float)i;
      f += term;
    }
    float sc = 1.f;
    const int32_t k = static_cast<int32_t>(x); // 0..15
    for (int32_t i = 0; i < k; i++) sc *= kInvE;
    return sc * f;
  }

// log2(1 + t) for t in [0, 1) — degree-12 polynomial, committed fit
// (fit_coefficients.py, Remez-polished Chebyshev; max|delta| = 8e-11 in
// f64, ~1e-7 end-to-end f32 — verify_fixes.cc).
  inline float wte_log2_1pt(float t)
  {
    float P = -0.001296909642405808f;
    P = P * t + 0.009843053296208382f;
    P = P * t - 0.03510836884379387f;
    P = P * t + 0.07986029982566833f;
    P = P * t - 0.1343507468700409f;
    P = P * t + 0.18645963072776794f;
    P = P * t - 0.2343817800283432f;
    P = P * t + 0.2872311770915985f;
    P = P * t - 0.3604864478111267f;
    P = P * t + 0.48088178038597107f;
    P = P * t - 0.7213467359542847f;
    P = P * t + 1.4426950216293335f;
    P = P * t + 8.044265253914773e-11f;
    return P;
  }

// 2^f for f in [0, 1] — degree-10 polynomial, committed fit
// (fit_coefficients.py; max|delta| = 2.2e-15 in f64, ~1e-7 end-to-end f32).
  inline float wte_pow2frac(float f)
  {
    float P = 1.0047208398589191e-08f;
    P = P * f + 9.410747026095123e-08f;
    P = P * f + 1.3324055316843442e-06f;
    P = P * f + 1.524323033663677e-05f;
    P = P * f + 0.000154040681081824f;
    P = P * f + 0.0013333538081496954f;
    P = P * f + 0.009618129581212997f;
    P = P * f + 0.05550410971045494f;
    P = P * f + 0.24022650718688965f;
    P = P * f + 0.6931471824645996f;
    P = P * f + 1.f;
    return P;
  }

// pow(x, p) for x >= 0 (JS Math.pow on |v|, u*2, (1-u)*2 — all call sites
// pass non-negative bases; x = 0 -> 0 for p > 0, and pow(x, 0) = 1 exactly
// like JS, including 0^0 = 1). Route:
//   x = (1 + t) * 2^e  (IEEE bits: mantissa m/2^23 = 1.s in [1,2),
//   t = 1.s - 1 in [0,1), e = biased exponent - 127; e.g. x = 0.5 ->
//   e = -1, t = 0; x = 65536 -> e = 16, t = 0)
//   u = p * (e + log2(1 + t))   via wte_log2_1pt
//   2^u = 2^k * 2^f, k = floor(u) (exact power-of-two via bit trick),
//   f = u - k in [0,1) via wte_pow2frac.
// End-to-end f32 error vs Math.pow on x in [0, 2^16], p in [0, 8]:
// ~1e-6 relative (verify_fixes.cc). No libm powf (unresolved on device).
// The legacy fasterpowf() bit-trick (err up to ~0.19) is no longer used by
// the WTE paths (Sharkfin / Spike / Cubed / Pinch / Exponent).
  inline float wte_powf(float x, float p)
  {
    if (p == 0.f) return 1.f;
    if (x <= 0.f) return 0.f;
    if (x == 1.f) return 1.f;
    uint32_t b;
    memcpy(&b, &x, 4);
    if (b < 0x00800000u) return 0.f; // subnormal: result < 2^-38 (p >= 0.3)
    const int32_t e = static_cast<int32_t>((b >> 23) & 0xFFu) - 127;
    // float 1.s (in [1, 2)) = exponent field 127 + the same 23 fraction bits:
    const uint32_t bits1s = 0x3F800000u | (b & 0x007FFFFFu);
    float oneT;
    memcpy(&oneT, &bits1s, 4);
    const float t = oneT - 1.f;                          // [0, 1)
    const float u = p * ((float)e + wte_log2_1pt(t));
    if (u > 125.f) return 3.4028235e38f; // ~FLT_MAX (unreachable for WTE params)
    if (u < -125.f) return 0.f;          // ~underflow (JS: tiny finite)
    int32_t k = static_cast<int32_t>(u); // trunc toward zero
    if (k > u) k--;                      // floor for u < 0
    const float f = u - (float)k;        // [0, 1)
    const uint32_t bits = static_cast<uint32_t>(127 + k) << 23;
    float twoK;
    memcpy(&twoK, &bits, 4);
    return wte_pow2frac(f) * twoK;
  }

// Deterministic 32-bit PRNG — the EXACT mulberry32 (bit-identical to the JS
// version in render.ts). 32-bit imul is done with 64-bit intermediates.
  inline float mulberry32f(uint32_t seed)
  {
    // Bit-exact port of mulberry32 in render.ts (JS golden). NOTE the second
    // imul operand is `61 | t` (NOT bare 61 — an earlier port dropped the
    // `| t` and produced a different sequence from the very first sample:
    // JS mulberry32(131)() = 0.192888 vs the buggy 0.727778).
    uint32_t a = seed;
    a = (a + 0x6D2B79F5U);
    uint32_t t = (a ^ (a >> 15));
    t = static_cast<uint32_t>(static_cast<uint64_t>(t) * static_cast<uint64_t>(a | 1U));
    const uint32_t old = t;
    t = (t + static_cast<uint32_t>(
                 static_cast<uint64_t>(t ^ (t >> 7)) * static_cast<uint64_t>(t | 61U))) ^ old;
    t = (t ^ (t >> 14));
    return static_cast<float>(t) / 4294967296.f;
  }

// ---- The 30 source shapes (1:1 of SOURCE_FNS in render.ts) ------------------
// v(t, h, p) where t in [0,1), h = harmonic (1..16), p = phase (0..1).
// Index 0 = Sine ... 29 = Ring Sine (order == the SOURCE_TYPES list).
  inline float source_shape(uint8_t type, float t, float h, float p)
  {
    const float x = h * t + p; // the common phase argument
    switch (type)
    {
      case 0:  // Sine
        return osc_sinf(x);
      case 1:  // Triangle
        return trif(x);
      case 2:  // Saw
        return 2.f * fracf(x) - 1.f;
      case 3:  // Square
        return (osc_sinf(x) >= 0.f) ? 1.f : -1.f;
      case 4:  // Pulse
        return (fracf(x) < 0.5f) ? 1.f : -1.f;
      case 5:  // Half Sine
        {
          const float v = osc_sinf(x);
          return (v > 0.f) ? v - 0.5f : -0.5f;
        }
      case 6:  // Parabola
        {
          const float u = fracf(x) - 0.5f;
          return 1.f - 8.f * u * u;
        }
      case 7:  // Bell
        {
          const float v = 2.f * fracf(x) - 1.f;
          const float av = (v < 0.f) ? -v : v;
          return 1.f - av * av;
        }
      case 8:  // S-Curve: (2/PI) * atan(2 * tan(PI*(u-0.5)))
        // The OLD port dropped the "2 * tan(...)" entirely (it was
        // atan(2*pi*(u-0.5)) — a ~0.9-off curve). Use the exact identity
        // atan(k*tan(th)) = atan2(k*sin(th), cos(th)) to avoid tan's poles:
        // at the period edges JS's f64 tan diverges and atan(+-inf) = +-PI/2;
        // atan2(+-2, 0) reproduces that exactly. LUT args kept in [0, 1)
        // (osc_sinf only wraps x >= 0):
        //   sin(PI*(u-0.5)) = -cos(PI*u)    = -osc_sinf(0.5*u + 0.25)
        //   cos(PI*(u-0.5)) =  sin(PI*u)    =  osc_sinf(0.5*u)
        {
          const float u = fracf(x);
          const float s = -osc_sinf(0.5f * u + 0.25f);
          const float c = osc_sinf(0.5f * u);
          return (2.f / 3.141592653589793f) * wte_atan2f(2.f * s, c);
        }
      case 9:  // Trapezoid
        {
          const float u = fracf(x);
          if (u < 0.25f) return u * 4.f - 1.f;
          if (u < 0.75f) return 1.f;
          return 2.f - u * 4.f;
        }
      case 10: // Stairs: Math.round(4*frac(x) - 0.5) * 0.5
        // Math.round(z) = floor(z + 0.5) (half toward +inf), and
        // z + 0.5 = 4*frac(x) in [0, 4) — truncation == floor there. The
        // OLD port (2*frac(4*frac(x)) - 1) * 0.5 produced the wrong levels
        // entirely (baseline sweep: max|delta| ~ 0.994).
        {
          const float u = fracf(x);
          return (float)(static_cast<int32_t>(4.f * u)) * 0.5f;
        }
      case 11: // Sine²
        {
          const float v = osc_sinf(x);
          return v * v - 0.5f;
        }
      case 12: // FM Sine: sin(TAU*x + 0.5*sin(TAU*2x))
        // The JS adds the modulation OUTSIDE the TAU scale — the old port
        // folded it in (x + 0.5*sin(TAU*2x) = a TAU/2-deeper FM, off by up
        // to ~2.0). In cycles: x + (0.5/TAU)*sin(TAU*2x). The outer arg can
        // be slightly negative (p = 0) -> wte_sinf. (Baseline sweep:
        // max|delta| up to 2.000, FAIL on all 10 h/p combos.)
        return wte_sinf(x + (0.5f / 6.283185307179586f) * osc_sinf(2.f * x));
      case 13: // Sinc
        {
          const float v = 2.f * x - 1.f;
          if (v > -1e-6f && v < 1e-6f) return 1.f;
          // JS: Math.sin(PI*v)/(PI*v); sin(pi*v) = sin(2*pi*(v/2)) in cycles.
          // v CAN be negative (x < 0.5) and the LUT wraps only x >= 0 ->
          // wte_sinf. (Baseline sweep: p = 0 FAILed up to 1.633, p = 0.5
          // PASSed — the tell-tale of the negative-arg LUT class.)
          return wte_sinf(0.5f * v) / (3.141592653589793f * v);
        }
      case 14: // Chirp
        return osc_sinf(x + 0.5f * x * x);
      case 15: // Wave Pkt: exp(-8*(t-0.5)^2) * sin(...)
        // The 4th-order exp_neg_pos() is wrong for x up to 8*d^2 <= 2
        // (returned 0.667 where exp(-2) = 0.1353); use the wider-range helper.
        {
          const float d = t - 0.5f;
          return wte_exp_neg_pos(8.f * d * d) * osc_sinf(x);
        }
      case 16: // Smooth Sq: (2/PI) * atan(8 * tan(PI*(u-0.5)))
        // Same atan2 identity as S-Curve (8x gain). The OLD port fed
        // fasttanfullf(PI*(u-0.5)) into the atan fit — wrong at every
        // frequency (fasttanf is a radians bit-trick, and the fit range
        // was exceeded near the period edges).
        {
          const float u = fracf(x);
          const float s = -osc_sinf(0.5f * u + 0.25f);
          const float c = osc_sinf(0.5f * u);
          return (2.f / 3.141592653589793f) * wte_atan2f(8.f * s, c);
        }
      case 17: // Sharkfin (JS: pow(u*2, 0.3) / pow((1-u)*2, 3))
        // fasterpowf (bit-trick) was off by up to ~0.19; wte_powf is ~1e-6.
        {
          const float u = fracf(x);
          if (u < 0.5f)
            return 0.5f * wte_powf(u * 2.f, 0.3f) - 0.5f;
          return 0.5f * wte_powf((1.f - u) * 2.f, 3.f) - 0.5f;
        }
      case 18: // Spike (JS: 1 - pow(|2u-1|, 8))
        {
          const float u = fracf(x);
          const float v = 2.f * u - 1.f;
          const float av = (v < 0.f) ? -v : v;
          return 1.f - wte_powf(av, 8.f);
        }
      case 19: // Noise (overridden in render_wave with a seeded version)
        return 0.f;
      case 20: // Cubed (JS: sign(v) * pow(|v|, 3))
        {
          const float v = osc_sinf(x);
          const float av = (v < 0.f) ? -v : v;
          return ((v < 0.f) ? -1.f : 1.f) * wte_powf(av, 3.f);
        }
      case 21: // Two Bumps: exp(-32*(u-0.25)^2) + exp(-32*(u-0.75)^2) - 0.5
        // x = 32*d^2 reaches 18 (d = 0.75/0.25 at the far edge) — far beyond
        // the 4th-order exp_neg_pos range (err ~0.198 at x = 18); use the
        // wider-range helper (exp(-18) = 1.5e-8 vs its 0.2 — baseline sweep
        // max|delta| ~ 0.2).
        {
          const float u = fracf(x);
          return wte_exp_neg_pos(32.f * (u - 0.25f) * (u - 0.25f)) +
                 wte_exp_neg_pos(32.f * (u - 0.75f) * (u - 0.75f)) - 0.5f;
        }
      case 22: // Folded
        {
          const float u = fracf(x);
          const float v = 2.f * u - 1.f;
          const float av = (v < 0.f) ? -v : v;
          return 1.f - av;
        }
      case 23: // Asym Tri
        {
          const float u = fracf(x);
          if (u < 0.3f) return (u / 0.3f) * 2.f - 1.f;
          return ((0.7f - u) / 0.7f) * 2.f - 1.f;
        }
      case 24: // Pinch (JS: sign(v) * pow(|v|, 0.5))
        {
          const float v = osc_sinf(x);
          const float av = (v < 0.f) ? -v : v;
          return ((v < 0.f) ? -1.f : 1.f) * wte_powf(av, 0.5f);
        }
      case 25: // PD Sine: sin(TAU*x + 0.3*sin(TAU*x))
        // Same TAU-scaling class as FM Sine: the JS adds 0.3*v OUTSIDE the
        // TAU scale; the old port folded it in (0.3*TAU ~ 1.9-deep FM, off by
        // up to ~1.35). In cycles: x + (0.3/TAU)*v. Outer arg can dip below
        // 0 (p = 0) -> wte_sinf. (Baseline sweep: FAIL up to 1.347 on all 10.)
        {
          const float v = osc_sinf(x);
          return wte_sinf(x + (0.3f / 6.283185307179586f) * v);
        }
      case 26: // Organ
        return (osc_sinf(x) +
                0.5f * osc_sinf(2.f * x) +
                0.33f * osc_sinf(3.f * x)) / 1.83f;
      case 27: // Sync Saw
        return (2.f * fracf(2.f * x) - 1.f) - (2.f * fracf(x) - 1.f);
      case 28: // Bit Crush (JS: Math.round(v * 8) / 8)
        // Math.round halves toward +inf = floor(q + 0.5) for all q — the OLD
        // code rounded halves AWAY from zero ((int32_t)(q +- 0.5)), which
        // disagrees at exact negative half-bins (e.g. q = -4.5: JS -> -4,
        // old -> -5).
        {
          const float v = osc_sinf(x);
          return wte_floorf(v * 8.f + 0.5f) * 0.125f;
        }
      case 29: // Ring Sine
        return osc_sinf(x) * osc_sinf(3.f * x);
      default:
        return 0.f;
    }
  }

// ---- The 15 warp types (1:1 of WARP_FNS in render.ts) -----------------------
// warp(t, v, item) -> new value. Params are read positionally in the key order
// of wte_warp_meta(type): e.g. Wavefold p[0]=Gain, p[1]=Bias. Enum params
// (Waveshape Mode, CZ Reso Window) store their enum value in the same slot.
  inline float apply_warp(uint8_t type, float t, float v, const WTEWarpDoc &w)
  {
    const float *p = w.params;
    switch (type)
    {
      case WTE_WARP_WAVEFOLD:
      // 1 - |2*frac((v*Gain + Bias + 1)/2) - 1|
        // Two fixes: the OLD code was missing the ABS (it returned
        // 2*frac(...) - 1, i.e. 1 - (1 - |.|) -> baseline max|delta| ~ 2),
        // and (v*g + b + 1)/2 CAN be negative — fracf() truncates and is
        // wrong there; JS frac = x - Math.floor(x) -> wte_fracf.
        {
          const float g = p[0];
          const float b = p[1];
          const float f = wte_fracf((v * g + b + 1.f) * 0.5f);
          const float d = 2.f * f - 1.f;
          return 1.f - ((d < 0.f) ? -d : d);
        }
      case WTE_WARP_HARD_SYNC:
      // sin(2*pi*Ratio*t)  (re-times the phase; value v is unused in TS)
        return osc_sinf(p[0] * t);
      case WTE_WARP_FM:
      // sin(2*pi*(t + Index*sin(2*pi*Ratio*t)))
        // The cycle arg t + Index*sin(...) can be negative for Index >= 2
        // (LUT wraps only x >= 0 -> garbage) -> wte_sinf. (Baseline sweep:
        // Ratio=1/Idx=0.5 PASSed, Ratio=2 & 4 FAILed at ~2.0.)
        return wte_sinf(t + p[1] * osc_sinf(p[0] * t));
      case WTE_WARP_WAVESHAPE:
        {
          const uint8_t mode = (uint8_t)(p[0] + 0.5f);
          const float drive = p[1];
          switch (mode)
          {
            case WTE_WAVESHAPE_TAHN:  return fastertanh2f(drive * v);
            case WTE_WAVESHAPE_ATAN:  return (2.f / 3.141592653589793f) * fastatanf(drive * v);
            case WTE_WAVESHAPE_CUBIC: return v * (1.f - (v * v) / 3.f);
            // JS: Math.sin((Math.PI/2) * v) = sin(2*pi * (v/4)) — osc_sinf
            // takes CYCLES, so the LUT argument is v/4 (NOT v/2, which would
            // be sin(pi*v)).
            // v in [-1, 1] -> arg in [-0.25, 0.25]: the negative half needs
            // the cycle wrap (LUT is garbage for x < 0) -> wte_sinf.
            // (Baseline sweep: Sin modes FAILed at ~0.967.)
            case WTE_WAVESHAPE_SIN:   return wte_sinf(0.25f * v);
            default:                  return v;
          }
        }
      case WTE_WARP_BITCRUSH:
        // JS: Math.round(v * levels) / levels — halves toward +inf
        // (= floor(q + 0.5)); the OLD code rounded halves away from zero.
        {
          int32_t bits = (int32_t)(p[0] + 0.5f);
          if (bits < 1) bits = 1;
          if (bits > 16) bits = 16;
          const float levels = (float)(1 << (bits - 1));
          return wte_floorf(v * levels + 0.5f) / levels;
        }
      case WTE_WARP_EXPONENT:
        // JS: Math.sign(v) * Math.pow(|v|, power) — sign(0) = 0 matters
        // when power = 0 (0 * 1 = 0, not +1); fasterpowf was off by up to
        // ~0.19 -> wte_powf.
        {
          const float s = (v < 0.f) ? -1.f : ((v > 0.f) ? 1.f : 0.f);
          return s * wte_powf((v < 0.f) ? -v : v, p[0]);
        }
      case WTE_WARP_CZ_RESO:
      // TS is a STATELESS approximation: v * (1 - reso*0.5) (window unused).
      // Keep 1:1 (a real one-pole stateful filter would drift across the 256
      // sample sweep and break the deterministic table).
        return v * (1.f - p[0] * 0.5f);
      case WTE_WARP_BEND:
      // sin(2*pi*(t + Amount*sin(2*pi*t)*0.25))
        // The cycle arg can be negative near t = 0 for |Amount| > ~0.64
        // (t(1 - PI/2*|Amount|) < 0) -> wte_sinf.
        return wte_sinf(t + p[0] * osc_sinf(t) * 0.25f);
      case WTE_WARP_PWM:
      // frac(t) < Width ? v : -v
        return (fracf(t) < p[0]) ? v : -v;
      case WTE_WARP_ASYM:
        // JS: scaled / Math.max(1 + a, 1 - a). Math.max(1+a, 1-a) = 1+|a|
        // is ALWAYS >= 1, so the OLD 1e-3 floor was dead code; mirror JS
        // exactly (no clamp).
        {
          const float a = p[0];
          const float scaled = (v > 0.f) ? v * (1.f + a) : v * (1.f - a);
          const float m = (1.f + a > 1.f - a) ? (1.f + a) : (1.f - a);
          return scaled / m;
        }
      case WTE_WARP_FORMANT:
        return v * (1.f + p[0] * 0.5f);
      case WTE_WARP_SPECTRAL_TILT:
        return v * (1.f - p[1]) + v * (1.f - p[0] * 0.5f) * p[1];
      case WTE_WARP_RING_MOD:
        return v * (1.f - p[1] + p[1] * osc_sinf(p[0] * t));
      case WTE_WARP_ADDITIVE_SHAPE:
        {
          float additive = 0.f;
          for (uint8_t k = 0; k < 8; k++)
            additive += p[k] * osc_sinf((float)(k + 1) * t);
          return v * (1.f - p[8]) + (v + additive) * p[8];
        }
      case WTE_WARP_ADDITIVE_HI:
        {
          float additive = 0.f;
          for (uint8_t k = 0; k < 8; k++)
            additive += p[k] * osc_sinf((float)(k + 9) * t);
          return v * (1.f - p[8]) + (v + additive) * p[8];
        }
      case WTE_WARP_ADDITIVE_ULTRA:
        {
          // 15 harmonics k=17..31 (args positive — raw osc_sinf in cycles,
          // mirror of the JS golden `Math.sin(TAU * k * t)`).
          float additive = 0.f;
          for (uint8_t k = 0; k < 15; k++)
            additive += p[k] * osc_sinf((float)(k + 17) * t);
          return v * (1.f - p[15]) + (v + additive) * p[15];
        }
      default:
        return v;
    }
  }

// ---- combine (1:1 of combineSources in render.ts) ---------------------------
// Disabled source slots are already filtered out by the caller (they do not
// reach this function): `values` holds only the ENABLED sources (0..4 items).
  inline float combine_sources(const float *values, uint8_t count, uint8_t mode)
  {
    if (count == 0) return 0.f;
    if (count == 1) return values[0];
    switch (mode)
    {
      case WTE_COMBINE_SUM:
      {
        float s = 0.f;
        for (uint8_t i = 0; i < count; i++) s += values[i];
        return s;
      }
      case WTE_COMBINE_MULTIPLY:
      {
        float m = 1.f;
        for (uint8_t i = 0; i < count; i++) m *= values[i];
        return m;
      }
      case WTE_COMBINE_MIN:
      {
        float m = values[0];
        for (uint8_t i = 1; i < count; i++) if (values[i] < m) m = values[i];
        return m;
      }
      case WTE_COMBINE_MAX:
      {
        float m = values[0];
        for (uint8_t i = 1; i < count; i++) if (values[i] > m) m = values[i];
        return m;
      }
      case WTE_COMBINE_AM:
      // s0 * (0.5 + 0.5*s1)
        return (count >= 2) ? (values[0] * (0.5f + 0.5f * values[1])) : values[0];
      case WTE_COMBINE_WRAP:
      // Sum CAN be negative -> JS frac = x - floor(x) (wte_fracf), not the
      // truncation-only fracf.
      {
        float s = 0.f;
        for (uint8_t i = 0; i < count; i++) s += values[i];
        return 2.f * wte_fracf(s) - 1.f;
      }
      default:
        return values[0];
    }
  }

// ---- Main render (1:1 of renderWave in render.ts) ---------------------------
// Render ONE wave (WTEWaveDoc) into `row` of `points` samples in [-1, +1].
// frameIndex is the wave's index in the document (0..15) — it only feeds the
// Noise source's deterministic seed (seed = frameIndex*7919 + harmonic*131 +
// floor(t*256), exactly as in TS), so the Noise shape is stable per frame.
  inline void render_wave(const WTEWaveDoc &w, float *row, uint32_t points, uint32_t frameIndex)
  {
    for (uint32_t i = 0; i < points; i++)
    {
      const float t = (float)i / (float)(points - 1U);
      float srcVals[WTE_SOURCES_PER_WAVE];
      uint8_t n = 0;
      for (uint8_t s = 0; s < WTE_SOURCES_PER_WAVE; s++)
      {
        const WTESourceDoc &src = w.sources[s];
        if (!src.enabled) continue;
        float v;
        if (src.type == 19) // Noise (seeded, deterministic per frame/point)
        {
          // JS: seed = frameIndex*7919 + harmonic*131 (f64);
          //     rng  = mulberry32(seed + Math.floor(t*256))  with `>>> 0`
          // (ToUint32: trunc toward zero, mod 2^32). fi*7919 and
          // floor(t*256) are exact integers, so ONLY harmonic*131 can carry
          // a fraction, and ToUint32 truncates it (h=0.5 -> 65,
          // h=0.25 -> 32). The OLD code rounded h to the nearest int
          // ((uint32_t)(h + 0.5)) — wrong for every fractional h (h=0.5
          // gave 131, h=0.25 gave 0).
          const float fl = wte_floorf(t * 256.f); // == JS Math.floor(t*256)
          const double h131 = (double)src.harmonic * 131.0;
          const int32_t hPart = (h131 >= 0.0)
                                    ? static_cast<int32_t>(h131)
                                    : -static_cast<int32_t>(-h131);
          const int64_t seed64 = (int64_t)frameIndex * 7919 +
                                 (int64_t)fl + (int64_t)hPart;
          v = mulberry32f(static_cast<uint32_t>(seed64)) * 2.f - 1.f;
        }
        else if (src.type == WTE_SOURCE_TEETH)
        {
          // v4 Teeth (REPORT §24/§25): the per-peak bank — a sum of narrow
          // circular-Gaussian peaks, independent of (t, h, p). JS golden
          // (render.ts, f64 Math.exp): v = Σ_j amp_j·exp(−0.5·(d/σ_j)²)
          // with d the circular point distance to round(pos_j·(points−1)).
          // C++: wte_exp_neg_pos (committed wide-range fit, abs err ~3e-7,
          // returns 0 for argument ≥ 16 — beyond d ≈ 5.66σ where the
          // Gaussian is < 1.1e-7, below table noise).
          float acc = 0.f;
          const float n1 = (float)(points - 1U);
          for (uint32_t j = 0; j < WTE_TEETH_PEAKS; j++)
          {
            const float amp = src.teeth[3 * j + 2];
            if (amp == 0.f) continue;
            const float posF = src.teeth[3 * j] * n1;
            int32_t pos = (int32_t)(posF + 0.5f); // Math.round (posF >= 0)
            int32_t d = (int32_t)i - pos;
            if (d < 0) d = -d;
            if (d > (int32_t)points - d) d = (int32_t)points - d;
            const float sig = src.teeth[3 * j + 1];
            const float u = (float)d / sig;
            acc += amp * wte_exp_neg_pos(0.5f * u * u);
          }
          v = acc;
        }
        else
        {
          v = source_shape(src.type, t, src.harmonic, src.phase);
        }
        v = v * src.gain + src.bias;
        for (uint8_t k = 0; k < w.psr_cnt[s]; k++)
        {
          const WTEWarpDoc &wr = w.psr[s][k];
          if (!wr.enabled) continue;
          v = apply_warp(wr.type, t, v, wr);
        }
        srcVals[n++] = v;
      }
      float out = combine_sources(srcVals, n, w.combine);
      if (w.invert) out = -out;
      for (uint8_t k = 0; k < w.out_cnt; k++)
      {
        const WTEWarpDoc &wr = w.out[k];
        if (!wr.enabled) continue;
        out = apply_warp(wr.type, t, out, wr);
      }
      row[i] = clipf(out, -1.f, 1.f);
    }
  // Mirror: horizontal flip (t -> 1 - t), applied LAST (after the clip),
  // exactly as in render.ts.
    if (w.mirror)
    {
      for (uint32_t i = 0; i < points / 2U; i++)
      {
        const float tmp = row[i];
        row[i] = row[points - 1U - i];
        row[points - 1U - i] = tmp;
      }
    }
  }


} // namespace wte
