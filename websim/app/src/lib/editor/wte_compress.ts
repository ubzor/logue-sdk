// Wire-format compressor for the /editor document (the 16 WaveConfig recipes).
//
// WEB-SIDE mirror of drone-osc/osc_wte_wire.h. It must produce a byte-identical
// COMPACT stream to the C++ reference encoder (wte_wire_encode) so the device
// decoder (wte_wire_decode) round-trips exactly. v5: the compact stream is the
// entropy-coded document (Huffman tables + waves, NO outer deflate) wrapped in
// the 11-byte packet header; the resulting Uint8Array is handed to the wasm
// `setWteDocument` binding.
//
// Layout (MSB-first bit packing, mirrors osc_wte_wire.h):
//
// v5 (2026-12-04, REPORT §27) — entropy coding of the v4 bitstream:
//   TABLES (once per document):
//     31 × 4-bit source-type code lengths (catalog order, 0 = absent)
//     16 × 4-bit warp-type code lengths  (catalog order, 0 = absent)
//     (canonical Huffman — the code is derived from the lengths by the
//      standard DEFLATE construct on BOTH sides, so only lengths are sent)
//   per wave (16): combine(3) | invert(1) | mirror(1) | src_count(4)
//     per enabled source:
//       type: HUFF(source) | harmonic(8) | phase(8) | gain(8) | bias(8)
//       if type == Teeth(30): teeth mask (sparse) + teeth values
//       psr_count(3); per warp: WARP
//     out_count(4); per warp: WARP
//   WARP:
//     type: HUFF(warp) | enabled(1)
//     mask (sparse): flag(1); flag=1 -> k(4) + k × 4-bit set-bit indices,
//                    flag=0 -> raw 16-bit mask   (encoder: sparse iff k<=3)
//     per set param (asc): adaptive q12 value:
//        01 | sign(1) | mag(5)   |Δ|<=31
//        10 | sign(1) | mag(7)   |Δ|<=127
//        11 | raw(12)            otherwise      (Δ = q − qdef, != 0)
//   teeth mask (sparse): flag(1); flag=1 -> k(5) + k × 5-bit indices,
//                        flag=0 -> raw 24-bit mask
//   teeth value per set param: pos=raw 8, width=raw 4 (v5: widened from v4's
//        3 bits — the 9-entry sig grid needs idx 8 = σ 9.0), amp=adaptive q12.
//
// Quant (mirrors osc_wte_wire.h): harmonic 8b 0..16, phase 8b 0..1, gain 8b
// 0..2, bias 8b -1..1, warp params 12b in per-param [lo,hi) (wteParamRange). A
// warp param == its catalog default (post-quant) is omitted (mask bit 0).
//
// Packet header (11 B): magic 3B (0x57 0x54 0xNN, NN = version) | version 1B
// | flags 1B (bit0=deflate) | crc32 4B LE (over compact) | raw_len 2B LE
// (compact len).
// Outer deflate is OPTIONAL (the encoder picks the smaller of raw vs
// raw-deflate per document). The device decodes the body accordingly:
// flag=1 -> no-alloc miniz tinfl inflate, then the bitstream; flag=0 -> the
// body IS the compact stream. CRC is always checked on the COMPACT stream.

import { deflate } from 'pako';
import {
	WARP_META, WAVESHAPE_MODES, CZ_WINDOWS, SOURCE_TYPES,
	TEETH_SIG_GRID, TEETH_SIG_DEFAULT, TEETH_PEAKS, teethWidthIdx, defaultTeethPeak,
} from './types';
import type { ParamSpec, WarpParams, WaveshapeMode, CzWindow, WarpType } from './types';

