#!/usr/bin/env python3
"""
make_packet.py — build serialized WTE wire packets for the harness
(--packet path), byte-compatible with the C++ reference encoder
wte_wire_encode (drone-osc/osc_wte_wire.h) and the web encoder
(wte_compress.ts, pako raw-deflate).

Two modes:

  1. Default built-in doc (the original behaviour of this script):
       python3 make_packet.py OUT.wte            # write the packet, self-check
     wave 0 = sine1 (1 Sine source h=1 p=0 g=1 b=0), waves 1..15 empty.

  2. JSON RECIPE (the Part-0b sweep input) — an arbitrary 16-wave document:
       python3 make_packet.py RECIPE.json OUT.wte [--print-dequant DQ.json]
     Recipe JSON:
       {
         "combine": "Sum"|"Multiply"|"Min"|"Max"|"AM"|"Wrap",
         "invert":  false,  "mirror": false,
         "sources": [  // 0..4 entries (slot s of the wave); rest disabled
           { "type": "Sine", "h": 1, "p": 0, "g": 1, "b": 0,
             "warps": [ {"type": "Waveshape", "enabled": true,
                          "params": {"Mode": "Atan", "Drive": 2}} ] }
         ],
         "out": [ {"type": "Exponent", "params": {"Power": 2}} ]
       }
     "type" names are the SOURCE_TYPES / WARP_TYPES strings from
     websim/app/src/lib/editor/types.ts (index == the 5-bit wire type,
     in the SAME order the C++ decoder expects — the encoder writes
     sourceTypeIdx(name), NOT warpTypeIdx — see wte_compress.ts line-233
     fix). "warps" is the per-source warp stack for that source slot
     (psr, 3-bit count, clamped to 7 like the TS encoder); "out" is the
     output warp stack (4-bit count, clamped to 8).

     --print-dequant DQ.json additionally writes the 16 dequantized
     WaveConfig objects (f64, EXACTLY what the C++ decoder produces,
     plus the warp param floats) — the input for the JS golden
     (render.ts makeWavetable) in sweep.py.

Packet layout (osc_wte_wire.h):
    [ magic 3 B 0x57 0x54 0x04 ][ version 1 B = 4 ][ flags 1 B bit0=deflate ]
    [ crc32 4 B LE of the COMPACT stream ][ raw_len 2 B LE ] [ raw-deflate(compact) ]

Compact bitstream (MSB-first): per wave x16:
    combine 3 b, invert 1 b, mirror 1 b;
    src_count 4 b (v3: packed 0..8, enabled sources in slots 0..n-1);
    per enabled source: type 5 b, q8 harmonic/phase/gain/bias;
                   psr_cnt 3 b (+ per-warp: type 4, enabled 1, mask 16, 12 b/param);
    out_cnt 4 b (+ same warp encoding).

Quantization (must mirror osc_wte_wire.h / wte_compress.ts):
    harmonic: q = round(v * 255/16)        dequant: q * 16/255
    phase:    q = round(v * 255)           dequant: q * 1/255
    gain:     q = round(v * 255/2)         dequant: q * 2/255
    bias:     q = round(v * 255/2 + 127.5) dequant: (q - 127.5) * 2/255
    warp params: q12 in per-param [lo, hi) (wteParamRange); a param at its
    catalog default (post-quant) is omitted (mask bit 0).

NOTE on bias: the wire has no exact 0 for bias — bias 0 quantizes to
q = 128 and dequantizes to (128-127.5)*2/255 = +0.0039216 (a CONSISTENT
quirk of both encoders; the JS golden uses the dequantized value too).
"""

import json
import math
import struct
import subprocess
import sys
import zlib


# ---------------------------------------------------------------------------
# Catalog constants (MIRROR of types.ts / wte_compress.ts / osc_wte_doc.h —
# the index of each name in its list IS the wire type id).
# ---------------------------------------------------------------------------

