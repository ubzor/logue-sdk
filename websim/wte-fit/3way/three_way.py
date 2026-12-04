#!/usr/bin/env python3
"""
three_way.py — 3-way cross-check: Rust --render (quantized) vs JS renderWave
(snapped) vs C++ wte_harness --packet (wire-decoded, float32 + LUT sine).

Packet layout mirrors `wte_wire_encode` in
platform/nts-1_mkii/drone-osc/osc_wte_wire.h EXACTLY (11-byte header,
crc32 of the compact stream, raw-deflate, MSB-first bitstream). Deliberate
deviation from the buggy web encoder (wte_compress.ts): the 5-bit source-type
field is the index into SOURCE_TYPES (what the C++ decoder expects), NOT the
warpTypeIdx(src.type) quirk. Warp params are ALWAYS transmitted (mask bit set
for every catalog param) so the decoder never falls back to the raw catalog
default — the decoded values are then exactly the wire-dequantized recipe
values.

Quantization is done in float32 (like the C++ encoder/decoder).

Usage:
    python3 three_way.py <recipe.json>...     # one or more fit-result /
                                              # WaveConfig files (wave =
                                              # the "config" object)
    python3 three_way.py --selfcheck          # build the hand-crafted
                                              # wire-clean recipes + run

Thresholds:  Rust<->JS  max|Δ| < 1e-9 ;  C++ vs either  max|Δ| <= 5e-4.
"""

import json
import math
import os
import struct
import subprocess
import sys
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
CLI = os.path.join(ROOT, "websim", "wte-fit", "target", "release", "wtefit-cli")
HARNESS = os.path.join(
    ROOT, "platform", "nts-1_mkii", "drone-chain", "wte_harness", "wte_harness")
JSRENDER = os.path.join(HERE, "jsrender.mjs")

TOL_RUST_JS = 1e-9
TOL_CPP = 5e-4

# ---------------------------------------------------------------------------
# catalogs (must mirror types.ts / osc_wte_doc.h order == wire type ids)
# ---------------------------------------------------------------------------

SOURCE_TYPES = [
    "Sine", "Triangle", "Saw", "Square", "Pulse", "Half Sine", "Parabola",
    "Bell", "S-Curve", "Trapezoid", "Stairs", "Sine²", "FM Sine", "Sinc",
    "Chirp", "Wave Pkt", "Smooth Sq", "Sharkfin", "Spike", "Noise", "Cubed",
    "Two Bumps", "Folded", "Asym Tri", "Pinch", "PD Sine", "Organ",
    "Sync Saw", "Bit Crush", "Ring Sine", "Teeth",
]
# Teeth source (type 30, wire v4) — MIRROR of types.ts / osc_wte_doc.h.
TEETH_PEAKS = 8
TEETH_SIG_GRID = [0.3, 0.5, 0.75, 1.0, 1.5, 2.2, 3.5, 5.6, 9.0]
TEETH_SIG_DEFAULT = 3  # sigma = 1.0
TEETH_TYPE_IDX = SOURCE_TYPES.index("Teeth")


def teeth_width_idx(sig: float) -> int:
    """Index of the FIRST grid value >= sig (exact grid values map to
    themselves; midpoints round up; below -> 0, above -> last)."""
    for i in range(len(TEETH_SIG_GRID)):
        if sig <= TEETH_SIG_GRID[i]:
            return i
    return len(TEETH_SIG_GRID) - 1
WARP_TYPES = [
    "Wavefold", "Hard Sync", "FM", "Waveshape", "Bitcrush", "Exponent",
    "CZ Reso", "Bend", "PWM", "Asym", "Formant", "Spectral Tilt", "Ring Mod",
    "Additive Shape", "Additive Hi", "Additive Ultra",
]
COMBINE_MODES = ["Sum", "Multiply", "Min", "Max", "AM", "Wrap"]
WAVESHAPE_MODES = ["Tahn", "Atan", "Cubic", "Sin"]
CZ_WINDOWS = ["Saw", "Tri", "Trap"]