// ---- catalog constants (mirror types.ts / osc_wte_doc.h) -------------------
const WAVE_COUNT = 16;
// v3 (2026-12-03): the wire carries up to 8 packed source slots
// (WTE_SOURCES_PER_WAVE in osc_wte_doc.h). Stage 2: the editor model is
// variable 1..8 (packed, live voices only) — the encoder stays generic over
// the actual `sources` array, capped here.
const MAX_SOURCES_PER_WAVE = 8;
const MAX_WARPS_PER_STACK = 8;
const MAX_WARP_PARAMS = 16; // v2: was 9; Additive Ultra has 16 params
// v2 (2026-12-03): warp param mask widened 9 -> 16 bits (see WTE_WIRE_VERSION).
// v3 (2026-12-03): 8 source slots — the per-slot 1-bit enabled flag is
// replaced by one 4-bit packed source count per wave (enabled sources
// occupy slots 0..n-1; n=0 = empty wave). 4 bits instead of the planned
// 3 because the count must also encode 0 (a 3-bit 1..8 field cannot).
// v4 (2026-12-04): the Teeth source (type 30) — after a source's standard
// fields, a type-30 source carries a 24-bit non-default mask over its 24
// teeth params + the non-default values (asc order). Classic shapes carry
// no extra bits — their source layout is byte-identical to v3 (only the
// version bytes differ). REPORT §25.
// v5 (2026-12-04): entropy coding (REPORT §27) — per-document canonical
// Huffman over the source/warp type fields (code lengths sent once, 4 bits
// each), SPARSE masks (flag + k set-bit indices instead of the raw 16/24-bit
// mask when k<=3), and Δ-CODED q12 param values (2-bit flag + sign + 5/7-bit
// magnitude vs the catalog-default q12). harmonic/phase/gain/bias keep their
// v4 widths (the harmonic q8 spans all 256 values — recipes use non-integer
// h — so it cannot shrink to 5 bits). The decoder rejects v4 and below.
const WTE_WIRE_VERSION = 5; // must match WTE_WIRE_VERSION in osc_wte_wire.h
// The Teeth source type id (30 — index in SOURCE_TYPES / the 5-bit wire field).
const TEETH_TYPE_IDX = SOURCE_TYPES.indexOf('Teeth');

// Catalog order (index == C++ type id). Mirror of WARP_TYPE_ORDER in
// serialize.ts and the WTE_WARP_* enum in osc_wte_doc.h.
const WARP_TYPE_ORDER = [
  'Wavefold', 'Hard Sync', 'FM', 'Waveshape', 'Bitcrush', 'Exponent',
  'CZ Reso', 'Bend', 'PWM', 'Asym', 'Formant', 'Spectral Tilt', 'Ring Mod',
  'Additive Shape', 'Additive Hi', 'Additive Ultra',
];
function warpTypeIdx(name: string): number {
  const i = WARP_TYPE_ORDER.indexOf(name);
  return i >= 0 ? i : 0;
}

// SOURCE-catalog order (index == the 5-bit wire source type, in the SAME
// order the C++ decoder expects — see SOURCE_TYPES in types.ts and the
// type switch in osc_wte_render.h). Distinct from warpTypeIdx: the source
// and warp catalogs only coincide by accident for the first few names, so
// reusing warpTypeIdx() here scrambled every non-matching source type.
function sourceTypeIdx(name: string): number {
  const i = (SOURCE_TYPES as readonly string[]).indexOf(name);
  return i >= 0 ? i : 0;
}

// Combine mode name -> index (0..5). Mirror of COMBINE_ORDER / WTE_COMBINE_*.
const COMBINE_ORDER = ['Sum', 'Multiply', 'Min', 'Max', 'AM', 'Wrap'];
function combineIdx(mode: string): number {
  const i = COMBINE_ORDER.indexOf(mode);
  return i >= 0 ? i : 0;
}

// ---- quantization (mirror osc_wte_wire.h) -----------------------------------
function q8HarmonicQuant(v: number): number {
  v = Math.max(0, Math.min(16, v));
  return Math.round(v * (255 / 16));
}
function q8PhaseQuant(v: number): number {
  v = Math.max(0, Math.min(1, v));
  return Math.round(v * 255);
}
function q8GainQuant(v: number): number {
  v = Math.max(0, Math.min(2, v));
  return Math.round(v * (255 / 2));
}
function q8BiasQuant(v: number): number {
  v = Math.max(-1, Math.min(1, v));
  return Math.round(v * (255 / 2) + 127.5);
}
function q12ParamQuant(v: number, lo: number, hi: number): number {
  let t = hi > lo ? (v - lo) / (hi - lo) : 0;
  t = Math.max(0, Math.min(1, t));
  return Math.round(t * 4095);
}