SOURCE_TYPES = [
    'Sine', 'Triangle', 'Saw', 'Square', 'Pulse', 'Half Sine', 'Parabola',
    'Bell', 'S-Curve', 'Trapezoid', 'Stairs', 'Sine²', 'FM Sine', 'Sinc',
    'Chirp', 'Wave Pkt', 'Smooth Sq', 'Sharkfin', 'Spike', 'Noise', 'Cubed',
    'Two Bumps', 'Folded', 'Asym Tri', 'Pinch', 'PD Sine', 'Organ',
    'Sync Saw', 'Bit Crush', 'Ring Sine', 'Teeth',
]

# ---------------------------------------------------------------------------
# Teeth source (type 30, wire v4) — MIRROR of types.ts / osc_wte_doc.h.
# A bank of N narrow circular-Gaussian peaks; per-peak (pos q8, width 3-bit
# sig-grid index, amp q12 [-1,1]); amp 0 = peak off.
# ---------------------------------------------------------------------------
TEETH_PEAKS = 8
TEETH_SIG_GRID = [0.3, 0.5, 0.75, 1.0, 1.5, 2.2, 3.5, 5.6, 9.0]
TEETH_SIG_DEFAULT = 3  # sigma = 1.0
TEETH_TYPE_IDX = SOURCE_TYPES.index('Teeth')


def teeth_width_idx(sig: float) -> int:
    """Index of the FIRST grid value >= sig (exact grid values map to
    themselves; midpoints round up; below -> 0, above -> last). Mirrors
    wte_teeth_width_idx (C++) / teethWidthIdx (TS) 1:1."""
    for i in range(len(TEETH_SIG_GRID)):
        if sig <= TEETH_SIG_GRID[i]:
            return i
    return len(TEETH_SIG_GRID) - 1

WARP_TYPE_ORDER = [
    'Wavefold', 'Hard Sync', 'FM', 'Waveshape', 'Bitcrush', 'Exponent',
    'CZ Reso', 'Bend', 'PWM', 'Asym', 'Formant', 'Spectral Tilt', 'Ring Mod',
    'Additive Shape', 'Additive Hi', 'Additive Ultra',
]

COMBINE_ORDER = ['Sum', 'Multiply', 'Min', 'Max', 'AM', 'Wrap']

WAVESHAPE_MODES = ['Tahn', 'Atan', 'Cubic', 'Sin']
CZ_WINDOWS = ['Saw', 'Tri', 'Trap']

# Per-warp param catalog: list of (key, kind, default) in the SAME order as
# WARP_META[type].params in types.ts (the C++ wte_warp_meta order).
WARP_PARAMS = {
    'Wavefold':       [('Gain', 'num', 1.0), ('Bias', 'num', 0.0)],
    'Hard Sync':      [('Ratio', 'num', 1.0)],
    'FM':             [('Ratio', 'num', 1.0), ('Index', 'num', 0.5)],
    'Waveshape':      [('Mode', 'mode', 'Tahn'), ('Drive', 'num', 1.0)],
    'Bitcrush':       [('Bits', 'num', 8.0), ('Rate', 'num', 1.0)],
    'Exponent':       [('Power', 'num', 1.0)],
    'CZ Reso':        [('Reso', 'num', 0.5), ('Window', 'window', 'Saw')],
    'Bend':           [('Amount', 'num', 0.0)],
    'PWM':            [('Width', 'num', 0.5)],
    'Asym':           [('Amount', 'num', 0.0)],
    'Formant':        [('Shift', 'num', 0.0)],
    'Spectral Tilt':  [('Tilt', 'num', 0.5), ('Mix', 'num', 1.0)],
    'Ring Mod':       [('Freq', 'num', 1.0), ('Depth', 'num', 1.0)],
    'Additive Shape': [(str(k), 'num', 0.0) for k in range(1, 9)]
                      + [('Mix', 'num', 0.5)],
    'Additive Hi':    [(str(k), 'num', 0.0) for k in range(9, 17)]
                      + [('Mix', 'num', 0.5)],
    'Additive Ultra': [(str(k), 'num', 0.0) for k in range(17, 32)]
                      + [('Mix', 'num', 0.5)],
}


