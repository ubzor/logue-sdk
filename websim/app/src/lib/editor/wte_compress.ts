// Wire-format compressor for the /editor document (the 16 WaveConfig recipes).
//
// WEB-SIDE mirror of drone-osc/osc_wte_wire.h. It must produce a byte-identical
// COMPACT stream to the C++ reference encoder (wte_wire_encode) so the device
// decoder (wte_wire_decode) round-trips exactly. The compact stream is
// raw-deflated (pako) and wrapped in the 11-byte packet header; the resulting
// Uint8Array is handed to the wasm `setWteDocument` binding.
//
// Layout (MSB-first bit packing, mirrors osc_wte_wire.h):
//   per wave (16): combine(3) | invert(1) | mirror(1)
//     src_count(4, v3: packed 0..8 — enabled sources occupy slots 0..n-1)
//       per enabled source: type(5)|harmonic(8)|phase(8)|gain(8)|bias(8)
//         psr_count(3); per warp: type(4)|enabled(1)|mask(16) + q12 values for set bits
//     out_count(4); per warp: type(4)|enabled(1)|mask(16) + q12 values
//
// Quant (mirrors osc_wte_wire.h): harmonic 8b 0..16, phase 8b 0..1, gain 8b
// 0..2, bias 8b -1..1, warp params 12b in per-param [lo,hi) (wteParamRange). A
// warp param == its catalog default (post-quant) is omitted (mask bit 0).
//
// Packet header (11 B): magic 3B (0x57 0x54 0xNN, NN = version) | version 1B
// | flags 1B (bit0=deflate) | crc32 4B LE (over compact) | raw_len 2B LE
// (compact len).
// The device inflates the body with no-alloc miniz tinfl, verifies the CRC, and
// decodes the compact stream.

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
const WTE_WIRE_VERSION = 4; // must match WTE_WIRE_VERSION in osc_wte_wire.h
// The Teeth source type id (30 — index in SOURCE_TYPES / the 5-bit wire field).
const TEETH_TYPE_IDX = SOURCE_TYPES.indexOf('Teeth');
const WTE_WIRE_FLAG_DEFLATE = 0x01;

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

// Serialize one warp (WarpItem) into the bit stream: type(4) | enabled(1) |
// param_mask(16, v2) | q12 values for non-default params. Mirrors the warp write in
// wte_wire_encode. `warp` is a WarpItem ({type, enabled, params}).
function writeWarp(w: BitWriter, warp: any) {
  const typeIdx = warpTypeIdx(warp?.type);
  const enabled = !!(warp && warp.enabled);
  w.put(typeIdx, 4);
  w.put(enabled ? 1 : 0, 1);
  const name = WARP_TYPE_ORDER[typeIdx];
  const meta = WARP_META[name as WarpType];
  const paramCount = meta ? meta.params.length : 0;
  const p = new Array<number>(paramCount).fill(0);
  const def = new Array<number>(paramCount).fill(0);
  for (let i = 0; i < paramCount; i++) {
    const val = wireParamValue(name, meta.params[i], warp?.params || {});
    const d = wireParamValue(name, meta.params[i], {});
    p[i] = val == null ? d! : val;
    def[i] = d == null ? 0 : d;
  }
  let mask = 0;
  for (let i = 0; i < paramCount && i < MAX_WARP_PARAMS; i++) {
    if (!paramIsDefault(typeIdx, i, p[i], def[i])) mask |= (1 << i);
  }
  w.put(mask, 16); // v2: 16-bit non-default mask
  for (let i = 0; i < paramCount && i < MAX_WARP_PARAMS; i++) {
    if (mask & (1 << i)) {
      const [lo, hi] = wteParamRange(typeIdx, i);
      w.put(q12ParamQuant(p[i], lo, hi), 12);
    }
  }
}