// Per-param [lo,hi) for quantization. MUST match wte_param_range() in
// osc_wte_wire.h and the editor slider ranges (types.ts WARP_META). `key` is
// the index of the param within the warp's catalog (0..param_count-1).
function wteParamRange(typeIdx: number, key: number): [number, number] {
  const t = WARP_TYPE_ORDER[typeIdx];
  switch (t) {
    case 'Wavefold':     return key === 0 ? [0, 4] : [-1, 1];
    case 'Hard Sync':    return [0, 4];
    case 'FM':           return key === 0 ? [0, 8] : [0, 4];
    case 'Waveshape':    return key === 0 ? [0, 4] : [0, 4];
    case 'Bitcrush':     return key === 0 ? [1, 16] : [0, 1];
    case 'Exponent':     return [0.1, 8];
    case 'CZ Reso':      return key === 0 ? [0, 1] : [0, 2];
    case 'Bend':         return [-1, 1];
    case 'PWM':          return [0, 1];
    case 'Asym':         return [-1, 1];
    case 'Formant':      return [-1, 1];
    case 'Spectral Tilt': return key === 0 ? [0, 2] : [0, 1];
    case 'Ring Mod':     return key === 0 ? [0, 8] : [0, 1];
    case 'Additive Shape': return key < 8 ? [-1, 1] : [0, 1];
    case 'Additive Hi':    return key < 8 ? [-1, 1] : [0, 1];
    case 'Additive Ultra': return key < 15 ? [-1, 1] : [0, 1];
    default:             return [0, 1];
  }
}

// ---- Bit writer (MSB-first, mirror BitWriter in osc_wte_wire.h) --------------
class BitWriter {
  buf: Uint8Array;
  cap: number;
  pos = 0; // bits written
  overflow = false;

  constructor(buf: Uint8Array, cap: number) {
    this.buf = buf;
    this.cap = cap;
  }

  put(v: number, n: number) {
    for (let i = 0; i < n; i++) {
      const byte = this.pos >> 3;
      if (byte >= this.cap) { this.overflow = true; return; }
      const bit = (v >> (n - 1 - i)) & 1; // MSB-first
      if (bit) this.buf[byte] |= 1 << (7 - (this.pos & 7));
      this.pos++;
    }
  }

  byteLen(): number { return (this.pos + 7) >> 3; }
}

// ---- CRC-32 (IEEE, bit-by-bit, mirror wte_crc32) -----------------------------
function crc32(data: Uint8Array): number {
  let c = 0xffffffff;
  for (let i = 0; i < data.length; i++) {
    c ^= data[i];
    for (let b = 0; b < 8; b++) c = (c >>> 1) ^ (0xedb88320 & (-(c & 1)));
  }
  return (c ^ 0xffffffff) >>> 0;
}

// ---- param helpers ----------------------------------------------------------
// Map ONE WarpItem param slot to the FLOAT the wire carries. Params are
// walked in catalog order (WARP_META[type].params — the same key order the
// C++ catalog wte_warp_meta uses, so p[0], p[1], ... line up 1:1):
//   'number' -> the number itself (missing/unknown -> catalog def);
//   'mode'   -> index in WAVESHAPE_MODES (0..3), carried in [0,4); the C++
//               renderer recovers the enum with mode = (uint8_t)(p + 0.5f);
//   'window' -> index in CZ_WINDOWS (0..2), carried in [0,2) (the C++
//               renderer keeps the float; the CZ Reso approximation does not
//               use the window, but the slot is serialized for parity);
function wireParamValue(
  type: string,
  spec: ParamSpec,
  params: WarpParams,
): number | null {
  const v = params ? params[spec.key] : undefined;
  if (spec.kind === 'mode') {
    const s = (typeof v === 'string' ? v : spec.def) as WaveshapeMode;
    const i = WAVESHAPE_MODES.indexOf(s);
    return i >= 0 ? i : 0;
  }
  if (spec.kind === 'window') {
    const s = (typeof v === 'string' ? v : spec.def) as CzWindow;
    const i = CZ_WINDOWS.indexOf(s);
    return i >= 0 ? i : 0;
  }
  return typeof v === 'number' ? v : (spec.def as number);
}

// A warp param is at default when its quantized value equals the catalog
// default's quantized value (mirror wte_param_is_default).
function paramIsDefault(typeIdx: number, key: number, v: number, metaParamDef: number): boolean {
  const [lo, hi] = wteParamRange(typeIdx, key);
  return q12ParamQuant(v, lo, hi) === q12ParamQuant(metaParamDef, lo, hi);
}