def source_type_idx(name: str) -> int:
    """Index of the SOURCE name in SOURCE_TYPES (order == the C++ decoder's
    5-bit type). THE line-233 fix: the web encoder used warpTypeIdx here,
    which scrambled every non-matching source (warp and source orders only
    coincide by accident for the first few names)."""
    try:
        return SOURCE_TYPES.index(name)
    except ValueError:
        return 0


def warp_type_idx(name: str) -> int:
    try:
        return WARP_TYPE_ORDER.index(name)
    except ValueError:
        return 0


def combine_idx(mode: str) -> int:
    try:
        return COMBINE_ORDER.index(mode)
    except ValueError:
        return 0


# ---------------------------------------------------------------------------
# Quantization (f64, bit-identical to wte_compress.ts which runs on f64)
# ---------------------------------------------------------------------------

def _js_round(x: float) -> int:
    # Math.round: halves toward +inf. All quantized values here are >= 0
    # after clamping, so floor(x + 0.5) is exact.
    return int(math.floor(x + 0.5))


def q8_harmonic(v: float) -> int:
    v = max(0.0, min(16.0, v))
    return _js_round(v * (255.0 / 16.0))


def q8_phase(v: float) -> int:
    v = max(0.0, min(1.0, v))
    return _js_round(v * 255.0)


def q8_gain(v: float) -> int:
    v = max(0.0, min(2.0, v))
    return _js_round(v * (255.0 / 2.0))


def q8_bias(v: float) -> int:
    v = max(-1.0, min(1.0, v))
    return _js_round(v * (255.0 / 2.0) + 127.5)


def q12_param(v: float, lo: float, hi: float) -> int:
    t = (v - lo) / (hi - lo) if hi > lo else 0.0
    t = max(0.0, min(1.0, t))
    return _js_round(t * 4095.0)


# Per-param [lo, hi) — MIRROR of wteParamRange() in wte_compress.ts (and
# wte_param_range() in osc_wte_wire.h). `key` = index of the param in the
# warp's catalog.
def wte_param_range(wtype: str, key: int):
    if wtype == 'Wavefold':
        return (0.0, 4.0) if key == 0 else (-1.0, 1.0)
    if wtype == 'Hard Sync':
        return (0.0, 4.0)
    if wtype == 'FM':
        return (0.0, 8.0) if key == 0 else (0.0, 4.0)
    if wtype == 'Waveshape':
        return (0.0, 4.0)
    if wtype == 'Bitcrush':
        return (1.0, 16.0) if key == 0 else (0.0, 1.0)
    if wtype == 'Exponent':
        return (0.1, 8.0)
    if wtype == 'CZ Reso':
        return (0.0, 1.0) if key == 0 else (0.0, 2.0)
    if wtype == 'Bend':
        return (-1.0, 1.0)
    if wtype == 'PWM':
        return (0.0, 1.0)
    if wtype == 'Asym':
        return (-1.0, 1.0)
    if wtype == 'Formant':
        return (-1.0, 1.0)
    if wtype == 'Spectral Tilt':
        return (0.0, 2.0) if key == 0 else (0.0, 1.0)
    if wtype == 'Ring Mod':
        return (0.0, 8.0) if key == 0 else (0.0, 1.0)
    if wtype == 'Additive Shape':
        return (-1.0, 1.0) if key < 8 else (0.0, 1.0)
    if wtype == 'Additive Hi':
        return (-1.0, 1.0) if key < 8 else (0.0, 1.0)
    if wtype == 'Additive Ultra':
        return (-1.0, 1.0) if key < 15 else (0.0, 1.0)
    return (0.0, 1.0)


