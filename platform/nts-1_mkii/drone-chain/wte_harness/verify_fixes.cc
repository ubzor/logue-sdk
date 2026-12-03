//
// File: verify_fixes.cc
//
// Host-side verification of the libm-free helpers committed in
// drone-osc/osc_wte_render.h (fastatanf kernel, wte_atan2f,
// wte_exp_neg_pos, wte_log2_1pt, wte_pow2frac, wte_powf, wte_floorf /
// wte_fracf) against the HOST libm (the f64 golden the JS render.ts uses:
// Math.atan / Math.atan2 / Math.exp / Math.pow / Math.floor).
//
// Prints the measured max|delta| for every helper — these numbers go into
// the Part 0b report ("committed coefficients + measured max|delta|").
//
// Build (host, with libm):
//   gcc  -O2 -I<common> -I<common/compress> -I<websim/dsp> \
//        -c <websim/dsp>/wavetable_lut.c -o wavetable_lut.o
//   g++  -O2 -std=c++17 -I<drone-osc> -I<common> -I<common/compress> \
//        -I<websim/dsp> verify_fixes.cc wavetable_lut.o -o verify_fixes
// (same include layout as build.sh for main.cc)
//
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>

#ifndef __EMSCRIPTEN__
#define __fixed_math_h  // suppress utils/fixed_math.h (host has no ARM SIMD)
#endif

#include "osc_api.h"
#include "osc_wte_doc.h"
#include "osc_wte_render.h"

static double worstSeen = 0.0;

static double worst(double a, double b)
{
  const double d = std::fabs(a - b);
  return (d > worstSeen) ? d : worstSeen;
}

#define CHECK_START() worstSeen = 0.0
#define CHECK_END(label) \
  do { \
    std::printf("%-58s max|delta| = %.3e\n", label, worstSeen); \
  } while (0)