// ============================================================================
// WIRE v5 — entropy coding (REPORT §27). Mirrors wte_wire_encode_v5 /
// wte_wire_decode in osc_wte_wire.h 1:1; the three (TS / C++ / Python
// make_packet.py) MUST stay bit-identical.
// ============================================================================

// Canonical Huffman over `freqs` (one entry per catalog symbol). Returns the
// code LENGTHS (0 = absent) plus the canonical codes. The canonical code is
// the DEFLATE construct: within each length, symbols are assigned in
// ascending index order — deterministic, so only the lengths travel on the
// wire and both sides rebuild the same codes.
interface HuffTable {
  lens: number[]; // per symbol, 0..15 (0 = absent)
  code: number[]; // canonical code per symbol (0 when absent)
}

function buildHuffman(freqs: number[]): HuffTable {
  const n = freqs.length;
  const lens = new Array<number>(n).fill(0);
  const present: number[] = [];
  for (let v = 0; v < n; v++) if (freqs[v] > 0) present.push(v);
  if (present.length === 0) return { lens, code: new Array<number>(n).fill(0) };
  if (present.length === 1) {
    lens[present[0]] = 1;
  } else {
    // Deterministic Huffman: nodes ordered by (freq asc, creation-order asc).
    // Leaves are created first in symbol order; internal nodes in merge order.
    // The C++ encoder (wte_huff_lengths) mirrors this EXACTLY so the two
    // encoders emit byte-identical tables.
    type Node = { f: number; o: number; leaf: boolean; sym: number; a: Node | null; b: Node | null };
    let order = 0;
    let nodes: Node[] = present.map(v => ({ f: freqs[v], o: order++, leaf: true, sym: v, a: null, b: null }));
    while (nodes.length > 1) {
      nodes.sort((x, y) => x.f - y.f || x.o - y.o);
      const a = nodes.shift() as Node, b = nodes.shift() as Node;
      nodes.push({ f: a.f + b.f, o: order++, leaf: false, sym: -1, a, b });
    }
    const assign = (nd: Node, d: number): void => {
      if (nd.leaf) { lens[nd.sym] = d; return; }
      assign(nd.a as Node, d + 1);
      assign(nd.b as Node, d + 1);
    };
    assign(nodes[0], 0);
    // The table carries 4-bit lengths (0..15); a depth > 15 would be a
    // corrupted/skewed document — refuse rather than emit an unrepresentable
    // code. (Unreachable for 16-wave documents with 31/16 symbols.)
    for (let v = 0; v < n; v++) if (lens[v] > 15) throw new Error('wte_compress: Huffman depth > 15');
  }
  // Canonical code assignment (DEFLATE construct, RFC 1951 §3.2.2), ascending
  // symbol order within each length: next_code[len+1] = (first_code[len] +
  // count[len]) << 1, next_code[1] = 0. (NOT (next_after + count[len-1]) —
  // that shifts every following length by count[len-1] bits and emits codes
  // wider than their own length.)
  const code = new Array<number>(n).fill(0);
  let next = 0; // next_code[1]
  for (let len = 1; len < 16; len++) {
    const first = next;
    let c = first;
    for (let s = 0; s < n; s++) if (lens[s] === len) code[s] = c++;
    next = c << 1; // c == first_code + (number assigned this length)
  }
  return { lens, code };
}

// ---- v5 quantized fields ----------------------------------------------------
// One warp's quantized wire fields (all 16 slots, default-filled).
interface V5Warp {
  t: number;      // type index
  en: number;     // enabled flag
  qs: number[];   // 16 q12 values (0 for unused slots)
  def: number[];  // 16 catalog-default q12 values
}
// One source's quantized wire fields.
interface V5Src {
  t: number;      // type index (5-bit SOURCE catalog)
  h: number;      // harmonic q8 (0..255)
  p: number;      // phase q8
  g: number;      // gain q8
  b: number;      // bias q8
  teeth: V5Teeth | null;
  warps: V5Warp[];
}
interface V5Teeth {
  qs: number[]; // 24 (peak-major: pos q8 / width idx / amp q12)
  def: number[];
}
// One wave's quantized wire fields.
interface V5Wave {
  c: number; i: number; m: number; sc: number;
  srcs: V5Src[];
  out: V5Warp[];
}

