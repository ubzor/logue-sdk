#!/usr/bin/env python3
"""
sweep.py — the Part-0b FULL 3-way WTE sweep.

Every recipe is:
  1. ENCODED by make_packet.py (q8/q12 exactly like wte_compress.ts,
     5-bit source type = SOURCE_TYPES index — the line-233 fix),
  2. DECODED by the PRODUCTION C++ decoder (wte_harness --packet b64:...,
     i.e. magic/version/crc/raw-deflate/bitstream of osc_wte_wire.h),
  3. rendered by the C++ renderer (osc_wte_render.h, frame 0, float row),
  4. compared against the JS GOLDEN (render.ts makeWavetable on the
     dequantized config, f64) via the esbuild bundle (one node run).

Threshold: max|C++ - JS| <= 5e-4  ->  PASS
RESIDUAL (not FAIL, per task spec):
  - an ACTIVE Waveshape warp in mode 'Tahn'          -> cap 3e-2
    (fastertanh2f is explicitly do-NOT-fix; documented residual)
  - an ACTIVE Bitcrush warp with dequant Bits <= 4   -> cap 2^(1-bits)+5e-4
  - an active 'Bit Crush' SOURCE (16 levels)         -> cap 2^-3 + 5e-4
    (both level-straddle: C++ v_f32 and JS v_f64 can round to adjacent
     quantization levels — the documented f32-arg/bin-straddling class)
Anything above its cap -> FAIL (triage: formula bug = in-scope fix;
intrinsic = document).

Outputs:
  <out>            — full log: per-recipe lines + category summary
  stdout           — category summary + overall

Usage:
  python3 sweep.py [--tag before|after] [--out PATH]
  (default out: sweep_results.txt; with --tag before: sweep_results_before.txt)
"""

import json
import math
import os
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

from make_packet import (  # noqa: E402
    SOURCE_TYPES, WARP_TYPE_ORDER, COMBINE_ORDER,
    TEETH_SIG_GRID, TEETH_PEAKS,
    make_packet_from_recipe, run_harness,
)

HARN = os.path.join(HERE, "wte_harness")
BUNDLE = os.path.join(HERE, "sweep_js.bundle.mjs")
APP = "/var/www/logue-sdk/websim/app"

THRESH = 5e-4
TAHN_CAP = 3e-2


# ---------------------------------------------------------------------------
# recipe helpers
# ---------------------------------------------------------------------------

def src(type, h, p, g=1.0, b=0.0, warps=None):
    d = {"type": type, "h": h, "p": p, "g": g, "b": b}
    if warps:
        d["warps"] = warps
    return d


def warp(type, params, enabled=True):
    return {"type": type, "enabled": enabled, "params": params}


def wave(sources, combine="Sum", invert=False, mirror=False, out=None):
    return {
        "combine": combine, "invert": invert, "mirror": mirror,
        "sources": sources, "out": out or [],
    }


