#!/usr/bin/env python3
"""
make_packet.py — build serialized WTE wire packets for the harness
(--packet path), byte-compatible with the C++ reference encoder
wte_wire_encode (drone-osc/osc_wte_wire.h) and the web encoder
(wte_compress.ts).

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
         "sources": [  // 0..8 entries (slot s of the wave); rest disabled
           { "type": "Sine", "h": 1, "p": 0, "g": 1, "b": 0,
             "warps": [ {"type": "Waveshape", "enabled": true,
                          "params": {"Mode": "Atan", "Drive": 2}} ],
             "teeth": [ {"pos": 0.25, "width": 1.0, "amp": 0.7} ] }  // Teeth only
         ],
         "out": [ {"type": "Exponent", "params": {"Power": 2}} ]
       }
     "type" names are the SOURCE_TYPES / WARP_TYPE_ORDER strings from
     websim/app/src/lib/editor/types.ts (index == the wire type,
     in the SAME order the C++ decoder expects — sourceTypeIdx(name),
     NOT warpTypeIdx). "warps" is the per-source warp stack for that
     source slot (psr, 3-bit count, clamped to 7 like the TS encoder);
     "out" is the output warp stack (4-bit count, clamped to 8).

     --print-dequant DQ.json additionally writes the 16 dequantized
     WaveConfig objects (f64, EXACTLY what the C++ decoder produces,
     plus the warp param floats) — the input for the JS golden
     (render.ts makeWavetable) in sweep.py.

Packet layout (osc_wte_wire.h, WIRE v5 — REPORT §27):
    [ magic 3 B 0x57 0x54 0x05 ][ version 1 B = 5 ][ flags 1 B bit0=deflate ]
    [ crc32 4 B LE of the COMPACT stream ][ raw_len 2 B LE = len(compact) ]
    [ body = compact | raw-deflate(compact) ]

v5 compact bitstream (MSB-first), document-adaptive entropy coding:
    tables: 31 x 4-bit source-type Huffman LENGTHS + 16 x 4-bit warp-type
             lengths (canonical codes, RFC 1951 3.2.2 — both sides rebuild
             the same codes from the lengths; 0 = symbol absent, single
             present symbol = length 1)
    per wave x16: combine 3 b, invert 1 b, mirror 1 b, src_count 4 b
      per enabled source: HUFF(srcType), harmonic/phase/gain/bias 4 x 8 b,
        [Teeth block, type 30 ONLY], psr_cnt 3 b + per-warp:
          HUFF(warpType), enabled 1 b, SPARSE PARAM MASK,
          per non-default param: DELTA VALUE
      out_cnt 4 b + same warp encoding.

  SPARSE PARAM MASK (16-bit warp / 24-bit teeth): flag 1 b; 1 -> k (4/5 b)
  + k set-bit indices (4/5 b each, ascending) when k <= 3; 0 -> raw mask.

  DELTA VALUE: D = q - qdef (NONZERO — the mask omits D == 0):
      01 | sign 1 b | |D| 5 b   (|D| <= 31)
      10 | sign 1 b | |D| 7 b   (|D| <= 127)
      11 | q 12 b (full quantized value)

  Teeth block: SPARSE 24-bit mask over peak-major fields
  (p = peak*3 + field: 0 = pos q8, 1 = width sig-grid idx 4 b (v5: v4's
   3 bits truncated the grid's 9th value), 2 = amp q12), then per set bit:
   pos 8 b RAW, width 4 b RAW, amp DELTA
  (qdef = q12(0.0, -1, 1) = 2048; a default-omitted amp decodes to the
  EXACT 0.0 = peak OFF).

Quantization (must mirror osc_wte_wire.h / wte_compress.ts, f64):
    harmonic: q = round(v * 255/16)        dequant: q * 16/255
    phase:    q = round(v * 255)           dequant: q * 1/255
    gain:     q = round(v * 255/2)         dequant: q * 2/255
    bias:     q = round(v * 255/2 + 127.5) dequant: (q - 127.5) * 2/255
    warp params / teeth amp: q12 in per-param [lo, hi) (wte_param_range);
    a param at its catalog default (post-quant) is omitted (mask bit 0).

NOTE on bias: the wire has no exact 0 for bias — bias 0 quantizes to
q = 128 and dequantizes to (128-127.5)*2/255 = +0.0039216 (a CONSISTENT
quirk of both encoders; the JS golden uses the dequantized value too).

Outer deflate: the C++ encoder has no deflate COMPRESSOR (only the tinfl
decompressor on the decode path), so the C++/Python encoders always emit
the RAW coded stream (flags bit0 = 0). The TS web encoder is HYBRID — it
deflates (pako raw, level 9) when that is smaller (zero-heavy docs like
GUL) — and the device decoder handles both via the flags byte. The COMPACT
stream is identical either way (that is the --reencode byte-identity gate).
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

MAX_WARP_PARAMS = 16


def source_type_idx(name: str) -> int:
    """Index of the SOURCE name in SOURCE_TYPES (order == the wire type the
    C++ decoder expects). THE line-233 fix: the web encoder used
    warpTypeIdx here, which scrambled every non-matching source."""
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
# WIRE v5 — entropy coding (REPORT §27). Mirrors wte_wire_encode_v5 /
# wte_wire_decode in osc_wte_wire.h and the v5 section of wte_compress.ts
# 1:1; the three (TS / C++ / Python) MUST stay bit-identical.
# ---------------------------------------------------------------------------

def build_huffman(freqs):
    """Canonical Huffman over `freqs` (one entry per catalog symbol).
    Returns (lens, code): code LENGTHS (0 = absent) plus the canonical
    codes. MIRROR of buildHuffman() in wte_compress.ts — deterministic
    creation-order tie-break (leaves created first in symbol order,
    internal nodes in merge order; nodes sorted by (freq asc, order asc)),
    DEFLATE canonical assignment (RFC 1951 3.2.2):
    next_code[1] = 0; next_code[len+1] = (first_code[len] + count[len]) << 1.
    The C++ encoder (wte_huff_lengths / wte_huff_codes) mirrors this too,
    so all three encoders emit byte-identical tables."""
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
            raise ValueError('wte: Huffman depth > 15 (4-bit lengths)')
    code = [0] * n
    nxt = 0  # next_code[1]
    for ln in range(1, 16):
        c = nxt
        for s in range(n):
            if lens[s] == ln:
                code[s] = c
                c += 1
        nxt = c << 1  # c == first_code + (number assigned this length)
    return lens, code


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


# ---- v5 quantized fields (mirrors the V5Warp/V5Src/V5Teeth/V5Wave TS) ----

def warp_quant(wtype_idx: int, warp):
    """Mirror of warpQuant() in wte_compress.ts: 16 q12 slots (0-filled) +
    the 16 catalog-default q12 slots."""
    name = WARP_TYPE_ORDER[wtype_idx]
    catalog = WARP_PARAMS.get(name, [])
    qs = [0] * MAX_WARP_PARAMS
    defs = [0] * MAX_WARP_PARAMS
    params = (warp or {}).get('params', {}) or {}
    for i, spec in enumerate(catalog[:MAX_WARP_PARAMS]):
        v = wire_param_value(name, spec, params)
        d = wire_param_value(name, spec, {})
        lo, hi = wte_param_range(name, i)
        qs[i] = q12_param(v, lo, hi)
        defs[i] = q12_param(d, lo, hi)
    return {'t': wtype_idx,
            'en': 1 if (warp and warp.get('enabled', True)) else 0,
            'qs': qs, 'def': defs}


def teeth_quant(src: dict):
    """Mirror of teethQuant(): 24 (peak-major) q values + their defaults."""
    peaks = src.get('teeth') or []
    qs = [0] * (TEETH_PEAKS * 3)
    defs = [0] * (TEETH_PEAKS * 3)
    for p in range(TEETH_PEAKS * 3):
        pk = peaks[(p // 3)] if (p // 3) < len(peaks) else \
            {'pos': 0.0, 'width': TEETH_SIG_GRID[TEETH_SIG_DEFAULT], 'amp': 0.0}
        f = p % 3
        if f == 0:
            qs[p], defs[p] = q8_phase(float(pk.get('pos', 0.0))), 0
        elif f == 1:
            qs[p], defs[p] = (
                teeth_width_idx(float(pk.get('width', TEETH_SIG_GRID[TEETH_SIG_DEFAULT]))),
                TEETH_SIG_DEFAULT)
        else:
            qs[p], defs[p] = (
                q12_param(float(pk.get('amp', 0.0)), -1.0, 1.0),
                q12_param(0.0, -1.0, 1.0))
    return {'qs': qs, 'def': defs}


def wave_quant(wave):
    """Mirror of waveQuant(): ONE recipe wave -> quantized fields.
    `wave` None = empty wave (Sum, no sources, no warps)."""
    wave = wave or {}
    sources = wave.get('sources', []) or []
    out_warps = wave.get('out', []) or []
    sc = min(len(sources), 8)  # v3: packed source count (0..8)
    srcs = []
    for s in range(sc):
        src = sources[s]
        t = source_type_idx(src['type'])
        srcs.append({
            't': t,
            'h': q8_harmonic(float(src.get('h', 1.0))),
            'p': q8_phase(float(src.get('p', 0.0))),
            'g': q8_gain(float(src.get('g', 1.0))),
            'b': q8_bias(float(src.get('b', 0.0))),
            'teeth': teeth_quant(src) if t == TEETH_TYPE_IDX else None,
            'warps': [warp_quant(warp_type_idx(w.get('type', 'Wavefold')), w)
                      for w in (src.get('warps') or [])[:7]],  # 3-bit field
        })
    return {
        'c': combine_idx(wave.get('combine', 'Sum')),
        'i': 1 if wave.get('invert') else 0,
        'm': 1 if wave.get('mirror') else 0,
        'sc': sc, 'srcs': srcs,
        'out': [warp_quant(warp_type_idx(w.get('type', 'Wavefold')), w)
                for w in out_warps[:8]],  # 4-bit field
    }


def v5_frequencies(V, kind: str):
    """Symbol frequencies over a quantized document (source types / warp
    types). Mirror of v5Frequencies() in wte_compress.ts."""
    n = len(SOURCE_TYPES) if kind == 'src' else len(WARP_TYPE_ORDER)
    f = [0] * n
    for vw in V:
        if kind == 'src':
            for s in vw['srcs']:
                f[s['t']] += 1
        else:
            for s in vw['srcs']:
                for wp in s['warps']:
                    f[wp['t']] += 1
            for wp in vw['out']:
                f[wp['t']] += 1
    return f


# ---- v5 bit writers (mirrors writeV5* in wte_compress.ts) ------------------

def write_v5_tables(w: BitWriter, slens, wlens):
    for l in slens:
        w.put(l, 4)
    for l in wlens:
        w.put(l, 4)


def write_v5_mask(w: BitWriter, mask: int, n_params: int, nk: int, iw: int):
    """Sparse mask: flag(1); 1 -> k (nk bits) + k set-bit indices (iw bits
    each, ascending); 0 -> raw n_params-bit mask. The encoder picks sparse
    iff k <= 3."""
    k = bin(mask).count('1')
    if k <= 3:
        w.put(1, 1)
        w.put(k, nk)
        for i in range(n_params):
            if mask & (1 << i):
                w.put(i, iw)
    else:
        w.put(0, 1)
        w.put(mask, n_params)


def write_v5_value(w: BitWriter, q: int, qdef: int):
    """Adaptive q12 value: D = q - qdef (NONZERO — the mask omits D == 0)."""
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


def write_v5_warp(w: BitWriter, wp, hcode, hlens):
    w.put(hcode[wp['t']], hlens[wp['t']])
    w.put(wp['en'], 1)
    mask = 0
    for i in range(MAX_WARP_PARAMS):
        if wp['qs'][i] != wp['def'][i]:
            mask |= 1 << i
    write_v5_mask(w, mask, MAX_WARP_PARAMS, 4, 4)
    for i in range(MAX_WARP_PARAMS):
        if mask & (1 << i):
            write_v5_value(w, wp['qs'][i], wp['def'][i])


def write_v5_teeth(w: BitWriter, t):
    mask = 0
    for p in range(TEETH_PEAKS * 3):
        if t['qs'][p] != t['def'][p]:
            mask |= 1 << p
    write_v5_mask(w, mask, TEETH_PEAKS * 3, 5, 5)
    for p in range(TEETH_PEAKS * 3):
        if not (mask & (1 << p)):
            continue
        f = p % 3
        if f == 0:
            w.put(t['qs'][p], 8)
        elif f == 1:
            w.put(t['qs'][p], 4)  # v5: 4-bit — the 9-entry sig grid needs idx 8
        else:
            write_v5_value(w, t['qs'][p], t['def'][p])


def write_v5_wave(w: BitWriter, vw, shcode, shlens, whcode, whlens):
    w.put(vw['c'], 3)
    w.put(vw['i'], 1)
    w.put(vw['m'], 1)
    w.put(vw['sc'], 4)
    for s in vw['srcs']:
        w.put(shcode[s['t']], shlens[s['t']])
        w.put(s['h'], 8)
        w.put(s['p'], 8)
        w.put(s['g'], 8)
        w.put(s['b'], 8)
        if s['teeth']:
            write_v5_teeth(w, s['teeth'])
        w.put(len(s['warps']), 3)
        for wp in s['warps']:
            write_v5_warp(w, wp, whcode, whlens)
    w.put(len(vw['out']), 4)
    for wp in vw['out']:
        write_v5_warp(w, wp, whcode, whlens)


# ---------------------------------------------------------------------------
# Dequantization (what the C++ decoder produces — input for the JS golden)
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


def dequant_v5_warp(wp, tag: str) -> dict:
    name = WARP_TYPE_ORDER[wp['t']]
    q12_vals = {}
    for i, (key, _kind, _d) in enumerate(WARP_PARAMS.get(name, [])):
        if wp['qs'][i] != wp['def'][i]:
            q12_vals[key] = wp['qs'][i]
    dwp = dequant_warp_params(name, q12_vals)
    # mode/window at default arrive as the STRING in the config (the
    # renderer's WARP_FNS read the string; the wire carried the index,
    # dequant == the exact index, so the name maps back 1:1):
    if name in ('Waveshape', 'CZ Reso'):
        for key in ('Mode', 'Window'):
            if key in dwp and isinstance(dwp[key], float):
                lst = WAVESHAPE_MODES if key == 'Mode' else CZ_WINDOWS
                dwp[key] = lst[int(math.floor(dwp[key] + 0.5)) % len(lst)]
    return {
        'id': tag,
        'type': name,
        'enabled': bool(wp['en']),
        'params': dwp,
    }


def dequant_v5_source(s) -> dict:
    dq = {
        'enabled': True,
        'type': SOURCE_TYPES[s['t']],
        'harmonic': s['h'] * (16.0 / 255.0),
        'phase': s['p'] / 255.0,
        'gain': s['g'] * (2.0 / 255.0),
        'bias': (s['b'] - 127.5) * (2.0 / 255.0),
        'warps': [],
    }
    if s['teeth']:
        # WIRE SEMANTICS (Phase B, REPORT §25): an OMITTED amp (q == qdef)
        # decodes to EXACTLY 0.0 on the device (not dequant(2048) = +1/4095 —
        # an off-peak must contribute exactly nothing, or the morph leaks).
        # The C++ decoder mirrors this (`amp = 0.0` when the mask bit is 0);
        # the JS golden agrees (0 · exp == 0). pos/width have no such quirk:
        # their omitted default dequantizes exactly to the catalog default.
        dq['teeth'] = [
            {'pos': s['teeth']['qs'][j * 3] / 255.0,
             'width': TEETH_SIG_GRID[min(s['teeth']['qs'][j * 3 + 1], TEETH_SIG_DEFAULT + 5)],
             'amp': 0.0 if s['teeth']['qs'][j * 3 + 2] == s['teeth']['def'][j * 3 + 2]
                     else -1.0 + (s['teeth']['qs'][j * 3 + 2] / 4095.0) * 2.0}
            for j in range(TEETH_PEAKS)
        ]
    for k, wp in enumerate(s['warps']):
        dq['warps'].append(dequant_v5_warp(wp, f'w_{k}'))
    return dq


def dequant_v5_wave(vw) -> dict:
    dq_sources = [dequant_v5_source(s) for s in vw['srcs']]
    return {
        'name': 'sweep',
        'sources': dq_sources,
        'combine': COMBINE_ORDER[vw['c']],
        'modifiers': {
            'invert': bool(vw['i']),
            'mirror': bool(vw['m']),
        },
        'perSourceWarp': [d['warps'] for d in dq_sources],
        'outputWarp': [dequant_v5_warp(wp, f'o_{k}') for k, wp in enumerate(vw['out'])],
    }


EMPTY_DQ_WAVE = lambda: {  # noqa: E731
    'name': 'empty',
    'sources': [{'enabled': False, 'type': 'Sine', 'harmonic': 1.0,
                 'phase': 0.0, 'gain': 1.0, 'bias': 0.0, 'warps': []}
                for _ in range(4)],
    'combine': 'Sum',
    'modifiers': {'invert': False, 'mirror': False},
    'perSourceWarp': [[], [], [], []],
    'outputWarp': [],
}


# ---------------------------------------------------------------------------
# Document encode (16 waves) + packet framing
# ---------------------------------------------------------------------------

def encode_doc(waves):
    """Encode 16 recipe waves (None = empty) as the v5 compact stream.

    Returns (compact_bytes, dequant_waves) where dequant_waves is the list
    of 16 WaveConfig dicts in the exact shape render.ts makeWavetable
    consumes (v4-compatible: non-None waves keep their recipe identity via
    the dequant of their quantized fields)."""
    V = [wave_quant(w) for w in waves]
    slens, shcode = build_huffman(v5_frequencies(V, 'src'))
    wlens, whcode = build_huffman(v5_frequencies(V, 'warp'))
    w = BitWriter()
    write_v5_tables(w, slens, wlens)
    for vw in V:
        write_v5_wave(w, vw, shcode, slens, whcode, wlens)
    dq = [dequant_v5_wave(vw) if waves[f] is not None else EMPTY_DQ_WAVE()
          for f, vw in enumerate(V)]
    return w.to_bytes(), dq


def frame_packet(compact: bytes) -> bytes:
    """11-byte header + RAW coded stream (flags bit0 = 0 — the C++ encoder
    has no deflate compressor; see the module docstring)."""
    crc = zlib.crc32(compact) & 0xFFFFFFFF
    hdr = bytes([0x57, 0x54, 5, 5, 0])  # magic + version 5, no outer deflate
    hdr += struct.pack('<I', crc) + struct.pack('<H', len(compact))
    return hdr + compact


def make_packet_from_recipe(recipe: dict):
    """ONE wave (the recipe) as wave 0 of a 16-wave document.

    Returns (packet_bytes, compact_bytes, dequant_waves) — the same
    interface sweep.py consumes (dequant_waves = 16 WaveConfig dicts,
    wave 0 = the recipe dequantized, 1..15 empty)."""
    compact, dq = encode_doc([recipe] + [None] * 15)
    return frame_packet(compact), compact, dq


def make_packet_from_doc(waves):
    """A FULL 16-wave document (list of 16 recipe dicts; None/absent =
    empty). Verification helper: the document-wide Huffman tables only get
    their full exercise when more than one wave carries symbols. Returns
    (packet_bytes, compact_bytes, dequant_waves)."""
    assert len(waves) == 16, f"make_packet_from_doc: expected 16 waves, got {len(waves)}"
    compact, dq = encode_doc([w if w is not None else None for w in waves])
    return frame_packet(compact), compact, dq


# ---------------------------------------------------------------------------
# Default built-in doc (original behaviour)
# ---------------------------------------------------------------------------

def make_packet():
    recipe = {
        'combine': 'Sum', 'invert': False, 'mirror': False,
        'sources': [{'type': 'Sine', 'h': 1.0, 'p': 0.0, 'g': 1.0, 'b': 0.0,
                     'warps': []}],
        'out': [],
    }
    compact, _dq = encode_doc([recipe] + [None] * 15)
    return frame_packet(compact), compact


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

    # Recipe mode: first arg is a .json recipe (ONE wave) or a LIST of 16
    # (a full document — the verification path for the document-wide
    # Huffman tables).
    if args and args[0].endswith('.json'):
        data = json.load(open(args[0]))
        out_path = args[1] if len(args) > 1 else ("doc.wte" if isinstance(data, list) else "recipe.wte")
        if isinstance(data, list):
            pkt, compact, dq = make_packet_from_doc(data)
        else:
            pkt, compact, dq = make_packet_from_recipe(data)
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
          f"(header 11 + raw {len(pkt) - 11}; compact {len(compact)})")
    if write_only:
        return 0
    return 0 if check("./wte_harness", path) else 1


if __name__ == "__main__":
    sys.exit(main())