function warpQuant(typeIdx: number, warp: any | null): V5Warp {
  const name = WARP_TYPE_ORDER[typeIdx];
  const meta = WARP_META[name as WarpType];
  const qs = new Array<number>(MAX_WARP_PARAMS).fill(0);
  const def = new Array<number>(MAX_WARP_PARAMS).fill(0);
  const pc = Math.min(meta ? meta.params.length : 0, MAX_WARP_PARAMS);
  for (let i = 0; i < pc; i++) {
    const spec = meta.params[i];
    let v: number, d: number;
    if (spec.kind === 'mode') {
      const s = typeof (warp?.params?.[spec.key]) === 'string' ? (warp.params[spec.key] as string) : (spec.def as string);
      v = Math.max(0, WAVESHAPE_MODES.indexOf(s as WaveshapeMode)); d = 0;
    } else if (spec.kind === 'window') {
      const s = typeof (warp?.params?.[spec.key]) === 'string' ? (warp.params[spec.key] as string) : (spec.def as string);
      v = Math.max(0, CZ_WINDOWS.indexOf(s as CzWindow)); d = 0;
    } else {
      v = typeof warp?.params?.[spec.key] === 'number' ? (warp.params[spec.key] as number) : (spec.def as number);
      d = spec.def as number;
    }
    const [lo, hi] = wteParamRange(typeIdx, i);
    qs[i] = q12ParamQuant(v, lo, hi);
    def[i] = q12ParamQuant(d, lo, hi);
  }
  return { t: typeIdx, en: warp && warp.enabled ? 1 : 0, qs, def };
}

function teethQuant(src: any): V5Teeth {
  const peaks = src.teeth || [];
  const qs = new Array<number>(TEETH_PEAKS * 3).fill(0);
  const def = new Array<number>(TEETH_PEAKS * 3).fill(0);
  for (let p = 0; p < TEETH_PEAKS * 3; p++) {
    const pk = peaks[(p / 3) | 0] ?? defaultTeethPeak();
    const f = p % 3;
    qs[p] = f === 0 ? q8PhaseQuant(pk.pos)
      : f === 1 ? teethWidthIdx(pk.width)
      : q12ParamQuant(pk.amp, -1, 1);
    def[p] = f === 0 ? 0 : f === 1 ? teethWidthIdx(TEETH_SIG_GRID[TEETH_SIG_DEFAULT]) : q12ParamQuant(0, -1, 1);
  }
  return { qs, def };
}

function waveQuant(wave: any | null): V5Wave {
  const c = combineIdx(wave ? wave.combine : 'Sum');
  const i = wave && wave.modifiers?.invert ? 1 : 0;
  const m = wave && wave.modifiers?.mirror ? 1 : 0;
  const srcsArr = wave ? wave.sources || [] : [];
  const nSlots = Math.min(srcsArr.length, MAX_SOURCES_PER_WAVE);
  let sc = 0;
  for (let s = 0; s < nSlots; s++) {
    if (!srcsArr[s].enabled) continue;
    if (s !== sc)
      throw new Error(
        `wte_compress: wave source ${s}: enabled slot after a disabled one (v3 packs enabled sources into slots 0..n-1)`,
      );
    sc++;
  }
  const srcs: V5Src[] = [];
  for (let s = 0; s < sc; s++) {
    const src = srcsArr[s];
    const t = sourceTypeIdx(src.type);
    const psr = (wave.perSourceWarp && wave.perSourceWarp[s]) || [];
    if (psr.length > 7) {
      console.warn(
        `wte_compress: wave source ${s}: perSourceWarp has ${psr.length} ` +
        `warps; only the first 7 fit the 3-bit psr_count field — truncating`,
      );
    }
    srcs.push({
      t,
      h: q8HarmonicQuant(src.harmonic),
      p: q8PhaseQuant(src.phase),
      g: q8GainQuant(src.gain),
      b: q8BiasQuant(src.bias),
      teeth: t === TEETH_TYPE_IDX ? teethQuant(src) : null,
      warps: psr.slice(0, 7).map((w: any) => warpQuant(warpTypeIdx(w?.type), w)),
    });
  }
  const out = (wave && wave.outputWarp) || [];
  return { c, i, m, sc, srcs, out: out.slice(0, MAX_WARPS_PER_STACK).map((w: any) => warpQuant(warpTypeIdx(w?.type), w)) };
}