def make_recipes():
    R = []  # (id, category, recipe)

    # c.1 — every source type x harmonic x phase (300)
    for type in SOURCE_TYPES:
        for h in (0.25, 0.5, 1.0, 2.0, 4.0):
            for p in (0.0, 0.5):
                R.append((
                    f"c1_{type}_h{h:g}_p{p:g}", f"src:{type}",
                    wave([src(type, h, p)]),
                ))

    # c.2 — every warp x param sets, on a Sine h=1 source (46)
    SETS = {
        'Wavefold': [{'Gain': 1, 'Bias': 0}, {'Gain': 4, 'Bias': 1},
                     {'Gain': 0.5, 'Bias': -0.75}],
        'Hard Sync': [{'Ratio': 1}, {'Ratio': 2.5}, {'Ratio': 0.5}],
        'FM': [{'Ratio': 1, 'Index': 0.5}, {'Ratio': 2, 'Index': 2},
               {'Ratio': 4, 'Index': 4}],
        'Waveshape': [{'Mode': m, 'Drive': d}
                      for m in ('Tahn', 'Atan', 'Cubic', 'Sin')
                      for d in (0.5, 2.0)],
        'Bitcrush': [{'Bits': b, 'Rate': 1} for b in (3, 4, 8, 16)],
        'Exponent': [{'Power': p} for p in (1.0, 0.5, 3.0, 8.0)],
        'CZ Reso': [{'Reso': 0.5, 'Window': 'Saw'},
                    {'Reso': 1, 'Window': 'Tri'},
                    {'Reso': 0, 'Window': 'Trap'}],
        'Bend': [{'Amount': 0}, {'Amount': 0.5}, {'Amount': -0.5}],
        'PWM': [{'Width': 0.5}, {'Width': 0.25}, {'Width': 0.9}],
        'Asym': [{'Amount': 0}, {'Amount': 0.75}, {'Amount': -0.75}],
        'Formant': [{'Shift': 0}, {'Shift': 1}, {'Shift': -1}],
        'Spectral Tilt': [{'Tilt': 0.5, 'Mix': 1}, {'Tilt': 0, 'Mix': 1},
                          {'Tilt': 2, 'Mix': 0.5}],
        'Ring Mod': [{'Freq': 1, 'Depth': 1}, {'Freq': 2, 'Depth': 0.5},
                     {'Freq': 0.5, 'Depth': 0.25}],
        'Additive Shape': [
            {'Mix': 0.5},
            {'Mix': 0.8, '1': 0.5, '3': -0.25, '5': 0.125},
            {'Mix': 0.5, '2': 0.75, '4': -0.5, '6': 0.25},
        ],
        'Additive Hi': [
            {'Mix': 0.5},
            {'Mix': 0.8, '9': 0.5, '11': -0.25, '13': 0.125},
            {'Mix': 0.5, '10': 0.75, '12': -0.5, '14': 0.25},
        ],
        'Additive Ultra': [
            {'Mix': 0.5},
            {'Mix': 0.8, '17': 0.5, '19': -0.25, '21': 0.125},
            {'Mix': 0.5, '18': 0.75, '20': -0.5, '22': 0.25},
        ],
    }
    for wtype in WARP_TYPE_ORDER:
        for i, params in enumerate(SETS[wtype]):
            R.append((
                f"c2_{wtype}_{i}", f"warp:{wtype}",
                wave([src('Sine', 1.0, 0.0, warps=[warp(wtype, params)])]),
            ))

    # c.3 — multi-source x combine x modifiers (48)
    pairs = [
        [src('Sine', 1.0, 0.0), src('Triangle', 1.0, 0.25)],
        [src('Sine', 1.0, 0.0), src('Saw', 0.5, 0.0)],
        [src('Sine', 1.0, 0.0), src('Square', 2.0, 0.25)],
        [src('Saw', 0.5, 0.0), src('Square', 2.0, 0.5)],
    ]
    for pi, pair in enumerate(pairs):
        for c in COMBINE_ORDER:
            R.append((f"c3_2src_{pi}_{c}", f"multi2:{c}", wave(pair, c)))
    for c in COMBINE_ORDER:
        R.append((f"c3_2src_inv_{c}", "multi2-invert",
                  wave(pairs[0], c, invert=True)))
        R.append((f"c3_2src_mir_{c}", "multi2-mirror",
                  wave(pairs[1], c, mirror=True)))
    triple = [src('Sine', 1.0, 0.0), src('Triangle', 1.0, 0.25),
              src('Saw', 0.5, 0.0)]
    quad = triple + [src('Square', 2.0, 0.5)]
    for c in COMBINE_ORDER:
        R.append((f"c3_3src_{c}", "multi3", wave(triple, c)))
        R.append((f"c3_4src_{c}", "multi4", wave(quad, c)))

    # c.4 — complex combos (12)
    R += [
        ("c4_wavefold_bitcrush_wrap_exp", "complex",
         wave([src('Sine', 1.0, 0.0, warps=[warp('Wavefold', {'Gain': 2})]),
               src('Saw', 1.0, 0.0, warps=[warp('Bitcrush', {'Bits': 3})])],
              'Wrap', invert=True,
              out=[warp('Exponent', {'Power': 2})])),
        ("c4_wavefold_bitcrush4_tahn", "complex",
         wave([src('Sine', 1.0, 0.0, warps=[warp('Wavefold', {'Gain': 1.5})]),
               src('Sine', 2.0, 0.25, warps=[warp('Bitcrush', {'Bits': 4})])],
              'Multiply',
              out=[warp('Waveshape', {'Mode': 'Tahn', 'Drive': 2})])),
        ("c4_sharkfin_atan_mir", "complex",
         wave([src('Sharkfin', 1.0, 0.0)], 'Sum', mirror=True,
              out=[warp('Waveshape', {'Mode': 'Atan', 'Drive': 2})])),
        ("c4_twobumps_exp05", "complex",
         wave([src('Two Bumps', 1.0, 0.0)], 'Sum',
              out=[warp('Exponent', {'Power': 0.5})])),
        ("c4_scurve_smoothsq_atan", "complex",
         wave([src('S-Curve', 1.0, 0.0), src('Smooth Sq', 1.0, 0.25)],
              'Sum', out=[warp('Waveshape', {'Mode': 'Atan', 'Drive': 1})])),
        ("c4_stairs_tahn", "complex",
         wave([src('Stairs', 1.0, 0.0)], 'Sum',
              out=[warp('Waveshape', {'Mode': 'Tahn', 'Drive': 1})])),
        ("c4_noise2_wavefold", "complex",
         wave([src('Noise', 1.0, 0.0), src('Noise', 0.5, 0.0)], 'Sum',
              out=[warp('Wavefold', {'Gain': 1.5})])),
        ("c4_bitcrushsrc_wavefold", "complex",
         wave([src('Bit Crush', 1.0, 0.0)], 'Sum',
              out=[warp('Wavefold', {'Gain': 2, 'Bias': 0.5})])),
        ("c4_spike_pinch_tilt", "complex",
         wave([src('Spike', 1.0, 0.0), src('Pinch', 1.0, 0.0)], 'Max',
              out=[warp('Spectral Tilt', {'Tilt': 1.5, 'Mix': 1})])),
        ("c4_wavepkt_fmsine_am_inv", "complex",
         wave([src('Wave Pkt', 1.0, 0.0), src('FM Sine', 1.0, 0.0)],
              'AM', invert=True)),
        ("c4_triangle_exp8_bitcrush2", "complex",
         wave([src('Triangle', 1.0, 0.0,
                   warps=[warp('Exponent', {'Power': 8})])], 'Sum',
              out=[warp('Bitcrush', {'Bits': 2})])),
        ("c4_sine_sub_sinsq_ringmod", "complex",
         wave([src('Sine', 0.25, 0.0,
                   warps=[warp('Waveshape', {'Mode': 'Sin', 'Drive': 0.5})])],
              'Sum', mirror=True,
              out=[warp('Ring Mod', {'Freq': 2, 'Depth': 0.5})])),
        # Additive Shape + Additive Hi chained = the full 16-harmonic stack
        ("c4_additive16_chained", "complex",
         wave([src('Sine', 1.0, 0.0)], 'Sum',
              out=[warp('Additive Shape',
                        {'Mix': 1, '1': 0.5, '2': -0.3, '3': 0.2, '4': -0.1}),
                   warp('Additive Hi',
                        {'Mix': 1, '9': 0.3, '10': -0.2, '11': 0.15, '12': -0.1})])),
        ("c4_additive16_on_saw", "complex",
         wave([src('Saw', 1.0, 0.25)], 'Sum',
              out=[warp('Additive Hi',
                        {'Mix': 0.7, '9': 0.4, '13': -0.3, '16': 0.2})])),
        # Shape + Hi + Ultra chained = the full 32-harmonic stack (v2)
        ("c4_additive32_chained", "complex",
         wave([src('Sine', 1.0, 0.0)], 'Sum',
              out=[warp('Additive Shape',
                        {'Mix': 1, '1': 0.5, '2': -0.3, '3': 0.2, '4': -0.1}),
                   warp('Additive Hi',
                        {'Mix': 1, '9': 0.3, '10': -0.2, '11': 0.15, '12': -0.1}),
                   warp('Additive Ultra',
                        {'Mix': 1, '17': 0.25, '19': -0.15, '23': 0.1, '31': -0.05})])),
        # All-defaults Ultra = exact identity (v2 default-omission path)
        ("c4_additive_ultra_defaults", "complex",
         wave([src('Sine', 1.0, 0.0)], 'Sum',
              out=[warp('Additive Ultra', {'Mix': 0.5})])),
    ]

    # c.5 — v3 multi-voice (source counts 5/6/8). The wire now carries a
    # packed 4-bit count, so slots 4..7 must round-trip: distinct shapes +
    # per-source warps PAST slot 3 (Bend on src4, Formant on src7). Gains are
    # modest so the accumulated sine-LUT error (sum(g)*7.6e-5 worst-case) stays
    # under THRESH=5e-4: sum(g) ~= 1.65 -> ~1.3e-4.
    base5 = [
        src('Sine', 0.25, 0.0, 0.30),
        src('Triangle', 0.5, 0.125, 0.25),
        src('Saw', 1.0, 0.25, 0.25),
        src('Square', 2.0, 0.375, 0.20),
        src('Pulse', 3.0, 0.5, 0.20, warps=[warp('Bend', {'Amount': 0.5})]),
    ]
    base6 = base5 + [src('Half Sine', 4.0, 0.625, 0.20)]
    base8 = base6 + [
        src('Parabola', 6.0, 0.75, 0.15),
        src('Ring Sine', 8.0, 0.875, 0.10, warps=[warp('Formant', {'Shift': 0.5})]),
    ]
    for c in ('Sum', 'Max'):
        R.append((f"c5_5src_{c}", "multi5", wave(base5, c)))
        R.append((f"c5_6src_{c}", "multi6", wave(base6, c)))
        R.append((f"c5_8src_{c}", "multi8", wave(base8, c)))

    # c.6 — the Teeth source (type 30, wire v4): a per-peak Gaussian bank.
    # h/p are ignored by the renderer (v = Σ amp_j·exp(−0.5·(d/σ_j)²)), so
    # every teeth recipe sets h=1 p=0 g=1 b=0 (identity post-processing).
    # The 24-bit default-omission mask is the v4 round-trip under test.
    def tp(pos, width, amp):
        return {"pos": pos, "width": width, "amp": amp}

    def teeth_src(peaks):
        return {"type": "Teeth", "h": 1.0, "p": 0.0, "g": 1.0, "b": 0.0,
                "teeth": peaks}

    # all 8 peaks OFF — default-omission: the 24-bit mask is 0, no values.
    R.append(("c6_teeth_all_off", "teeth",
              wave([teeth_src([tp(0.0, TEETH_SIG_GRID[3], 0.0)] * TEETH_PEAKS)])))
    # one peak: pos 0.25, default width (idx 3, σ=1.0), amp 0.7.
    R.append(("c6_teeth_single", "teeth",
              wave([teeth_src([tp(0.25, TEETH_SIG_GRID[3], 0.7)]
                              + [tp(0.0, TEETH_SIG_GRID[3], 0.0)] * 7)])))
    # three peaks: non-default widths, one negative amp.
    R.append(("c6_teeth_three", "teeth",
              wave([teeth_src([tp(0.10, TEETH_SIG_GRID[1], 0.6),
                               tp(0.50, TEETH_SIG_GRID[4], -0.4),
                               tp(0.90, TEETH_SIG_GRID[7], 0.5),
                               tp(0.0, TEETH_SIG_GRID[3], 0.0)] * 2)])))
    # a peak straddling the period boundary (pos near 0) — circular wrap.
    R.append(("c6_teeth_wrap", "teeth",
              wave([teeth_src([tp(0.02, TEETH_SIG_GRID[5], 0.9),
                               tp(0.0, TEETH_SIG_GRID[3], 0.0)] * 4)])))
    # all 8 peaks non-default — worst-case teeth bits (24-bit mask all set).
    R.append(("c6_teeth_8full", "teeth",
              wave([teeth_src([
                  tp(0.05, TEETH_SIG_GRID[0], 0.3), tp(0.17, TEETH_SIG_GRID[1], -0.3),
                  tp(0.29, TEETH_SIG_GRID[2], 0.4), tp(0.41, TEETH_SIG_GRID[3], -0.4),
                  tp(0.53, TEETH_SIG_GRID[4], 0.5), tp(0.65, TEETH_SIG_GRID[5], -0.5),
                  tp(0.77, TEETH_SIG_GRID[6], 0.6), tp(0.89, TEETH_SIG_GRID[8], -0.6),
              ])])))
    # Teeth + a classic source + an output warp — mixed in one wave.
    R.append(("c6_teeth_mixed", "teeth",
              wave([teeth_src([tp(0.25, TEETH_SIG_GRID[3], 0.7),
                               tp(0.75, TEETH_SIG_GRID[1], -0.4),
                               tp(0.0, TEETH_SIG_GRID[3], 0.0)] * 2),
                    src('Sine', 1.0, 0.0)], 'Sum',
                   out=[warp('Waveshape', {'Mode': 'Atan', 'Drive': 1})])))

    return R