# ---------------------------------------------------------------------------
# Bit writer (MSB-first, same as wte_compress.ts / osc_wte_wire.h)
# ---------------------------------------------------------------------------

class BitWriter:
    def __init__(self):
        self.bits = 0
        self.n = 0

    def put(self, v: int, n: int):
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
# Warp serialization (mirror of writeWarp in wte_compress.ts)
# ---------------------------------------------------------------------------

def wire_param_value(wtype: str, key_spec, params: dict):
    """ONE param slot -> the float the wire carries."""
    key, kind, d = key_spec
    if kind == 'mode':
        s = params.get(key, d) if isinstance(params.get(key, d), str) else d
        i = WAVESHAPE_MODES.index(s) if s in WAVESHAPE_MODES else 0
        return float(i)
    if kind == 'window':
        s = params.get(key, d) if isinstance(params.get(key, d), str) else d
        i = CZ_WINDOWS.index(s) if s in CZ_WINDOWS else 0
        return float(i)
    v = params.get(key, d)
    return float(v) if isinstance(v, (int, float)) else float(d)


def write_warp(w: BitWriter, warp: dict):
    wtype = warp.get('type', 'Wavefold')
    type_idx = warp_type_idx(wtype)
    enabled = 1 if warp.get('enabled', True) else 0
    w.put(type_idx, 4)
    w.put(enabled, 1)
    catalog = WARP_PARAMS.get(WARP_TYPE_ORDER[type_idx], [])
    param_count = len(catalog)
    params = warp.get('params', {}) or {}
    vals, defs = [], []
    for spec in catalog:
        vals.append(wire_param_value(WARP_TYPE_ORDER[type_idx], spec, params))
        defs.append(wire_param_value(WARP_TYPE_ORDER[type_idx], spec, {}))
    mask = 0
    for i in range(min(param_count, 16)):
        lo, hi = wte_param_range(WARP_TYPE_ORDER[type_idx], i)
        if q12_param(vals[i], lo, hi) != q12_param(defs[i], lo, hi):
            mask |= (1 << i)
    w.put(mask, 16)  # v2: 16-bit non-default mask
    for i in range(min(param_count, 16)):
        if mask & (1 << i):
            lo, hi = wte_param_range(WARP_TYPE_ORDER[type_idx], i)
            w.put(q12_param(vals[i], lo, hi), 12)


# ---------------------------------------------------------------------------
# Recipe -> compact stream + dequantized configs
# ---------------------------------------------------------------------------

def dequant_warp_params(wtype: str, q12_vals: dict):
    """q12 (int per key) -> dequantized floats (what the C++ decoder stores)."""
    out = {}
    for i, (key, kind, d) in enumerate(WARP_PARAMS.get(wtype, [])):
        if key in q12_vals:
            lo, hi = wte_param_range(wtype, i)
            out[key] = lo + (q12_vals[key] / 4095.0) * (hi - lo)
        elif kind in ('mode', 'window'):
            out[key] = d  # at default -> the string itself (encoder omitted it)
        else:
            out[key] = d
    return out