int main()
{
  // --- fastatanf (full: clamp / |x|>1 / oddness / new kernel) -------------
  // "same f32 input" = both sides evaluated at the SAME f32 argument (the
  // f64 grid value cast down) — isolates the algorithm from the f32-vs-f64
  // phase-arg rounding that every WTE path has (documented "f32-arg /
  // bin-straddling" residual class, present in the JS golden too).
  CHECK_START();
  {
    const int N = 4000001;
    for (int i = 0; i < N; i++)
    {
      const double x = -4.0 + 8.0 * i / (N - 1);
      worstSeen = worst((double)wte::fastatanf((float)x),
                        std::atan((double)(float)x));
    }
  }
  CHECK_END("fastatanf [-4,4] vs atan (same f32 input)");

  CHECK_START();
  {
    const int N = 4000001;
    for (int i = 0; i < N; i++)
    {
      const double x = -4.0 + 8.0 * i / (N - 1);
      worstSeen = worst((double)wte::fastatanf((float)x), std::atan(x));
    }
  }
  CHECK_END("fastatanf [-4,4] vs atan (f64 grid, incl. f32-arg)");

  CHECK_START();
  {
    // sparse over the full clamp range (the |x|>1 identity dominates there)
    for (double x = -1000.0; x <= 1000.0; x += 0.001)
      worstSeen = worst((double)wte::fastatanf((float)x), std::atan(x));
  }
  CHECK_END("fastatanf [-1000,1000] sparse vs atan");

  // --- wte_atan2f -----------------------------------------------------------
  // Production range: WTE feeds it |ratio| <= 2/|cos|_lutmin ~ 82 (S-Curve /
  // Smooth Sq) and <= ~12 (Waveshape Atan). Full grid included for the
  // record; the corner region |y/x| > 1000 hits fastatanf's +/-1000 clamp
  // (atan2 within 1e-3 of the axis) — that bound is BY DESIGN (kept per
  // task: clamp +/-1000) and is never reached by WTE arguments.
  CHECK_START();
  {
    for (double y = -20.0; y <= 20.0; y += 0.01)
      for (double x = -20.0; x <= 20.0; x += 0.01)
        worstSeen = worst((double)wte::wte_atan2f((float)y, (float)x),
                          std::atan2(y, x));
  }
  CHECK_END("wte_atan2f grid [-20,20]^2 vs atan2 (incl. clamp region)");

  CHECK_START();
  {
    for (double y = -20.0; y <= 20.0; y += 0.01)
      for (double x = -20.0; x <= 20.0; x += 0.01)
      {
        if (std::fabs(x) > 1e-9 && std::fabs(y / x) > 100.0) continue;
        worstSeen = worst((double)wte::wte_atan2f((float)y, (float)x),
                          std::atan2(y, x));
      }
  }
  CHECK_END("wte_atan2f grid, |y/x| <= 100 (WTE production range)");

  // --- wte_exp_neg_pos ------------------------------------------------------
  CHECK_START();
  {
    const int N = 1800001;
    for (int i = 0; i < N; i++)
    {
      const double x = 18.0 * i / (N - 1);
      worstSeen = worst((double)wte::wte_exp_neg_pos((float)x),
                        std::exp(-x));
    }
  }
  CHECK_END("wte_exp_neg_pos [0,18] vs exp(-x)");

  // --- wte_log2_1pt ---------------------------------------------------------
  CHECK_START();
  {
    const int N = 2000001;
    for (int i = 0; i < N; i++)
    {
      const double t = i / (double)N; // [0, 1)
      worstSeen = worst((double)wte::wte_log2_1pt((float)t),
                        std::log2(1.0 + t));
    }
  }
  CHECK_END("wte_log2_1pt [0,1) vs log2(1+t)");

  // --- wte_pow2frac ---------------------------------------------------------
  CHECK_START();
  {
    const int N = 2000001;
    for (int i = 0; i < N; i++)
    {
      const double f = i / (double)(N - 1);
      worstSeen = worst((double)wte::wte_pow2frac((float)f),
                        std::pow(2.0, f));
    }
  }
  CHECK_END("wte_pow2frac [0,1] vs 2^f");

  // --- wte_powf --------------------------------------------------------------
  // WTE production range: x in [0, 2] (|v|, u*2, (1-u)*2 with u in [0,1)),
  // p in {0.3, 0.5, 3, 8} (sources) + {0, 1, 2} (Exponent warp, bounded by
  // the param range) + a variable sweep.
  CHECK_START();
  {
    const double pset[] = {0.0, 0.3, 0.5, 1.0, 2.0, 3.0, 8.0};
    for (double p : pset)
    {
      for (double x = 0.0; x <= 2.0; x += 0.00001)
        worstSeen = worst((double)wte::wte_powf((float)x, (float)p),
                          std::pow(x, p));
      for (double p2 = 0.0; p2 <= 8.0; p2 += 0.1)
        for (double x2 = 0.0; x2 <= 2.0; x2 += 0.001)
          worstSeen = worst((double)wte::wte_powf((float)x2, (float)p2),
                            std::pow(x2, p2));
    }
  }
  CHECK_END("wte_powf x in [0,2], p in {0,.3,.5,1,2,3,8}+sweep vs pow");

  CHECK_START();
  {
    const double pset[] = {0.0, 0.3, 0.5, 1.0, 2.0, 3.0, 8.0};
    for (double p : pset)
      for (double xd = 0.0; xd <= 2.0; xd += 0.00001)
      {
        const float x = (float)xd;
        worstSeen = worst((double)wte::wte_powf(x, (float)p),
                          std::pow((double)x, p));
      }
  }
  CHECK_END("wte_powf x in [0,2] SAME f32 INPUT (algorithm only) vs pow");

  CHECK_START();
  {
    // extended range (f32 result saturates at u = p*log2(x) > 125 -> ~FLT_MAX
    // while the f64 JS golden stays finite — an inherent f32-vs-f64 range
    // limit, out of WTE parameter space; reported for the record only)
    const double pset2[] = {1.0, 3.0, 8.0};
    for (double p : pset2)
      for (int i = 0; i < 100000; i++)
      {
        const double x = 65536.0 * std::pow((double)i / 99999.0, 3.0);
        worstSeen = worst((double)wte::wte_powf((float)x, (float)p),
                          std::pow(x, p));
      }
  }
  CHECK_END("wte_powf EXTENDED x in [0,65536] (f32 range limit, record)");

  // --- wte_floorf / wte_fracf -------------------------------------------------
  CHECK_START();
  {
    for (double x = -50.0; x <= 50.0; x += 0.0001)
    {
      worstSeen = std::fmax(worstSeen,
                            std::fabs((double)wte::wte_floorf((float)x) -
                                     std::floor(x)));
      worstSeen = std::fmax(worstSeen,
                            std::fabs((double)wte::wte_fracf((float)x) -
                                     (x - std::floor(x))));
    }
  }
  CHECK_END("wte_floorf / wte_fracf [-50,50] vs floor/frac");

  return 0;
}