// ---- v5 bit writers ---------------------------------------------------------
function writeV5Tables(w: BitWriter, hS: HuffTable, hW: HuffTable): void {
  for (const l of hS.lens) w.put(l, 4);
  for (const l of hW.lens) w.put(l, 4);
}

// Sparse mask: flag(1); 1 -> k (nk bits) + k set-bit indices (iw bits each,
// ascending); 0 -> raw nParams-bit mask. The encoder picks sparse iff k<=3
// (5+4k < 1+16 for k<=3 on 16-bit masks; 1+5+5k < 1+24 for k<=3 on 24-bit).
function writeV5Mask(w: BitWriter, mask: number, nParams: number, nk: number, iw: number): void {
  let k = 0;
  for (let i = 0; i < nParams; i++) if (mask & (1 << i)) k++;
  if (k <= 3) {
    w.put(1, 1);
    w.put(k, nk);
    for (let i = 0; i < nParams; i++) if (mask & (1 << i)) w.put(i, iw);
  } else {
    w.put(0, 1);
    w.put(mask, nParams);
  }
}

// Adaptive q12 value: Δ = q − qdef (NONZERO — the mask already omits Δ=0).
function writeV5Value(w: BitWriter, q: number, qdef: number): void {
  const d = q - qdef;
  const a = Math.abs(d);
  if (a <= 31) { w.put(1, 2); w.put(d < 0 ? 1 : 0, 1); w.put(a, 5); }
  else if (a <= 127) { w.put(2, 2); w.put(d < 0 ? 1 : 0, 1); w.put(a, 7); }
  else { w.put(3, 2); w.put(q, 12); }
}

function writeV5Warp(w: BitWriter, wp: V5Warp, hW: HuffTable): void {
  w.put(hW.code[wp.t], hW.lens[wp.t]);
  w.put(wp.en, 1);
  let mask = 0;
  for (let i = 0; i < MAX_WARP_PARAMS; i++) if (wp.qs[i] !== wp.def[i]) mask |= 1 << i;
  writeV5Mask(w, mask, MAX_WARP_PARAMS, 4, 4);
  for (let i = 0; i < MAX_WARP_PARAMS; i++) if (mask & (1 << i)) writeV5Value(w, wp.qs[i], wp.def[i]);
}

function writeV5Teeth(w: BitWriter, t: V5Teeth): void {
  let mask = 0;
  for (let p = 0; p < TEETH_PEAKS * 3; p++) if (t.qs[p] !== t.def[p]) mask |= 1 << p;
  writeV5Mask(w, mask, TEETH_PEAKS * 3, 5, 5);
  for (let p = 0; p < TEETH_PEAKS * 3; p++) {
    if (!(mask & (1 << p))) continue;
    const f = p % 3;
    if (f === 0) w.put(t.qs[p], 8);
    else if (f === 1) w.put(t.qs[p], 4); // v5: 4-bit — the 9-entry sig grid needs idx 8
    else writeV5Value(w, t.qs[p], t.def[p]);
  }
}

function writeV5Wave(w: BitWriter, vw: V5Wave, hS: HuffTable, hW: HuffTable): void {
  w.put(vw.c, 3);
  w.put(vw.i, 1);
  w.put(vw.m, 1);
  w.put(vw.sc, 4);
  for (const s of vw.srcs) {
    w.put(hS.code[s.t], hS.lens[s.t]);
    w.put(s.h, 8);
    w.put(s.p, 8);
    w.put(s.g, 8);
    w.put(s.b, 8);
    if (s.teeth) writeV5Teeth(w, s.teeth);
    w.put(s.warps.length, 3);
    for (const wp of s.warps) writeV5Warp(w, wp, hW);
  }
  w.put(vw.out.length, 4);
  for (const wp of vw.out) writeV5Warp(w, wp, hW);
}

// Symbol frequencies over a quantized document (source types / warp types).
function v5Frequencies(V: V5Wave[], kind: 'src' | 'warp'): number[] {
  const n = kind === 'src' ? SOURCE_TYPES.length : WARP_TYPE_ORDER.length;
  const f = new Array<number>(n).fill(0);
  for (const vw of V) {
    if (kind === 'src') for (const s of vw.srcs) f[s.t]++;
    else { for (const s of vw.srcs) for (const wp of s.warps) f[wp.t]++; for (const wp of vw.out) f[wp.t]++; }
  }
  return f;
}


