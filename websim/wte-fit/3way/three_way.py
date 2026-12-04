#!/usr/bin/env python3
"""three_way.py — 3-way cross-check: Rust --render (quantized) vs JS renderWave
(snapped) vs C++ wte_harness --packet (wire-decoded, float32 + LUT sine).

Packet layout mirrors `wte_wire_encode` in
platform/nts-1_mkii/drone-osc/osc_wte_wire.h EXACTLY (v5: 11-byte header,
canonical-Huffman type codes, sparse masks, Δ-coded values, crc32 of the
compact stream). The encoder omits at-default params and the decoder restores
them as the EXACT catalog default — jsrender.mjs's 'wire' snap mirrors that
(default-omission semantics). Quantization is done in float32 (like the C++
encoder/decoder).

Usage:
    python3 three_way.py <recipe.json>...     # one or more fit-result /
                                              # WaveConfig files (wave =
                                              # the "config" object)
    python3 three_way.py --selfcheck          # build the hand-crafted
                                              # wire-clean recipes + run

Thresholds:
  Rust<->JS(fitter-snap)  max|Δ| < 1e-9 — the mirror: both are the fitter's
      own snapped model and must agree.
  C++ vs JS(wire)         max|Δ| <= 5e-4 — device parity; the 'wire' snap is
      device-faithful (incl. default omission). A recipe in a documented
      residual class (see recipe_caps, the same classes wte_harness/sweep.py
      caps) is judged RESIDUAL against its cap instead.
  C++ vs {Rust, JS(fitter-snap)} max|Δ| <= the same cap: the fitter snap does
      NOT apply the wire default-omission semantics (documented 1-q12-step
      self-consistency detail, <= ~8e-3), so these compare the FITTER'S
      DEVICE MODEL against the device — they bound that detail + the
      device-parity residual. A C++ formula bug still shows up in the
      JS(wire) comparison.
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

# Documented C++(f32 LUT/fast-math) vs JS(f64) residual classes — the same
# ones wte_harness/sweep.py caps (sweep.py::recipe_caps). A recipe carrying
# one of these is judged RESIDUAL against its cap, not FAIL:
#   Bitcrush warp (ANY Bits): the pre-crush value is f32 in C++ and f64 in
#       JS, so a point near a bin boundary can quantize to adjacent bins —
#       a 1-bin (2^(1-bits)) difference. sweep.py only caps Bits<=4.5 because
#       its recipe set never straddled a boundary at higher bit counts; the
#       class is bit-count-independent (Roikit_6042_11 shows it at Bits=8).
#   FM warp: the LUT sine error is amplified by the local gain
#       Index*TAU (out = sin(TAU*(t + Index*sin(TAU*Ratio*t)))).
#   Exponent p>1: the LUT error is amplified by the derivative p at |v|=1.
#   Waveshape Tahn: fastertanh2f is a do-NOT-fix sonic-design fit.
#   'Bit Crush' source: 16-level quantization straddle.
LUT_ERR = 1.5e-4
TAU = 2.0 * math.pi
TAHN_CAP = 3e-2


def recipe_caps(cfg):
    """Documented residual caps for a recipe (list of (name, cap))."""
    caps = []
    warp_lists = list(cfg.get("perSourceWarp") or []) + [cfg.get("outputWarp") or []]
    for wl in warp_lists:
        for w in wl:
            if not w.get("enabled", True):
                continue
            p = w.get("params", {})
            if w["type"] == "Bitcrush":
                b = float(p.get("Bits", 8))
                caps.append(
                    (f"Bitcrush bits={b:g} (f32/f64 level-straddle)",
                     2.0 ** (1.0 - b) + TOL_CPP))
            if w["type"] == "FM":
                idx = float(p.get("Index", 0.0))
                if idx > 1e-9:
                    caps.append(
                        (f"FM LUT-amplified (Index={idx:g} -> "
                         f"{idx * TAU:.1f}x LUT err)",
                         TOL_CPP + idx * TAU * LUT_ERR))
            if w["type"] == "Exponent":
                pw = float(p.get("Power", 1.0))
                if pw > 1.0 + 1e-9:
                    caps.append(
                        (f"Exponent LUT-amplified (Power={pw:g})",
                         TOL_CPP + pw * LUT_ERR))
            if w["type"] == "Waveshape" and p.get("Mode") == "Tahn":
                caps.append(("Waveshape-Tahn (fastertanh2f, do-not-fix)",
                             TAHN_CAP))
    for s in cfg.get("sources") or []:
        if s.get("enabled") and s.get("type") == "Bit Crush":
            caps.append(("'Bit Crush' source (level-straddle)",
                         2.0 ** -3 + TOL_CPP))
    return caps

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

# ---------------------------------------------------------------------------
# WIRE v5 — entropy coding (REPORT §27). Mirrors the v5 sections of
# osc_wte_wire.h / wte_compress.ts / make_packet.py. The QUANTIZATION here
# stays f32 (the C++ arithmetic mirror — unlike make_packet.py's f64/TS
# mirror); the STREAM LAYOUT (document Huffman tables, sparse masks,
# delta-coded values, sparse Teeth) is the same v5 bitstream.
# ---------------------------------------------------------------------------

def build_huffman(freqs):
    """Canonical Huffman over `freqs` (one entry per catalog symbol).
    MIRROR of buildHuffman() in wte_compress.ts / wte_huff_lengths (C++):
    deterministic creation-order tie-break (leaves created first in symbol
    order, internal nodes in merge order; nodes sorted by (freq asc, order
    asc)), DEFLATE canonical assignment (RFC 1951 3.2.2):
    next_code[1] = 0; next_code[len+1] = (first_code[len] + count[len]) << 1.
    Returns (lens, code); lens 0 = symbol absent (single present symbol = 1)."""
    n = len(freqs)
    lens = [0] * n
    present = [v for v in range(n) if freqs[v] > 0]
    if not present:
        return lens, [0] * n
    if len(present) == 1:
        lens[present[0]] = 1
    else:
        order = 0
        nodes = []
        for v in present:
            nodes.append({'f': freqs[v], 'o': order, 'leaf': True,
                          'sym': v, 'a': None, 'b': None})
            order += 1
        while len(nodes) > 1:
            nodes.sort(key=lambda x: (x['f'], x['o']))
            a, b = nodes.pop(0), nodes.pop(0)
            nodes.append({'f': a['f'] + b['f'], 'o': order, 'leaf': False,
                          'sym': -1, 'a': a, 'b': b})
            order += 1

        def assign(nd, d):
            if nd['leaf']:
                lens[nd['sym']] = d
            else:
                assign(nd['a'], d + 1)
                assign(nd['b'], d + 1)

        assign(nodes[0], 0)
        if max(lens) > 15:
            raise ValueError('three_way: Huffman depth > 15 (4-bit lengths)')
    code = [0] * n
    nxt = 0  # next_code[1]
    for ln in range(1, 16):
        c = nxt
        for sym in range(n):
            if lens[sym] == ln:
                code[sym] = c
                c += 1
        nxt = c << 1  # c == first_code + (number assigned this length)
    return lens, code

MAX_WARP_PARAMS = 16

def warp_quant(wtype_idx, warp):
    """ONE warp -> quantized v5 fields (16 q12 slots + 16 default q12 slots).
    f32 quantization (the C++ mirror)."""
    name = WARP_TYPES[wtype_idx]
    specs = WARP_META[name]
    qs = [0] * MAX_WARP_PARAMS
    defs = [0] * MAX_WARP_PARAMS
    params = (warp or {}).get("params", {})
    for i, (key, kind, lo, hi, d) in enumerate(specs[:MAX_WARP_PARAMS]):
        if kind in ("mode", "window"):
            v = enum_index(name, key, params.get(key, d))
            dd = 0.0  # index 0 = the default enum ('Tahn'/'Saw')
        else:
            v = params.get(key, d)
            dd = d
        qs[i] = q12(v, lo, hi)
        defs[i] = q12(dd, lo, hi)
    return {"t": wtype_idx,
            "en": 1 if (warp and warp.get("enabled", True)) else 0,
            "qs": qs, "def": defs}

def teeth_quant(src):
    """Teeth (type 30) -> 24 peak-major q values + their defaults (f32)."""
    peaks = src.get("teeth") or []
    qs = [0] * (TEETH_PEAKS * 3)
    defs = [0] * (TEETH_PEAKS * 3)
    for p in range(TEETH_PEAKS * 3):
        pk = peaks[p // 3] if (p // 3) < len(peaks) else \
            {"pos": 0.0, "width": TEETH_SIG_GRID[TEETH_SIG_DEFAULT], "amp": 0.0}
        f = p % 3
        if f == 0:
            qs[p], defs[p] = q8_phase(pk.get("pos", 0.0)), 0
        elif f == 1:
            qs[p], defs[p] = (
                teeth_width_idx(pk.get("width", TEETH_SIG_GRID[TEETH_SIG_DEFAULT])),
                TEETH_SIG_DEFAULT)
        else:
            qs[p], defs[p] = q12(pk.get("amp", 0.0), -1.0, 1.0), \
                q12(0.0, -1.0, 1.0)
    return {"qs": qs, "def": defs}

def write_v5_mask(w, mask, nparams, nk, iw):
    """Sparse mask: flag(1); 1 -> k (nk b) + k set-bit indices (iw b each,
    ascending) when k <= 3; 0 -> raw nparams-bit mask."""
    k = bin(mask).count("1")
    if k <= 3:
        w.put(1, 1)
        w.put(k, nk)
        for i in range(nparams):
            if mask & (1 << i):
                w.put(i, iw)
    else:
        w.put(0, 1)
        w.put(mask, nparams)

def write_v5_value(w, q, qdef):
    """Delta-coded value: D = q - qdef (NONZERO — the mask omits D == 0):
    01|sign|5 (<=31) / 10|sign|7 (<=127) / 11|raw q12."""
    d = q - qdef
    a = abs(d)
    if a <= 31:
        w.put(1, 2)
        w.put(1 if d < 0 else 0, 1)
        w.put(a, 5)
    elif a <= 127:
        w.put(2, 2)
        w.put(1 if d < 0 else 0, 1)
        w.put(a, 7)
    else:
        w.put(3, 2)
        w.put(q, 12)

def write_v5_warp(w, wp, hcode, hlens):
    w.put(hcode[wp["t"]], hlens[wp["t"]])
    w.put(wp["en"], 1)
    mask = 0
    for i in range(MAX_WARP_PARAMS):
        if wp["qs"][i] != wp["def"][i]:
            mask |= 1 << i
    write_v5_mask(w, mask, MAX_WARP_PARAMS, 4, 4)
    for i in range(MAX_WARP_PARAMS):
        if mask & (1 << i):
            write_v5_value(w, wp["qs"][i], wp["def"][i])

def write_v5_teeth(w, t):
    mask = 0
    for p in range(TEETH_PEAKS * 3):
        if t["qs"][p] != t["def"][p]:
            mask |= 1 << p
    write_v5_mask(w, mask, TEETH_PEAKS * 3, 5, 5)
    for p in range(TEETH_PEAKS * 3):
        if not (mask & (1 << p)):
            continue
        f = p % 3
        if f == 0:
            w.put(t["qs"][p], 8)
        elif f == 1:
            w.put(t["qs"][p], 4)  # v5: 4-bit — the 9-entry sig grid needs idx 8
        else:
            write_v5_value(w, t["qs"][p], t["def"][p])

def build_packet(config):
    # v3 contract: sources are PACKED (the fitter's RenderCfg::packed()
    # normalization — enabled occupy slots 0..k-1). Assert it loudly: a gap
    # would decode as a DIFFERENT document on the device.
    srcs = config["sources"]
    k = sum(1 for s in srcs if s.get("enabled"))
    assert all((i < k) == bool(s.get("enabled")) for i, s in enumerate(srcs)), \
        "three_way: non-packed source layout (fitter contract violation)"
    psr = config.get("perSourceWarp") or [[], [], [], []]
    # frame 0, quantized (f32 — the C++ arithmetic mirror)
    srcs_q = []
    for si in range(min(k, 8)):
        s = srcs[si]
        t_idx = SOURCE_TYPES.index(s["type"])
        srcs_q.append({
            "t": t_idx,
            "h": q8_harmonic(s["harmonic"]),
            "p": q8_phase(s["phase"]),
            "g": q8_gain(s["gain"]),
            "b": q8_bias(s["bias"]),
            "teeth": teeth_quant(s) if t_idx == TEETH_TYPE_IDX else None,
            "warps": [warp_quant(WARP_TYPES.index(pw["type"]), pw)
                      for pw in psr[si][:7]],  # 3-bit psr field
        })
    out_q = [warp_quant(WARP_TYPES.index(ow["type"]), ow)
             for ow in config.get("outputWarp", [])[:8]]  # 4-bit field
    wave0 = {"c": COMBINE_MODES.index(config["combine"]),
             "i": 1 if config["modifiers"]["invert"] else 0,
             "m": 1 if config["modifiers"]["mirror"] else 0,
             "sc": min(k, 8), "srcs": srcs_q, "out": out_q}
    # v5: the Huffman tables are DOCUMENT-wide (all 16 frames) — the 15 empty
    # frames contribute no symbols, but the table must be built over the doc.
    V = [wave0] + [{"c": 0, "i": 0, "m": 0, "sc": 0, "srcs": [], "out": []}] * 15
    fsrc = [0] * len(SOURCE_TYPES)
    fwarp = [0] * len(WARP_TYPES)
    for vw in V:
        for s in vw["srcs"]:
            fsrc[s["t"]] += 1
            for wp in s["warps"]:
                fwarp[wp["t"]] += 1
        for wp in vw["out"]:
            fwarp[wp["t"]] += 1
    slens, shcode = build_huffman(fsrc)
    wlens, whcode = build_huffman(fwarp)
    w = BitWriter()
    for l in slens:
        w.put(l, 4)
    for l in wlens:
        w.put(l, 4)
    for vw in V:
        w.put(vw["c"], 3)
        w.put(vw["i"], 1)
        w.put(vw["m"], 1)
        w.put(vw["sc"], 4)
        for s in vw["srcs"]:
            w.put(shcode[s["t"]], slens[s["t"]])
            w.put(s["h"], 8)
            w.put(s["p"], 8)
            w.put(s["g"], 8)
            w.put(s["b"], 8)
            if s["teeth"]:
                write_v5_teeth(w, s["teeth"])
            w.put(len(s["warps"]), 3)
            for wp in s["warps"]:
                write_v5_warp(w, wp, whcode, wlens)
        w.put(len(vw["out"]), 4)
        for wp in vw["out"]:
            write_v5_warp(w, wp, whcode, wlens)
    compact = w.to_bytes()
    # v5: NO outer deflate (the C++ encoder has no compressor — the raw
    # coded stream, flags bit0 = 0; the device decoder handles both via the
    # flags byte, and the TS web encoder's hybrid picks the smaller side).
    crc = zlib.crc32(compact) & 0xFFFFFFFF
    hdr = bytes([0x57, 0x54, 5, 5, 0])
    hdr += struct.pack("<I", crc) + struct.pack("<H", len(compact))
    return hdr + compact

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
        js_w = run_js(path, "wire")
        d_rj = max_diff(rust, js)          # mirror: both fitter-snap
        d_rc = max_diff(rust, cpp)         # (info) fitter device-model vs C++
        d_jc = max_diff(js, cpp)           # (info) fitter device-model vs C++
        d_wc = max_diff(js_w, cpp)         # THE parity gate: device-faithful
        caps = recipe_caps(config)
        cap = max([TOL_CPP] + [c for _n, c in caps])
        # Gate: the Rust<->JS mirror must be bit-tight, and C++ must match the
        # device-faithful JS('wire') golden within TOL_CPP or the recipe's
        # documented residual cap. d_rc/d_jc (fitter-snap side vs C++) are
        # informational only: the fitter snap does not apply default omission
        # (documented 1-q12-step detail, amplified by any warp gain), so they
        # bound the fitter's device model, not C++ correctness.
        ok = d_rj < TOL_RUST_JS and d_wc <= cap
        if not ok:
            status = "FAIL"
        elif d_wc > TOL_CPP:
            status = "RESIDUAL"
        else:
            status = "PASS"
        if status == "FAIL":
            failures += 1
        worst_rj = max(worst_rj, d_rj)
        worst_cp = max(worst_cp, d_wc)
        note = ""
        if status == "RESIDUAL":
            hit = [n for n, c in caps if c >= d_wc - 1e-12]
            note = f"  [{', '.join(hit) or caps[0][0]}]"
        print(f"  [{status:8s}] {label:12s} "
              f"rust-js={d_rj:.2e}  cpp-rust={d_rc:.2e} "
              f"cpp-js(fit)={d_jc:.2e}  cpp-js(wire)={d_wc:.2e} "
              f"cap={cap:.1e}{note}")
    print(f"overall: rust<->js max|Δ| = {worst_rj:.3e} (limit {TOL_RUST_JS}); "
          f"C++ vs JS(wire) max|Δ| = {worst_cp:.3e} (limit {TOL_CPP} "
          f"or per-recipe cap)")
    if failures:
        print(f"3-WAY TEST FAILED ({failures} recipes)")
        sys.exit(1)
    print("3-WAY TEST PASS")

if __name__ == "__main__":
    main()