// The per-wave bitstream — the EXACT production encoding of one wave:
//   combine(3) | invert(1) | mirror(1) | src_count(4, v3 packed 0..8)
//   per enabled source: type(5) | harmonic(8) | phase(8) | gain(8) | bias(8)
//     | psr_count(3) | per warp: type(4) | enabled(1) | mask(16) + q12 values
//   out_count(4) | per warp: type(4) | enabled(1) | mask(16) + q12 values
// `f` is the wave index (diagnostics only). A null wave encodes as the empty
// wave (Sum, no modifiers, sc=0, no warps = 13 bits). Extracted so the size
// probes (waveRawBits / singleWaveSeed) reuse this same code path — a separate
// reimplementation could drift from the device bitstream.
function writeWaveBits(w: BitWriter, wave: any | null, f: number): void {
  w.put(combineIdx(wave ? wave.combine : 'Sum'), 3);
  w.put(wave && wave.modifiers?.invert ? 1 : 0, 1);
  w.put(wave && wave.modifiers?.mirror ? 1 : 0, 1);

  // v3: packed source count — enabled sources must occupy slots 0..sc-1.
  // A gapped layout (an enabled slot after a disabled one) is a caller bug:
  // throw rather than silently mis-pack the wire (the C++ encoder returns 0
  // for the same input).
  const srcs = wave ? wave.sources || [] : [];
  const nSlots = Math.min(srcs.length, MAX_SOURCES_PER_WAVE);
  let sc = 0;
  for (let s = 0; s < nSlots; s++) {
    if (!srcs[s].enabled) continue;
    if (s !== sc)
      throw new Error(
        `wte_compress: wave ${f} source ${s}: enabled slot after a disabled one (v3 packs enabled sources into slots 0..n-1)`,
      );
    sc++;
  }
  w.put(sc, 4);
  for (let s = 0; s < sc; s++) {
    const src = srcs[s];
    const tIdx = sourceTypeIdx(src.type);
    w.put(tIdx, 5); // 5-bit SOURCE type (NOT warpTypeIdx)
    w.put(q8HarmonicQuant(src.harmonic), 8);
    w.put(q8PhaseQuant(src.phase), 8);
    w.put(q8GainQuant(src.gain), 8);
    w.put(q8BiasQuant(src.bias), 8);
    // v4: the Teeth param block (type 30 ONLY — classic shapes stay
    // byte-identical to v3 here). 24-bit non-default mask over the 24
    // teeth params (p = peak·3 + field: 0 = pos q8-phase 8-bit, 1 = width
    // 3-bit TEETH_SIG_GRID index, 2 = amp q12 [-1,1]), then the non-
    // default values in ascending param order. Mirrors wte_wire_encode /
    // wte_wire_decode 1:1 (defaults: pos 0.0, width grid[TEETH_SIG_DEFAULT],
    // amp 0.0 = peak off).
    if (tIdx === TEETH_TYPE_IDX) {
      const peaks = src.teeth || [];
      const ampDef = q12ParamQuant(0, -1, 1);
      let mask = 0;
      for (let p = 0; p < TEETH_PEAKS * 3; p++) {
        const pk = peaks[(p / 3) | 0] ?? defaultTeethPeak();
        const field = p % 3;
        const q = field === 0 ? q8PhaseQuant(pk.pos)
          : field === 1 ? teethWidthIdx(pk.width)
          : q12ParamQuant(pk.amp, -1, 1);
        const qDef = field === 0 ? 0 : field === 1 ? TEETH_SIG_DEFAULT : ampDef;
        if (q !== qDef) mask |= 1 << p;
      }
      w.put(mask, 24);
      for (let p = 0; p < TEETH_PEAKS * 3; p++) {
        if (!(mask & (1 << p))) continue;
        const pk = peaks[(p / 3) | 0] ?? defaultTeethPeak();
        const field = p % 3;
        if (field === 0) w.put(q8PhaseQuant(pk.pos), 8);
        else if (field === 1) w.put(teethWidthIdx(pk.width), 3);
        else w.put(q12ParamQuant(pk.amp, -1, 1), 12);
      }
    }
    // Per-source warp stack for source s (WaveConfig.perSourceWarp[s]).
    // The 3-bit psr_count field cannot carry 8 — 8 would be written as
    // 000b and DECODE as zero warps (a format bug; the format is
    // intentionally left untouched) — so clamp to 7 and warn instead of
    // emitting a silent 0.
    const psr = (wave.perSourceWarp && wave.perSourceWarp[s]) || [];
    if (psr.length > 7) {
      console.warn(
        `wte_compress: wave ${f} source ${s}: perSourceWarp has ${psr.length} ` +
        `warps; only the first 7 fit the 3-bit psr_count field (8 encodes as ` +
        `0) — truncating`,
      );
    }
    const pc = Math.min(psr.length, 7);
    w.put(pc, 3);
    for (let k = 0; k < pc; k++) writeWarp(w, psr[k]);
  }

  // Output warp stack (WaveConfig.outputWarp; 4-bit count, up to 8 is legal).
  const out = (wave && wave.outputWarp) || [];
  const oc = Math.min(out.length, MAX_WARPS_PER_STACK);
  w.put(oc, 4);
  for (let k = 0; k < oc; k++) writeWarp(w, out[k]);
}