// ---- main entry -------------------------------------------------------------
// Compress the editor document (waves: the 16 WaveConfig recipes) into the wire
// packet. Returns a Uint8Array (header + coded compact stream, no outer
// deflate) ready for `setWteDocument`. The waves array must have exactly
//
// v5: quantize ALL waves first (the document-wide symbol frequencies drive the
// Huffman tables), write the tables, then the waves.
export function compressWteDoc(waves: any[]): Uint8Array {
  const V: V5Wave[] = [];
  for (let f = 0; f < WAVE_COUNT; f++) V.push(waveQuant(waves[f] || null));
  const hS = buildHuffman(v5Frequencies(V, 'src'));
  const hW = buildHuffman(v5Frequencies(V, 'warp'));

  const compact = new Uint8Array(20480); // mirrors WTE_WIRE_COMPACT_MAX
  const w = new BitWriter(compact, compact.length);
  writeV5Tables(w, hS, hW);
  for (const vw of V) writeV5Wave(w, vw, hS, hW);

  if (w.overflow) throw new Error('wte_compress: compact buffer overflow');
  const compactLen = w.byteLen();
  const compactFinal = compact.subarray(0, compactLen);

  // v5: outer deflate is OPTIONAL — the encoder picks the smaller of the raw
  // coded stream and its raw-deflate (windowBits -15, level 9 — same as the
  // device's tinfl pass). The coded stream is near the document's entropy, so
  // deflate usually adds only stored-block overhead on fit tables (measured
  // +5 B); but on zero-heavy docs (e.g. the GUL default, which has no warps)
  // deflate still wins big (301 → 229 B). The device decoder handles both via
  // the flags byte (bit0 = deflate), and the CRC/raw_len always describe the
  // COMPACT stream.
  const deflated = deflate(compactFinal, { level: 9, windowBits: -15 });
  const useDeflate = deflated.length < compactFinal.length;
  const raw = useDeflate ? deflated : compactFinal;

  // ---- packet header (11 bytes) ----
  const packet = new Uint8Array(11 + raw.length);
  packet[0] = 0x57; packet[1] = 0x54; packet[2] = WTE_WIRE_VERSION;
  packet[3] = WTE_WIRE_VERSION;
  packet[4] = useDeflate ? 0x01 : 0;
  const c = crc32(compactFinal);
  packet[5] = c & 0xff;
  packet[6] = (c >> 8) & 0xff;
  packet[7] = (c >> 16) & 0xff;
  packet[8] = (c >> 24) & 0xff;
  packet[9] = compactLen & 0xff;
  packet[10] = (compactLen >> 8) & 0xff;
  packet.set(raw, 11);
  return packet;
}

// ---- size probes (the "сид" of one wave) -------------------------------------
// How much of the device packet ONE wave occupies. The "сид" is the WTE wire
// v5 packet (11-byte header + coded compact stream, no outer deflate) for a
// 16-wave document with this wave in slot 0 and the other 15 waves EMPTY
// (sc=0). compressWteDoc treats missing/null entries as empty waves, so a
// single-element array IS the document.

/** The device packet (11-byte header + coded body) for one wave + 15 empty neighbors. */
export function singleWaveSeed(wave: any | null): Uint8Array {
  return compressWteDoc([wave || null]);
}

/**
 * The RAW (uncompressed) v5 bit size of one wave's own fields — its
 * contribution to the compact stream under a 1-wave document's Huffman
 * tables (the tables themselves are excluded: they are document-shared).
 * Runs the same waveQuant()/writeV5Wave() path as the production encoder,
 * so it can never drift from the device bitstream.
 */
export function waveRawBits(wave: any | null): number {
  const vw = waveQuant(wave || null);
  const hS = buildHuffman(v5Frequencies([vw], 'src'));
  const hW = buildHuffman(v5Frequencies([vw], 'warp'));
  const buf = new Uint8Array(4096);
  const w = new BitWriter(buf, buf.length);
  writeV5Wave(w, vw, hS, hW);
  if (w.overflow) throw new Error('wte_compress: waveRawBits overflow');
  return w.pos;
}