# ---------------------------------------------------------------------------
# residual caps (from the DEQUANTIZED recipe — what both sides actually render)
# ---------------------------------------------------------------------------

# Conservative bound for the documented LUT-sine residual (osc_sinf is a
# 129-entry half-wave LUT: max|error| ~ 7.6e-5; 1.5e-4 = 2x margin). LUT
# errors get AMPLIFIED by the local gain of whatever formula nests the LUT:
#   FM warp:      out = sin(2*pi*(t + Index*sin_LUT(Ratio*t)))
#                 -> gain = Index * TAU            (worst 4 * 6.2832 ~ 25)
#   Exponent p:   out = sign(v) * |v|^p, v = LUT-sin + e
#                 -> gain = p (derivative at |v| = 1)
# These are INTRINSIC (the JS golden uses exact sin/pow; the device LUT is a
# do-NOT-touch documented approximation) -> RESIDUAL, not FAIL.
LUT_ERR = 1.5e-4
TAU = 2.0 * math.pi


def recipe_caps(dq_wave):
    caps = []
    warp_lists = list(dq_wave['perSourceWarp']) + [dq_wave['outputWarp']]
    for wl in warp_lists:
        for w in wl:
            if not w.get('enabled', True):
                continue
            if w['type'] == 'Waveshape' and w['params'].get('Mode') == 'Tahn':
                caps.append(('Waveshape-Tahn (fastertanh2f, do-not-fix)',
                             TAHN_CAP))
            if w['type'] == 'Bitcrush' and w['params'].get('Bits', 8) <= 4.5:
                b = float(w['params']['Bits'])
                caps.append((f"Bitcrush bits={b:g} (level-straddle)",
                             2.0 ** (1.0 - b) + THRESH))
            if w['type'] == 'FM':
                idx = float(w['params'].get('Index', 0.5))
                if idx > 1e-9:
                    caps.append(
                        (f"FM LUT-amplified (Index={idx:g} -> gain "
                         f"{idx * TAU:.1f} x {LUT_ERR:g} LUT err)",
                         THRESH + idx * TAU * LUT_ERR))
            if w['type'] == 'Exponent':
                p = float(w['params'].get('Power', 1.0))
                if p > 1.0 + 1e-9:
                    caps.append(
                        (f"Exponent LUT-amplified (Power={p:g} -> gain "
                         f"{p:g} x {LUT_ERR:g} LUT err)",
                         THRESH + p * LUT_ERR))
    for s in dq_wave['sources']:
        if s.get('enabled') and s['type'] == 'Bit Crush':
            caps.append(("'Bit Crush' source (level-straddle)",
                         2.0 ** -3 + THRESH))
    return caps