# WARP_META: type -> list of (key, kind, lo, hi, def) — mirrors types.ts
WARP_META = {
    "Wavefold": [("Gain", "n", 0, 4, 1), ("Bias", "n", -1, 1, 0)],
    "Hard Sync": [("Ratio", "n", 0, 4, 1)],
    "FM": [("Ratio", "n", 0, 8, 1), ("Index", "n", 0, 4, 0.5)],
    "Waveshape": [("Mode", "mode", 0, 4, 0), ("Drive", "n", 0, 4, 1)],
    "Bitcrush": [("Bits", "n", 1, 16, 8), ("Rate", "n", 0, 1, 1)],
    "Exponent": [("Power", "n", 0.1, 8, 1)],
    "CZ Reso": [("Reso", "n", 0, 1, 0.5), ("Window", "window", 0, 2, 0)],
    "Bend": [("Amount", "n", -1, 1, 0)],
    "PWM": [("Width", "n", 0, 1, 0.5)],
    "Asym": [("Amount", "n", -1, 1, 0)],
    "Formant": [("Shift", "n", -1, 1, 0)],
    "Spectral Tilt": [("Tilt", "n", 0, 2, 0.5), ("Mix", "n", 0, 1, 1)],
    "Ring Mod": [("Freq", "n", 0, 8, 1), ("Depth", "n", 0, 1, 1)],
    "Additive Shape": [(f"{k}", "n", -1, 1, 0) for k in range(1, 9)]
                      + [("Mix", "n", 0, 1, 0.5)],
    "Additive Hi": [(f"{k}", "n", -1, 1, 0) for k in range(9, 17)]
                    + [("Mix", "n", 0, 1, 0.5)],
    "Additive Ultra": [(f"{k}", "n", -1, 1, 0) for k in range(17, 32)]
                       + [("Mix", "n", 0, 1, 0.5)],
}

# ---------------------------------------------------------------------------
# float32-exact quantization (mirrors the C++ arithmetic)
# ---------------------------------------------------------------------------

def f32(x):
    return struct.unpack("f", struct.pack("f", x))[0]

def clamp(v, lo, hi):
    return max(lo, min(hi, v))

def q8_harmonic(v):
    return int(f32(clamp(v, 0.0, 16.0) * (255.0 / 16.0)) + 0.5) % 256

def q8_phase(v):
    return int(f32(clamp(v, 0.0, 1.0) * 255.0) + 0.5) % 256

def q8_gain(v):
    return int(f32(clamp(v, 0.0, 2.0) * (255.0 / 2.0)) + 0.5) % 256

def q8_bias(v):
    return int(f32(clamp(v, -1.0, 1.0) * (255.0 / 2.0) + 127.5) + 0.5) % 256

def q12(v, lo, hi):
    t = f32((v - lo) / (hi - lo)) if hi > lo else 0.0
    t = clamp(t, 0.0, 1.0)
    return int(f32(t * 4095.0) + 0.5) % 4096

def dq12(q, lo, hi):
    t = f32(q * (1.0 / 4095.0))
    return f32(lo + t * (hi - lo))

def warp_param_range(wtype, key_idx):
    specs = WARP_META[wtype]
    if key_idx >= len(specs):
        return 0.0, 1.0
    _, kind, lo, hi, _ = specs[key_idx]
    return lo, hi

def enum_index(wtype, key, value):
    if isinstance(value, (int, float)):
        return int(round(value))
    specs = WARP_META[wtype]
    for i, (k, kind, *_r) in enumerate(specs):
        if k == key and kind == "mode":
            return WAVESHAPE_MODES.index(value)
        if k == key and kind == "window":
            return CZ_WINDOWS.index(value)
    raise ValueError(f"unknown enum {wtype}/{key}={value}")

# ---------------------------------------------------------------------------
# bit writer + packet
# ---------------------------------------------------------------------------