def encode_recipe(recipe: dict):
    """Encode ONE wave (the recipe) as wave 0 of a 16-wave document.

    Returns (packet_bytes, dequant_waves) where dequant_waves is the list of
    16 WaveConfig dicts (wave 0 = the recipe, dequantized; 1..15 empty) in
    the exact shape render.ts makeWavetable consumes.
    """
    w = BitWriter()
    # Wave-0 header (same 5 bits as every other wave; the ORIGINAL bug this
    # caught in a test run: omitting these shifts the whole stream).
    w.put(combine_idx(recipe.get('combine', 'Sum')), 3)
    w.put(1 if recipe.get('invert') else 0, 1)
    w.put(1 if recipe.get('mirror') else 0, 1)
    sources = recipe.get('sources', []) or []
    out_warps = recipe.get('out', []) or []
    dq_sources = []
    # v3: packed source count — the recipe's sources are all enabled and
    # occupy slots 0..sc-1 (4-bit field, 0..8).
    sc = min(len(sources), 8)
    w.put(sc, 4)
    # v3: write exactly sc ENABLED source records (the C++ decoder fills the
    # remaining slots with disabled defaults). The dequant list carries the
    # same sc sources — renderWave/render the JS golden iterate the actual
    # length, so a 5/6/8-voice doc round-trips end to end.
    for s in range(sc):
        src = sources[s]
        w.put(source_type_idx(src['type']), 5)  # 5-bit SOURCE type
        qh = q8_harmonic(float(src.get('h', 1.0)))
        qp = q8_phase(float(src.get('p', 0.0)))
        qg = q8_gain(float(src.get('g', 1.0)))
        qb = q8_bias(float(src.get('b', 0.0)))
        w.put(qh, 8); w.put(qp, 8); w.put(qg, 8); w.put(qb, 8)
        # v4: the Teeth param block (type 30 ONLY — classic shapes stay
        # byte-identical to v3 here). Mirrors wte_wire_encode / wte_compress.ts.
        t_idx = source_type_idx(src['type'])
        dq_teeth = None
        if t_idx == TEETH_TYPE_IDX:
            peaks = src.get('teeth', []) or []
            amp_def = q12_param(0.0, -1.0, 1.0)
            mask = 0
            for p in range(TEETH_PEAKS * 3):
                pk = peaks[(p // 3)] if (p // 3) < len(peaks) else {'pos': 0.0, 'width': TEETH_SIG_GRID[TEETH_SIG_DEFAULT], 'amp': 0.0}
                field = p % 3
                if field == 0:
                    q = q8_phase(float(pk.get('pos', 0.0)))
                    qdef = 0
                elif field == 1:
                    q = teeth_width_idx(float(pk.get('width', TEETH_SIG_GRID[TEETH_SIG_DEFAULT])))
                    qdef = TEETH_SIG_DEFAULT
                else:
                    q = q12_param(float(pk.get('amp', 0.0)), -1.0, 1.0)
                    qdef = amp_def
                if q != qdef:
                    mask |= (1 << p)
            w.put(mask, 24)
            dq_teeth = []
            for p in range(TEETH_PEAKS * 3):
                pk = peaks[(p // 3)] if (p // 3) < len(peaks) else {'pos': 0.0, 'width': TEETH_SIG_GRID[TEETH_SIG_DEFAULT], 'amp': 0.0}
                field = p % 3
                if field == 0:
                    q = q8_phase(float(pk.get('pos', 0.0)))
                    if mask & (1 << p):
                        w.put(q, 8)
                    dq_teeth.append(q / 255.0)  # pos dequant
                elif field == 1:
                    q = teeth_width_idx(float(pk.get('width', TEETH_SIG_GRID[TEETH_SIG_DEFAULT])))
                    if mask & (1 << p):
                        w.put(q, 3)
                    dq_teeth.append(TEETH_SIG_GRID[q & 7])  # width dequant
                else:
                    q = q12_param(float(pk.get('amp', 0.0)), -1.0, 1.0)
                    if mask & (1 << p):
                        w.put(q, 12)
                    dq_teeth.append(-1.0 + (q / 4095.0) * 2.0)  # amp dequant
        warps = src.get('warps', []) or []
        pc = min(len(warps), 7)  # 3-bit field (the TS encoder warns+clamps)
        w.put(pc, 3)
        dq_warps = []
        for k in range(pc):
            warp = warps[k]
            wtype = warp.get('type', 'Wavefold')
            type_idx = warp_type_idx(wtype)
            enabled = bool(warp.get('enabled', True))
            # re-derive the q12 values to build the dequant (same math
            # as write_warp, without touching the bit stream twice):
            q12_vals = {}
            for i, spec in enumerate(WARP_PARAMS.get(WARP_TYPE_ORDER[type_idx], [])):
                val = wire_param_value(WARP_TYPE_ORDER[type_idx], spec,
                                       warp.get('params', {}) or {})
                df = wire_param_value(WARP_TYPE_ORDER[type_idx], spec, {})
                lo, hi = wte_param_range(WARP_TYPE_ORDER[type_idx], i)
                if q12_param(val, lo, hi) != q12_param(df, lo, hi):
                    q12_vals[spec[0]] = q12_param(val, lo, hi)
            # mode/window at default arrive as the STRING in the config
            # (the renderer's WARP_FNS read the string; the wire carried
            # the index, dequant == the exact index, so the name maps
            # back 1:1):
            dwp = dequant_warp_params(WARP_TYPE_ORDER[type_idx], q12_vals)
            if WARP_TYPE_ORDER[type_idx] in ('Waveshape', 'CZ Reso'):
                for key in ('Mode', 'Window'):
                    if key in dwp and isinstance(dwp[key], float):
                        lst = WAVESHAPE_MODES if key == 'Mode' else CZ_WINDOWS
                        dwp[key] = lst[int(math.floor(dwp[key] + 0.5)) % len(lst)]
            dq_warps.append({
                'id': f'w_{s}_{k}',
                'type': WARP_TYPE_ORDER[type_idx],
                'enabled': enabled,
                'params': dwp,
            })
            write_warp(w, warp)
        dq_src = {
            'enabled': True,
            'type': src['type'],
            'harmonic': qh * (16.0 / 255.0),
            'phase': qp / 255.0,
            'gain': qg * (2.0 / 255.0),
            'bias': (qb - 127.5) * (2.0 / 255.0),
            'warps': dq_warps,
        }
        if dq_teeth is not None:
            # flat [pos0,width0,amp0, pos1,width1,amp1, ...] -> peak dicts
            dq_src['teeth'] = [
                {'pos': dq_teeth[j * 3], 'width': dq_teeth[j * 3 + 1],
                 'amp': dq_teeth[j * 3 + 2]}
                for j in range(TEETH_PEAKS)
            ]
        dq_sources.append(dq_src)

    # JS renderWave reads perSourceWarp[s] (the warp LIST for slot s); the
    # wire encodes it per slot too, so dequant the same way.
    dq_wave = {
        'name': 'sweep',
        'sources': dq_sources,
        'combine': recipe.get('combine', 'Sum'),
        'modifiers': {
            'invert': bool(recipe.get('invert', False)),
            'mirror': bool(recipe.get('mirror', False)),
        },
        'perSourceWarp': [d['warps'] for d in dq_sources],
        'outputWarp': [],
    }

    oc = min(len(out_warps), 8)
    w.put(oc, 4)
    dq_out = []
    for k in range(oc):
        warp = out_warps[k]
        wtype = warp.get('type', 'Wavefold')
        type_idx = warp_type_idx(wtype)
        q12_vals = {}
        for i, spec in enumerate(WARP_PARAMS.get(WARP_TYPE_ORDER[type_idx], [])):
            val = wire_param_value(WARP_TYPE_ORDER[type_idx], spec,
                                   warp.get('params', {}) or {})
            df = wire_param_value(WARP_TYPE_ORDER[type_idx], spec, {})
            lo, hi = wte_param_range(WARP_TYPE_ORDER[type_idx], i)
            if q12_param(val, lo, hi) != q12_param(df, lo, hi):
                q12_vals[spec[0]] = q12_param(val, lo, hi)
        dwp = dequant_warp_params(WARP_TYPE_ORDER[type_idx], q12_vals)
        if WARP_TYPE_ORDER[type_idx] in ('Waveshape', 'CZ Reso'):
            for key in ('Mode', 'Window'):
                if key in dwp and isinstance(dwp[key], float):
                    lst = WAVESHAPE_MODES if key == 'Mode' else CZ_WINDOWS
                    dwp[key] = lst[int(math.floor(dwp[key] + 0.5)) % len(lst)]
        dq_out.append({
            'id': f'o_{k}',
            'type': WARP_TYPE_ORDER[type_idx],
            'enabled': bool(warp.get('enabled', True)),
            'params': dwp,
        })
        write_warp(w, warp)
    dq_wave['outputWarp'] = dq_out

    # The remaining 15 waves: empty (combine Sum, no sources, no warps) —
    # both renderers produce an all-zero row for these.
    empty_wave = lambda: {
        'name': 'empty',
        'sources': [{'enabled': False, 'type': 'Sine', 'harmonic': 1.0,
                     'phase': 0.0, 'gain': 1.0, 'bias': 0.0, 'warps': []}
                    for _ in range(4)],
        'combine': 'Sum',
        'modifiers': {'invert': False, 'mirror': False},
        'perSourceWarp': [[], [], [], []],
        'outputWarp': [],
    }
    # NOTE: empty waves must also be ENCODED into the bit stream — but the
    # loop below already encoded only wave 0; extend the writer with the
    # 15 empty waves (same fields, all zero).
    for f in range(1, 16):
        w.put(combine_idx('Sum'), 3)
        w.put(0, 1)  # invert
        w.put(0, 1)  # mirror
        w.put(0, 4)  # v3: src_count = 0
        w.put(0, 4)  # out_cnt
    dequant_waves = [dq_wave] + [empty_wave() for _ in range(15)]
    return w.to_bytes(), dequant_waves


def make_packet_from_recipe(recipe: dict):
    compact, dq = encode_recipe(recipe)
    crc = zlib.crc32(compact) & 0xFFFFFFFF
    body = zlib.compressobj(
        level=6, method=zlib.DEFLATED, wbits=-15  # raw deflate, like pako
    )
    comp = body.compress(compact) + body.flush()
    hdr = bytes([0x57, 0x54, 0x04, 4, 1])  # v4
    hdr += struct.pack("<I", crc) + struct.pack("<H", len(compact))
    return hdr + comp, compact, dq


# ---------------------------------------------------------------------------
# Default built-in doc (original behaviour)
# ---------------------------------------------------------------------------

def encode_compact_default():
    # 16 waves: wave 0 = sine1 built-in, waves 1..15 empty.
    w = BitWriter()
    for frame in range(16):
        w.put(0, 3)  # combine = Sum
        w.put(0, 1)  # invert
        w.put(0, 1)  # mirror
        # v3: packed source count (1 for frame 0, else 0)
        w.put(1 if frame == 0 else 0, 4)
        if frame == 0:
            w.put(source_type_idx('Sine'), 5)  # type = Sine
            w.put(q8_harmonic(1.0), 8)
            w.put(q8_phase(0.0), 8)
            w.put(q8_gain(1.0), 8)
            w.put(q8_bias(0.0), 8)
            w.put(0, 3)  # psr_cnt = 0
        w.put(0, 4)  # out_cnt = 0
    return w.to_bytes()


def make_packet():
    compact = encode_compact_default()
    crc = zlib.crc32(compact) & 0xFFFFFFFF
    body = zlib.compressobj(
        level=6, method=zlib.DEFLATED, wbits=-15  # raw deflate, like pako
    )
    comp = body.compress(compact) + body.flush()
    hdr = bytes([0x57, 0x54, 0x04, 4, 1])  # v4
    hdr += struct.pack("<I", crc) + struct.pack("<H", len(compact))
    return hdr + comp, compact


# ---------------------------------------------------------------------------
# Harness I/O
# ---------------------------------------------------------------------------

def parse(out: str):
    lines = [l for l in out.strip().splitlines() if l]
    frame = json.loads(lines[0])["frame"]
    frow = json.loads(lines[1])["float"]
    assert len(frame) == 256 and len(frow) == 256
    return frame, frow


def run_harness(hbin: str, packet: bytes):
    """Run the harness on a packet (b64: route) -> (frame16, float_row)."""
    import base64
    b64 = "b64:" + base64.b64encode(packet).decode()
    out = subprocess.run([hbin, "--packet", b64],
                         capture_output=True, text=True, timeout=60)
    if out.returncode != 0:
        raise RuntimeError(f"harness exited {out.returncode}: "
                           f"{out.stderr.strip()[:400]}")
    return parse(out.stdout)


# ---------------------------------------------------------------------------
# Self-check (original sine1 behaviour)
# ---------------------------------------------------------------------------

def check(hbin: str, path: str) -> bool:
    # Dequantized values the C++ decoder will produce for this doc.
    h = q8_harmonic(1.0) * (16.0 / 255.0)
    g = q8_gain(1.0) * (2.0 / 255.0)
    b = (q8_bias(0.0) - 127.5) * (2.0 / 255.0)  # bias 0 -> q 128 -> +0.00392

    out = subprocess.run([hbin, "--packet", path],
                         capture_output=True, text=True)
    if out.returncode != 0:
        print(f"[FAIL] --packet exited {out.returncode}: {out.stderr.strip()}")
        return False
    frame, frow = parse(out.stdout)

    # The b64: argument route must decode to the exact same rows (it feeds
    # the SAME wte_wire_decode; under node it is the only host-data route,
    # so keep it exercised here).
    import base64
    b64 = "b64:" + base64.b64encode(open(path, "rb").read()).decode()
    out2 = subprocess.run([hbin, "--packet", b64],
                          capture_output=True, text=True)
    if out2.returncode != 0 or parse(out2.stdout) != (frame, frow):
        print(f"[FAIL] --packet b64: route differs (exit {out2.returncode}: "
              f"{out2.stderr.strip()})")
        return False

    max_i = max_f = 0.0
    for i in range(256):
        t = i / 255.0
        v = g * math.sin(2.0 * math.pi * h * t) + b
        v = max(-1.0, min(1.0, v))
        ref16 = max(-32768, min(32767, int(v * 32767.0)))
        max_i = max(max_i, abs(frame[i] - ref16))
        max_f = max(max_f, abs(frow[i] - v))

    ok = max_i <= 3
    print(f"[{'PASS' if ok else 'FAIL'}] packet  decoded ok, max|d int16| = "
          f"{max_i} LSB (limit 3), max|d float| = {max_f:.3e} "
          f"(after 8-bit quantization: h={h:.6f}, g={g:.6f}, b={b:.6f})")
    return ok


def main():
    args = [a for a in sys.argv[1:] if a not in ("--no-check", "--print-dequant")]
    flags = [a for a in sys.argv[1:] if a in ("--no-check", "--print-dequant")]
    write_only = "--no-check" in flags

    # Recipe mode: first arg is a .json recipe.
    if args and args[0].endswith('.json'):
        recipe = json.load(open(args[0]))
        pkt, compact, dq = make_packet_from_recipe(recipe)
        out_path = args[1] if len(args) > 1 else "recipe.wte"
        with open(out_path, "wb") as f:
            f.write(pkt)
        print(f"wrote {out_path}: {len(pkt)} bytes (compact {len(compact)})")
        if "--print-dequant" in flags:
            dq_path = args[2] if len(args) > 2 else "dequant.json"
            with open(dq_path, "w") as f:
                json.dump(dq, f)
            print(f"wrote {dq_path} (16 dequantized WaveConfigs)")
        return 0

    # Default built-in mode.
    path = args[0] if args else "test_sine1.wte"
    pkt, compact = make_packet()
    with open(path, "wb") as f:
        f.write(pkt)
    print(f"wrote {path}: {len(pkt)} bytes "
          f"(header 11 + raw-deflate {len(pkt) - 11}; compact {len(compact)})")
    if write_only:
        return 0
    return 0 if check("./wte_harness", path) else 1


if __name__ == "__main__":
    sys.exit(main())