# ---------------------------------------------------------------------------
# JS golden
# ---------------------------------------------------------------------------

def ensure_bundle():
    # Rebuild if the bundle is missing OR STALE: the entry OR any TS source
    # it transitively imports (render.ts, types.ts — the golden semantics)
    # is newer. The entry's mtime alone is a trap: editing render.ts does not
    # touch the entry, and a stale bundle silently renders the OLD golden.
    deps = [
        os.path.join(HERE, "sweep_js_entry.ts"),
        os.path.join(APP, "src/lib/wavetable/render.ts"),
        os.path.join(APP, "src/lib/editor/types.ts"),
    ]
    if os.path.exists(BUNDLE) and all(
        os.path.exists(d) and os.path.getmtime(d) <= os.path.getmtime(BUNDLE)
        for d in deps):
        return
    entry = deps[0]
    subprocess.run(
        [os.path.join(APP, "node_modules", ".bin", "esbuild"),
         entry, "--bundle", "--platform=node", "--format=esm",
         f"--outfile={BUNDLE}"],
        cwd=APP, check=True, capture_output=True, text=True)
    print(f"[sweep] built {BUNDLE}")


def run_js(docs):
    ensure_bundle()
    in_path = os.path.join(HERE, "_sweep_in.json")
    out_path = os.path.join(HERE, "_sweep_out.json")
    with open(in_path, "w") as f:
        json.dump(docs, f)
    subprocess.run(["node", BUNDLE, in_path, out_path],
                   check=True, capture_output=True, text=True, timeout=600)
    with open(out_path) as f:
        return json.load(f)