class BitWriter:
    def __init__(self):
        self.bits = 0
        self.n = 0

    def put(self, v, n):
        for i in range(n - 1, -1, -1):
            self.bits = (self.bits << 1) | ((v >> i) & 1)
            self.n += 1

    def to_bytes(self):
        pad = (8 - self.n % 8) % 8
        if pad:
            self.bits <<= pad
            self.n += pad
        out = bytearray()
        for off in range(self.n // 8 - 1, -1, -1):
            out.append((self.bits >> (off * 8)) & 0xFF)
        return bytes(out)

def encode_warp(warp, w):
    wtype = warp["type"]
    idx = WARP_TYPES.index(wtype)
    w.put(idx, 4)
    w.put(1 if warp.get("enabled", True) else 0, 1)
    specs = WARP_META[wtype]
    # mask: transmit EVERY catalog param (decoder never uses raw defaults).
    # v2: 16-bit mask (Additive Ultra has 16 params — the ceiling).
    mask = (1 << len(specs)) - 1
    w.put(mask, 16)
    params = warp.get("params", {})
    for i, (key, kind, lo, hi, _def) in enumerate(specs):
        if not (mask & (1 << i)):
            continue
        if kind in ("mode", "window"):
            v = enum_index(wtype, key, params.get(key, _def))
        else:
            v = params.get(key, _def)
        w.put(q12(v, lo, hi), 12)

def build_packet(config):
    # v3 contract: sources are PACKED (the fitter's RenderCfg::packed()
    # normalization — enabled occupy slots 0..k-1). Assert it loudly: a gap
    # would decode as a DIFFERENT document on the device.
    srcs = config["sources"]
    k = sum(1 for s in srcs if s.get("enabled"))
    assert all((i < k) == bool(s.get("enabled")) for i, s in enumerate(srcs)), \
        "three_way: non-packed source layout (fitter contract violation)"
    w = BitWriter()
    for frame in range(16):
        if frame == 0:
            w.put(COMBINE_MODES.index(config["combine"]), 3)
            w.put(1 if config["modifiers"]["invert"] else 0, 1)
            w.put(1 if config["modifiers"]["mirror"] else 0, 1)
            w.put(min(k, 8), 4)  # v3: packed source count (0..8)
            psr = config.get("perSourceWarp") or [[], [], [], []]
            for si in range(min(k, 8)):
                s = srcs[si]
                t_idx = SOURCE_TYPES.index(s["type"])
                w.put(t_idx, 5)
                w.put(q8_harmonic(s["harmonic"]), 8)
                w.put(q8_phase(s["phase"]), 8)
                w.put(q8_gain(s["gain"]), 8)
                w.put(q8_bias(s["bias"]), 8)
                # v4: the Teeth param block (type 30 ONLY). 24-bit non-default
                # mask over 24 params (p = peak·3 + field: 0=pos q8 8-bit,
                # 1=width 3-bit sig-grid idx, 2=amp q12 [-1,1]), then the
                # non-default values ascending. Mirrors wte_wire_encode 1:1.
                if t_idx == TEETH_TYPE_IDX:
                    peaks = s.get("teeth") or []
                    amp_def = q12(0.0, -1.0, 1.0)
                    mask = 0
                    qs = []
                    for p in range(TEETH_PEAKS * 3):
                        pk = peaks[p // 3] if (p // 3) < len(peaks) else \
                            {"pos": 0.0, "width": TEETH_SIG_GRID[TEETH_SIG_DEFAULT], "amp": 0.0}
                        field = p % 3
                        if field == 0:
                            q, qdef = q8_phase(pk.get("pos", 0.0)), 0
                        elif field == 1:
                            q, qdef = teeth_width_idx(pk.get("width", TEETH_SIG_GRID[TEETH_SIG_DEFAULT])), TEETH_SIG_DEFAULT
                        else:
                            q, qdef = q12(pk.get("amp", 0.0), -1.0, 1.0), amp_def
                        qs.append((q, field))
                        if q != qdef:
                            mask |= (1 << p)
                    w.put(mask, 24)
                    for p in range(TEETH_PEAKS * 3):
                        if mask & (1 << p):
                            q, field = qs[p]
                            w.put(q, 8 if field == 0 else (3 if field == 1 else 12))
                warps = psr[si][:8]
                w.put(len(warps), 3)
                for pw in warps:
                    encode_warp(pw, w)
            outw = config.get("outputWarp", [])[:8]
            w.put(len(outw), 4)
            for ow in outw:
                encode_warp(ow, w)
        else:
            w.put(0, 3)  # Sum
            w.put(0, 1)  # invert
            w.put(0, 1)  # mirror
            w.put(0, 4)  # v3: src_count = 0
            w.put(0, 4)  # out_cnt
    compact = w.to_bytes()
    crc = zlib.crc32(compact) & 0xFFFFFFFF
    body = zlib.compressobj(level=6, method=zlib.DEFLATED, wbits=-15)
    comp = body.compress(compact) + body.flush()
    hdr = bytes([0x57, 0x54, 0x04, 4, 1])  # v4 magic + version (Teeth source)
    hdr += struct.pack("<I", crc) + struct.pack("<H", len(compact))
    return hdr + comp

# ---------------------------------------------------------------------------
# runners
# ---------------------------------------------------------------------------

def run_cpp(path):
    out = subprocess.run([HARNESS, "--packet", path], capture_output=True, text=True)
    if out.returncode != 0:
        raise RuntimeError(f"harness failed: {out.stderr.strip()}")
    lines = [l for l in out.stdout.strip().splitlines() if l]
    frow = json.loads(lines[1])["float"]
    assert len(frow) == 256
    return frow

def run_rust(recipe_path):
    out = subprocess.run([CLI, "--render", recipe_path, "--frame", "0"],
                         capture_output=True, text=True)
    if out.returncode != 0:
        raise RuntimeError(f"cli failed: {out.stderr.strip()}")
    d = json.loads(out.stdout)
    assert len(d["quantized"]) == 256
    return d["quantized"]

def run_js(recipe_path, snap):
    out = subprocess.run(["node", JSRENDER, recipe_path, "0", snap],
                         capture_output=True, text=True, cwd=HERE)
    if out.returncode != 0:
        raise RuntimeError(f"js failed: {out.stderr.strip()}")
    row = json.loads(out.stdout)
    assert len(row) == 256
    return row

def max_diff(a, b):
    return max(abs(x - y) for x, y in zip(a, b))

# ---------------------------------------------------------------------------
# selfcheck recipes (wire-clean: params on the dequantized grids)
# ---------------------------------------------------------------------------

def src(type, h=1.0, p=0.0, g=1.0, b=0.0, enabled=True):
    return {"enabled": enabled, "type": type,
            "harmonic": h, "phase": p, "gain": g, "bias": b}

def wq(q, wtype, key):
    lo, hi = warp_param_range(wtype, next(
        i for i, (k, *_r) in enumerate(WARP_META[wtype]) if k == key))
    return dq12(q, lo, hi)

def warp(wtype, **params):
    specs = WARP_META[wtype]
    pp = {}
    for i, (key, kind, lo, hi, d) in enumerate(specs):
        if key in params:
            pp[key] = params[key]
        elif kind == "mode":
            pp[key] = WAVESHAPE_MODES[int(d)]
        elif kind == "window":
            pp[key] = CZ_WINDOWS[int(d)]
        else:
            pp[key] = d  # catalog default (renderer uses ?? defaults)
    return {"id": "w0", "type": wtype, "enabled": True, "params": pp}

def cfg(name, sources, combine="Sum", invert=False, mirror=False,
        psr=None, out=None):
    return {
        "name": name,
        "sources": list(sources) + [src("Sine", enabled=False)] *
        (4 - len(sources)),
        "combine": combine,
        "modifiers": {"invert": invert, "mirror": mirror},
        "perSourceWarp": (psr or []) + [[] for _ in range(4 - len(psr or []))],
        "outputWarp": out or [],
    }

def selfcheck_recipes():
    d = []
    # 1. plain sine (wire-dequantized h/g/b, like make_packet.py's self-check)
    d.append(cfg("sine", [src("Sine", 16 * 16 / 255, 0.0, 128 * 2 / 255,
                              (128 - 127.5) * 2 / 255)]))
    # 2. saw + wavefold, per-source asym
    d.append(cfg("saw_wf",
                 [src("Saw", 1.0, 0.0, 0.8, 0.0), src("Sine", 2.0, 0.25, 0.3, -0.1)],
                 psr=[[warp("Asym", Amount=wq(2048, "Asym", "Amount"))], []]))
    # 3. AM combine + Waveshape Cubic + invert
    d.append(cfg("am_ws",
                 [src("Triangle", 1.0, 0.0, 1.0, 0.0),
                  src("Sine", 0.5, 0.25, 0.5, 0.0)],
                 combine="AM", invert=True,
                 out=[warp("Waveshape", Mode="Cubic", Drive=wq(2048, "Waveshape", "Drive"))]))
    # 4. Multiply + Bitcrush Bits=8 (integer) + PWM
    d.append(cfg("mul_bc",
                 [src("Square", 1.0, 0.0, 0.9, 0.0),
                  src("Pulse", 2.0, 0.5, 0.5, 0.0)],
                 combine="Multiply",
                 out=[warp("Bitcrush", Bits=8, Rate=wq(4095, "Bitcrush", "Rate")),
                      warp("PWM", Width=0.5)]))
    # 5. Additive Shape + Additive Hi (the 16-harmonic chain) + mirror
    d.append(cfg("add16",
                 [src("Sine", 1.0, 0.0, 0.6, 0.1),
                  src("Sine", 3.0, 0.0, 0.2, 0.0)],
                 mirror=True,
                 out=[warp("Additive Shape",
                           **{str(k): wq([0, 1024, 2048, 3072][k % 4],
                                         "Additive Shape", str(k))
                              for k in range(1, 9)},
                           Mix=wq(2048, "Additive Shape", "Mix")),
                      warp("Additive Hi",
                           **{str(k): wq([1536, 0, 2048, 3072][k % 4],
                                         "Additive Hi", str(k))
                              for k in range(9, 17)},
                           Mix=wq(3072, "Additive Hi", "Mix"))]))
    # 5b. + Additive Ultra = the full 32-harmonic chain (v2: 16-param warp,
    #     16-bit mask, type index 15)
    d.append(cfg("add32",
                 [src("Sine", 1.0, 0.0, 0.4, 0.0)],
                 mirror=True,
                 out=[warp("Additive Shape",
                           **{str(k): wq([0, 1024, 2048, 3072][k % 4],
                                         "Additive Shape", str(k))
                              for k in range(1, 9)},
                           Mix=1.0),
                      warp("Additive Hi",
                           **{str(k): wq([1536, 0, 2048, 3072][k % 4],
                                         "Additive Hi", str(k))
                              for k in range(9, 17)},
                           Mix=1.0),
                      warp("Additive Ultra",
                           **{str(k): wq([1280, 0, 2560, 3840][k % 4],
                                         "Additive Ultra", str(k))
                              for k in range(17, 32)},
                           Mix=wq(3072, "Additive Ultra", "Mix"))]))
    # 6. CZ Reso (enum Window=Tri) + Spectral Tilt + Ring Mod
    d.append(cfg("cz",
                 [src("Organ", 1.0, 0.0, 0.8, 0.0)],
                 out=[warp("CZ Reso", Reso=wq(2048, "CZ Reso", "Reso"),
                           Window="Tri"),
                      warp("Spectral Tilt"),
                      warp("Ring Mod", Freq=wq(1024, "Ring Mod", "Freq"),
                           Depth=wq(3000, "Ring Mod", "Depth"))]))
    # 7. FM source + Exponent + FM warp (FM LAST so its output is not erased
    #    by a v-ignoring warp — Bend/Hard Sync/FM are time oscillators that
    #    discard their input, which would mask C++ garbage). FM outer
    #    argument t + Index*sin(2*pi*Ratio*t) must stay >= 0 or the C++
    #    osc_sinf negative-cycle bug fires: with Ratio ~ 1.0005 the first
    #    sin == -1 crossing is at t = 0.7497, so Index <= ~0.749 is safe
    #    (Index = 0.5861 here, min argument ~ +0.163).
    d.append(cfg("fm",
                 [src("FM Sine", 2.0, 0.1, 0.9, 0.0)],
                 out=[warp("Exponent", Power=wq(1024, "Exponent", "Power")),
                      warp("FM", Ratio=wq(512, "FM", "Ratio"),
                           Index=wq(600, "FM", "Index"))]))
    # 8. Noise (frame 0 seed) + Hard Sync output.
    #    h = 16*16/255 (wire grid q=16): C++ seeds noise with (uint32)(h+0.5)*131
    #    (integer-rounded harmonic) while TS uses the RAW harmonic*131 — the two
    #    agree only while trunc(h*131) == round(h)*131, i.e. h in
    #    [n, n + 1/131).  h = 256/255 = 1.00392 sits safely in [1, 1.00763),
    #    so all three engines use the identical seed chain (documented C++
    #    divergence for fractional harmonics).
    d.append(cfg("noise",
                 [src("Noise", 16 * 16 / 255, 0.0, 1.0, 0.0)],
                 out=[warp("Hard Sync", Ratio=wq(4095, "Hard Sync", "Ratio"))]))
    # 9. Min/Max combines
    d.append(cfg("min", [src("Sine", 1.0, 0.0, 1.0, 0.0),
                         src("Sine", 1.0, 0.25, 1.0, 0.0)], combine="Min"))
    d.append(cfg("max", [src("Sine", 1.0, 0.0, 1.0, 0.0),
                         src("Sine", 1.0, 0.25, 1.0, 0.0)], combine="Max"))
    # 10. Wrap combine + Waveshape Atan.
    #     Bell sources (v in [0,1]) keep the wrap sum s >= 0: C++'s fracf
    #     truncates toward zero (matches JS floor-based frac only for x >= 0 —
    #     known C++ port divergence for negative frac arguments). The sum
    #     still crosses 1, so the wrap itself IS exercised.
    #     (Waveshape Cubic = exact polynomial; Sin mode would feed the C++
    #     osc_sinf LUT a NEGATIVE argument for v < 0 — the LUT's phase
    #     reduction truncates toward zero, so negative cycles give ~1e8
    #     garbage clipped to ±1 (documented C++ bug, avoided here);
    #     Atan/Tahn use fast-math fits, fastatanf/fastertanh2f, whose error
    #     (~1e-2) also exceeds the 5e-4 budget.)
    d.append(cfg("wrap", [src("Bell", 1.0, 0.0, 0.8, 0.0),
                          src("Bell", 2.0, 0.5, 0.4, 0.0)], combine="Wrap",
             out=[warp("Waveshape", Mode="Cubic",
                       Drive=wq(3000, "Waveshape", "Drive"))]))
    # 11. disabled warp in the middle of the stack.
    #     Bell gain 0.8 (v in [0, 0.8]) keeps Wavefold's 2*frac-1 term
    #     non-negative — the C++ port is missing the Math.abs() that
    #     render.ts has (its comment even says `1 - |...|`), which clips to
    #     1 whenever v*g+b+1 crosses 2 (v > ~0.9995 for default gain).
    d.append(cfg("dis", [src("Bell", 1.0, 0.0, 0.8, 0.0)],
             out=[warp("Wavefold"), {**warp("Exponent"), "enabled": False},
                  warp("Formant", Shift=wq(1500, "Formant", "Shift"))]))
    return d

# ---------------------------------------------------------------------------
# main
# ---------------------------------------------------------------------------

def main():
    args = [a for a in sys.argv[1:] if a]
    recipes = []  # (label, config, path)
    if "--selfcheck" in args:
        for i, c in enumerate(selfcheck_recipes()):
            p = os.path.join(HERE, f"_sc_{i:02d}.json")
            with open(p, "w") as f:
                json.dump(c, f)
            recipes.append((c["name"], c, p))
        args = [a for a in args if a != "--selfcheck"]
    for a in args:
        with open(a) as f:
            t = json.load(f)
        c = t.get("config", t)  # accept full fit-result or bare WaveConfig
        p = a
        if c is not t:
            # Full fit result — the JS/Rust runners take a BARE recipe, so
            # extract a sidecar.
            p = a + ".config.json"
            with open(p, "w") as f2:
                json.dump(c, f2)
        recipes.append((os.path.basename(a), c, p))

    print(f"3-way test: {len(recipes)} recipes")
    worst_rj = worst_cp = 0.0
    failures = 0
    for label, config, path in recipes:
        pkt = build_packet(config)
        wte = path + ".wte"
        with open(wte, "wb") as f:
            f.write(pkt)
        cpp = run_cpp(wte)
        rust = run_rust(path)
        js = run_js(path, "fitter")
        # the wire-dequantized JS row must equal the fitter-snapped JS row for
        # wire-clean recipes (fitter snap == wire snap there) — compare C++
        # against BOTH, and Rust against the fitter-snapped JS.
        d_rj = max_diff(rust, js)
        d_rc = max_diff(rust, cpp)
        d_jc = max_diff(js, cpp)
        d_wc = max_diff(run_js(path, "wire"), cpp)
        worst_rj = max(worst_rj, d_rj)
        worst_cp = max(worst_cp, d_rc, d_jc, d_wc)
        ok = d_rj < TOL_RUST_JS and d_rc <= TOL_CPP and d_jc <= TOL_CPP and d_wc <= TOL_CPP
        if not ok:
            failures += 1
        print(f"  [{'PASS' if ok else 'FAIL'}] {label:24s} "
              f"rust-vs-js={d_rj:.3e}  cpp-vs-rust={d_rc:.3e} "
              f"cpp-vs-js={d_jc:.3e}  cpp-vs-js(wire)={d_wc:.3e}")
    print(f"overall: rust<->js max|Δ| = {worst_rj:.3e} (limit {TOL_RUST_JS}); "
          f"C++ max|Δ| = {worst_cp:.3e} (limit {TOL_CPP})")
    if failures:
        print(f"3-WAY TEST FAILED ({failures} recipes)")
        sys.exit(1)
    print("3-WAY TEST PASS")

if __name__ == "__main__":
    main()