// ---- main entry -------------------------------------------------------------
// Compress the editor document (waves: the 16 WaveConfig recipes) into the wire
// packet. Returns a Uint8Array (header + raw-deflate compact stream) ready for
// `setWteDocument`. The waves array must have exactly WAVE_COUNT entries (the
// editor's doc.waves); shorter/longer is padded/truncated.
export function compressWteDoc(waves: any[]): Uint8Array {
  const compact = new Uint8Array(20480); // mirrors WTE_WIRE_COMPACT_MAX
  const w = new BitWriter(compact, compact.length);

  for (let f = 0; f < WAVE_COUNT; f++) {
    writeWaveBits(w, waves[f] || null, f);
  }

  if (w.overflow) throw new Error('wte_compress: compact buffer overflow');
  const compactLen = w.byteLen();
  const compactFinal = compact.subarray(0, compactLen);

  // Raw-deflate (no zlib header), matching the device's tinfl raw inflate.
  // windowBits -15 = raw deflate; level 9 = best (same as the C++ self-test's
  // Z_BEST_COMPRESSION). The device verifies the CRC32 over the compact stream
  // (not the deflate stream itself) as the integrity check.
  const raw = deflate(compactFinal, { level: 9, windowBits: -15 });

  // ---- packet header (11 bytes) ----
  const packet = new Uint8Array(11 + raw.length);
  packet[0] = 0x57; packet[1] = 0x54; packet[2] = WTE_WIRE_VERSION;
  packet[3] = WTE_WIRE_VERSION;
  packet[4] = WTE_WIRE_FLAG_DEFLATE;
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
// v3 packet (11-byte header + raw-deflate compact stream) for a 16-wave
// document with this wave in slot 0 and the other 15 waves EMPTY (sc=0 —
// legal since v3). compressWteDoc treats missing/null entries as empty waves,
// so a single-element array IS the document.

/** The device packet (header + deflate body) for one wave + 15 empty neighbors. */
export function singleWaveSeed(wave: any | null): Uint8Array {
  return compressWteDoc([wave || null]);
}

/**
 * The RAW (uncompressed) bit size of one wave's own recipe — the wave's
 * contribution to the compact stream, no header, no deflate, no neighbors.
 * Runs the same writeWaveBits() path, so it can never drift from the
 * production encoder.
 */
export function waveRawBits(wave: any | null): number {
  const buf = new Uint8Array(4096);
  const w = new BitWriter(buf, buf.length);
  writeWaveBits(w, wave || null, 0);
  if (w.overflow) throw new Error('wte_compress: waveRawBits overflow');
  return w.pos;
}