# ---------------------------------------------------------------------------
# main
# ---------------------------------------------------------------------------

def main():
    args = sys.argv[1:]
    tag = None
    out_path = os.path.join(HERE, "sweep_results.txt")
    i = 0
    while i < len(args):
        if args[i] == "--tag":
            tag = args[i + 1]
            out_path = os.path.join(HERE, f"sweep_results_{tag}.txt")
            i += 2
        elif args[i] == "--out":
            out_path = args[i + 1]
            i += 2
        else:
            i += 1
    if tag and out_path == os.path.join(HERE, "sweep_results.txt"):
        out_path = os.path.join(HERE, f"sweep_results_{tag}.txt")

    recipes = make_recipes()
    print(f"[sweep] {len(recipes)} recipes; C++ = {HARN}")

    # ---- encode + C++ render ------------------------------------------------
    cpp_rows, dq_docs, errors = [], [], []
    t0 = time.time()
    for rid, cat, recipe in recipes:
        try:
            pkt, compact, dq = make_packet_from_recipe(recipe)
            frame16, frow = run_harness(HARN, pkt)
            # The JS golden (renderWave) CLIPS each row to [-1, 1], and the
            # production device clips too (WteTable::regen clamps to the
            # int16 range). The harness "float" row is the PRE-clip
            # intermediate, so clip it here to compare like-for-like.
            # (Recipes whose natural range stays inside [-1, 1] are
            # unaffected — all pre-Additive-Hi recipes did.)
            cpp_rows.append([max(-1.0, min(1.0, v)) for v in frow])
            dq_docs.append(dq)
        except Exception as e:  # noqa: BLE001
            errors.append((rid, repr(e)))
            cpp_rows.append(None)
            dq_docs.append(None)
    print(f"[sweep] C++ done in {time.time() - t0:.1f}s "
          f"({len(errors)} errors)")

    # ---- JS golden (single node run) -----------------------------------------
    ok_ids = [r for r, d, e in zip(recipes, dq_docs, errors) if d]
    js_tables = run_js([d for d in dq_docs if d])
    js_by_idx = {}
    k = 0
    for i, d in enumerate(dq_docs):
        if d:
            js_by_idx[i] = js_tables[k]
            k += 1

    # ---- compare -------------------------------------------------------------
    lines = []
    lines.append("# WTE 3-way sweep — C++ (production decoder+renderer) vs "
                 "JS golden (render.ts, f64)")
    lines.append(f"# tag={tag or 'unspecified'}  date={time.strftime('%Y-%m-%d %H:%M:%S')}")
    lines.append(f"# threshold {THRESH:g}; RESIDUAL caps: Waveshape-Tahn "
                 f"{TAHN_CAP:g}; Bitcrush(bits<=4) 2^(1-bits)+{THRESH:g}; "
                 f"'Bit Crush' source 2^-3+{THRESH:g}")
    lines.append(f"# recipes: {len(recipes)}; encode/harness errors: {len(errors)}")
    for rid, e in errors:
        lines.append(f"# ERROR {rid}: {e}")
    lines.append("")
    lines.append(f"{'id':<44} {'max|d|':>10} {'worst':>5}  status")
    cat_stats = {}
    n_pass = n_res = n_fail = 0
    for i, (rid, cat, recipe) in enumerate(recipes):
        if cpp_rows[i] is None:
            lines.append(f"{rid:<44} {'-':>10} {'-':>5}  ERROR")
            continue
        js_row = js_by_idx[i][0]  # wave 0
        maxd, wi = 0.0, 0
        for j in range(256):
            d = abs(cpp_rows[i][j] - js_row[j])
            if d > maxd:
                maxd, wi = d, j
        caps = recipe_caps(dq_docs[i][0])
        cap = max([THRESH] + [c for _, c in caps])
        if maxd <= THRESH:
            status = "PASS"
            n_pass += 1
        elif maxd <= cap:
            reasons = ", ".join(n for n, c in caps if c >= maxd - 1e-12) or caps[0][0]
            status = f"RESIDUAL ({reasons})"
            n_res += 1
        else:
            status = "FAIL"
            n_fail += 1
        lines.append(f"{rid:<44} {maxd:>10.3e} {wi:>5d}  {status}")
        cs = cat_stats.setdefault(cat, [0, 0.0, 0, 0, 0])
        cs[0] += 1
        cs[1] = max(cs[1], maxd)
        if status == "PASS":
            cs[2] += 1
        elif status.startswith("RESIDUAL"):
            cs[3] += 1
        else:
            cs[4] += 1

    lines.append("")
    lines.append("=== category summary ===")
    lines.append(f"{'category':<26} {'n':>4} {'max|d|':>10} "
                 f"{'PASS':>5} {'RESID':>6} {'FAIL':>5}")
    for cat in sorted(cat_stats):
        n, md, p, r, fl = cat_stats[cat]
        lines.append(f"{cat:<26} {n:>4d} {md:>10.3e} {p:>5d} {r:>6d} {fl:>5d}")
    lines.append("")
    lines.append(f"TOTAL {len(recipes) - len(errors):>4d}               "
                 f"{n_pass:>5d} {n_res:>6d} {n_fail:>5d}")

    with open(out_path, "w") as f:
        f.write("\n".join(lines) + "\n")
    print("\n".join(lines[-(len(cat_stats) + 6):]))
    print(f"[sweep] log -> {out_path}")
    return 1 if (n_fail or errors) else 0


if __name__ == "__main__":
    sys.exit(main())
