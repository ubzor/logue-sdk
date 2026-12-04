#pragma once
#include <cstdint>
#include <cstddef>
/*
 *  File: osc_wte_wire.h
 *
 *  Wire format for the Wave-Table-Editor document (WTEDoc): a COMPACT,
 *  self-contained, versioned, CRC-checked binary that the web simulator
 *  compresses with deflate and the device (wasm sim, or the future ARM unit)
 *  inflates + decodes back into a WTEDoc.
 *
 *  WHY COMPRESSED
 *  A full WTEDoc is 6240 fields (16 waves x 390). The old flat float32 wire
 *  sent all of them = 24 960 bytes per edit. The document is sparse in
 *  practice (most waves: 1 source, 0 warps; most params at catalog default),
 *  so this format captures that sparsity with three layers:
 *    1. QUANTIZATION   — every float becomes 8/12-bit in a field-specific range.
 *    2. DEFAULT-OMISSION — a warp param == catalog default is not transmitted
 *                          (only a 16-bit "non-default" mask is; v2).
 *    3. ENABLED-OMISSION — a disabled source/warp sends only its enable bit.
 *  The compact byte stream is then raw-deflate'd (miniz tinfl) ~10:1. End to
 *  end a typical doc (16 waves, 1 sine, 0 warps) is ~80–150 compressed bytes;
 *  a mid one ~300; worst (full) ~1.5–3 KB. All far below the old 24 960.
 *
 *  PACKET LAYOUT
 *      [ magic 3 B ][ version 1 B ][ flags 1 B ][ crc32 4 B LE ][ raw_len 2 B LE ][ deflate(compact) N B ]
 *    magic   = 0x57 0x54 0x04 ('W','T',WTE_WIRE_VERSION)
 *    version = WTE_WIRE_VERSION (decoder rejects anything else; v4 = the
 *              Teeth source (type 30) with a 24-bit default-omitted param
 *              block; v3 = 8 source slots with an explicit 4-bit packed
 *              source count per wave — v2's per-slot enabled bit is gone;
 *              v2 = 16-bit warp param mask + WTE_MAX_WARP_PARAMS 16)
 *    flags   = bit0: payload is raw-deflate (1). Reserved for a future
 *              "catalog of N docs" bit.
 *    crc32   = CRC-32 (IEEE) of the compact (post-inflate) stream. Checked
 *              after inflate, before decode.
 *    raw_len = compact stream size (== what inflate must emit; bounds the
 *              inflate output so a corrupt length cannot overrun).
 *
 *  STORAGE MODEL (future, not wired up): the packet is SELF-CONTAINED (no
 *  external state, no cross-doc deltas), so a future "bank of N docs in
 *  NVRAM" stores N blobs back-to-back and decodes each independently. The
 *  NVRAM layer itself is a later task (the SDK in this repo has no storage
 *  API; today the packet is only transported and held in RAM).
 *
 *  ENCODE vs DECODE: ENCODE (compact + deflate) runs on the WEB page
 *  (wte_compress.ts, pako.deflate); the reference C++ encoder below
 *  (wte_wire_encode) is the canonical layout spec + round-trip test anchor.
 *  DECODE (inflate + uncompact) runs ON THE DEVICE (this file), shared by the
 *  wasm sim and, later, the ARM unit — the device always works from the
 *  compressed blob.
 *
 *  RESOURCES: no allocation. Inflate uses the no-alloc tinfl one-shot helper
 *  (common/compress/miniz_tinfl.h); the compact buffer + WTEDoc are caller-
 *  owned. Decode stack cost = one tinfl_decompressor (~8 KB) + one compact
 *  buffer (<= WTE_WIRE_COMPACT_MAX). Call site is the main-thread param
 *  channel (setWteDocument), never the audio path.
 */

#include "osc_wte_doc.h"
#include "../common/compress/miniz_tinfl.h"

namespace wte_wire
{
// ---- Constants ---------------------------------------------------------------

// Packet format version (also in the 3-byte magic). Bump on layout change.
// v2 (2026-12-03): warp param mask widened 9 -> 16 bits and
// WTE_MAX_WARP_PARAMS 9 -> 16 (Additive Ultra, 16 params).
// v3 (2026-12-03): 8 source slots. The per-slot 1-bit enabled flag is
// replaced by one 4-bit packed source count per wave (the enabled sources
// must occupy slots 0..count-1; the decoder disables slots count..7).
// v4 (2026-12-04): the Teeth source (type 30) — a per-peak bank for spiky
// waves (REPORT §24/§25). After a source's standard 5-bit type + 4×q8
// fields, a TYPE 30 source carries one extra block: a 24-bit non-default
// mask over its 24 teeth params (peak·3 + field: 0=pos q8-phase 8 bits,
// 1=width 3-bit kTeethSigGrid index, 2=amp q12 [-1,1]), then the non-
// default values in ascending param order. Classic shapes (0..29) carry no
// extra bits — their wire layout is byte-identical to v3 (only the version
// bytes differ). v1/v2/v3/v4 packets are REJECTED (the version byte is
// checked twice).
// v5 (2026-12-04): entropy coding (REPORT §27). The compact stream opens
// with the document's canonical-Huffman code LENGTHS (31 source + 16 warp
// symbols, 4 bits each, 0 = absent); the canonical CODES are derived from
// the lengths identically on both sides (DEFLATE construct), so only the
// lengths travel. Then per wave: source/warp TYPEs are Huffman-coded, each
// warp/teeth non-default MASK is SPARSE (1 flag; 1 -> k + k set-bit indices,
// 0 -> raw mask), and each q12 param VALUE is Δ-CODED against its catalog
// default (2-bit flag: 01 sign+5, 10 sign+7, 11 raw12). harmonic/phase/gain/
// bias keep their v4 widths. ALSO: the teeth WIDTH field is widened 3 -> 4
// bits — v4's 3-bit index silently truncated the 9-entry sig grid's last
// value (idx 8 = σ 9.0 decoded as idx 0 = σ 0.3; the fitter's widest
// peaks were being corrupted on device). Outer deflate is OPTIONAL — the
// encoder picks the smaller of raw vs raw-deflate per document (the coded
// stream is already near the document's entropy, so deflate usually wins
// only on zero-heavy docs); the decoder handles both via the flags byte.
inline constexpr uint8_t WTE_WIRE_VERSION = 5U;

// flags byte: bit0 = payload is raw-deflate.
inline constexpr uint8_t WTE_WIRE_FLAG_DEFLATE = 0x01U;

// Header length: magic(3)+version(1)+flags(1)+crc32(4)+raw_len(2) = 11.
inline constexpr uint32_t WTE_WIRE_HDR_LEN = 11U;

// Max size of the compact (uncompressed) stream. Realistic docs are ~1–3 KB;
// this is the safety ceiling for the fixed decode buffer. The absolute
// theoretical worst (16 waves, each 8 sources + full warp stacks, all
// params non-default, every source a Teeth bank) is ~33 KB and would
// overflow this buffer — but the editor UI cannot produce that (per-source
// stack cap, and no user fills all 16 waves to capacity), and a SINGLE
// full-capacity wave (the fitter's worst case: 8 sources incl. a Teeth bank
// + 3 additive warps) is ~16 KB, which fits. If it ever must grow, raise
// this (it only sizes a decode buffer).
inline constexpr uint32_t WTE_WIRE_COMPACT_MAX = 20480U;

// Max compressed payload accepted. A valid compressed doc is always smaller
// than its compact form for our data; cap the input to the compact max so a
// corrupt/huge packet is rejected before inflate.
inline constexpr uint32_t WTE_WIRE_COMPRESSED_MAX = WTE_WIRE_COMPACT_MAX + 64U;

// ---- CRC-32 (IEEE 802.3, reflected, poly 0xEDB88320) --------------------------
// Bit-by-bit (no 1 KB table): the CRC is computed once per packet (< 8 KB),
// off the audio path, so the slower table-less form is fine and keeps the unit
// free of a read-only CRC table. Returns the standard 0xFFFFFFFF-xor'd value.
inline uint32_t wte_crc32(const uint8_t *data, size_t len)
{
  uint32_t c = 0xFFFFFFFFu;
  for (size_t i = 0; i < len; i++)
  {
    c ^= data[i];
    for (int b = 0; b < 8; b++)
      c = (c >> 1) ^ (0xEDB88320u & -(c & 1u));
  }
  return c ^ 0xFFFFFFFFu;
}

// ---- Bit writer / bit reader (MSB-first, like deflate) ------------------------

struct BitWriter
{
  uint8_t *buf;
  uint32_t cap; // bytes
  uint32_t pos; // bits written
  bool overflow;

  void init(uint8_t *b, uint32_t c) { buf = b; cap = c; pos = 0; overflow = false; }

  void put(uint32_t v, uint32_t n)
  {
    // MSB-first: write the n high bits of v, most-significant first (matching
    // BitReader::get and the deflate convention).
    for (uint32_t i = 0; i < n; i++)
    {
      uint32_t byte = pos >> 3;
      if (byte >= cap) { overflow = true; return; }
      uint32_t bit = (v >> (n - 1u - i)) & 1u;
      uint32_t off = 7u - (pos & 7u);
      if (bit) buf[byte] |= (uint8_t)(1u << off);
      pos++;
    }
  }

  uint32_t byte_len() const { return (pos + 7u) >> 3; }
};

struct BitReader
{
  const uint8_t *buf;
  uint32_t cap; // bytes
  uint32_t pos; // bits consumed
  bool ok;

  void init(const uint8_t *b, uint32_t c) { buf = b; cap = c; pos = 0; ok = true; }

  uint32_t get(uint32_t n)
  {
    uint32_t v = 0;
    for (uint32_t i = 0; i < n; i++)
    {
      uint32_t byte = pos >> 3;
      if (byte >= cap) { ok = false; return 0; }
      uint32_t off = 7u - (pos & 7u);
      v = (v << 1) | ((buf[byte] >> off) & 1u);
      pos++;
    }
    return v;
  }
};

// ---- Quantization ------------------------------------------------------------
// Field-specific 8/12-bit quant. Ranges mirror the editor model (types.ts) and
// the C++ renderer expectations (osc_wte_render.h).

// harmonic: 0..16, 8 bits.
inline float q8_harmonic_dequant(uint32_t q) { return (float)q * (16.0f / 255.0f); }
inline uint32_t q8_harmonic_quant(float v)
{
  if (v < 0.0f) v = 0.0f;
  if (v > 16.0f) v = 16.0f;
  return (uint32_t)((v * (255.0f / 16.0f)) + 0.5f);
}

// phase: 0..1, 8 bits.
inline float q8_phase_dequant(uint32_t q) { return (float)q * (1.0f / 255.0f); }
inline uint32_t q8_phase_quant(float v)
{
  if (v < 0.0f) v = 0.0f;
  if (v > 1.0f) v = 1.0f;
  return (uint32_t)((v * 255.0f) + 0.5f);
}

// gain: 0..2, 8 bits.
inline float q8_gain_dequant(uint32_t q) { return (float)q * (2.0f / 255.0f); }
inline uint32_t q8_gain_quant(float v)
{
  if (v < 0.0f) v = 0.0f;
  if (v > 2.0f) v = 2.0f;
  return (uint32_t)((v * (255.0f / 2.0f)) + 0.5f);
}

// bias: -1..+1, 8 bits (offset 127.5).
inline float q8_bias_dequant(uint32_t q) { return ((float)q - 127.5f) * (2.0f / 255.0f); }
inline uint32_t q8_bias_quant(float v)
{
  if (v < -1.0f) v = -1.0f;
  if (v > 1.0f) v = 1.0f;
  return (uint32_t)((v * (255.0f / 2.0f)) + 127.5f + 0.5f);
}

// warp param: 12 bits, range from wte_param_range(). Enum params store their
// 0..N index (fits 12 bits); numeric params map to [lo..hi].
inline float q12_param_dequant(uint32_t q, float lo, float hi)
{
  const float t = (float)q * (1.0f / 4095.0f);
  return lo + t * (hi - lo);
}
inline uint32_t q12_param_quant(float v, float lo, float hi)
{
  float t = 0.0f;
  if (hi > lo) t = (v - lo) / (hi - lo);
  if (t < 0.0f) t = 0.0f;
  if (t > 1.0f) t = 1.0f;
  return (uint32_t)(t * 4095.0f + 0.5f);
}

// Per-param [lo,hi) for quantization. Mirrors the editor slider ranges
// (types.ts WARP_META). Unknown (type,key) -> [0,1].
inline void wte_param_range(uint8_t type, uint8_t key, float *lo, float *hi)
{
  const WteWarpMeta &m = wte_warp_meta(type);
  *lo = 0.0f; *hi = 1.0f;
  if (key >= m.param_count) return;
  switch (type)
  {
    case WTE_WARP_WAVEFOLD:
      if (key == 0) { *lo = 0.0f; *hi = 4.0f; } else { *lo = -1.0f; *hi = 1.0f; }
      break;
    case WTE_WARP_HARD_SYNC: *lo = 0.0f; *hi = 4.0f; break;
    case WTE_WARP_FM:
      if (key == 0) { *lo = 0.0f; *hi = 8.0f; } else { *lo = 0.0f; *hi = 4.0f; }
      break;
    case WTE_WARP_WAVESHAPE:
      if (key == 0) { *lo = 0.0f; *hi = 4.0f; } else { *lo = 0.0f; *hi = 4.0f; }
      break;
    case WTE_WARP_BITCRUSH:
      if (key == 0) { *lo = 1.0f; *hi = 16.0f; } else { *lo = 0.0f; *hi = 1.0f; }
      break;
    case WTE_WARP_EXPONENT: *lo = 0.1f; *hi = 8.0f; break;
    case WTE_WARP_CZ_RESO:
      if (key == 0) { *lo = 0.0f; *hi = 1.0f; } else { *lo = 0.0f; *hi = 2.0f; }
      break;
    case WTE_WARP_BEND: *lo = -1.0f; *hi = 1.0f; break;
    case WTE_WARP_PWM: *lo = 0.0f; *hi = 1.0f; break;
    case WTE_WARP_ASYM: *lo = -1.0f; *hi = 1.0f; break;
    case WTE_WARP_FORMANT: *lo = -1.0f; *hi = 1.0f; break;
    case WTE_WARP_SPECTRAL_TILT:
      if (key == 0) { *lo = 0.0f; *hi = 2.0f; } else { *lo = 0.0f; *hi = 1.0f; }
      break;
    case WTE_WARP_RING_MOD:
      if (key == 0) { *lo = 0.0f; *hi = 8.0f; } else { *lo = 0.0f; *hi = 1.0f; }
      break;
    case WTE_WARP_ADDITIVE_SHAPE:
      if (key < 8) { *lo = -1.0f; *hi = 1.0f; } else { *lo = 0.0f; *hi = 1.0f; }
      break;
    case WTE_WARP_ADDITIVE_HI:
      if (key < 8) { *lo = -1.0f; *hi = 1.0f; } else { *lo = 0.0f; *hi = 1.0f; }
      break;
    case WTE_WARP_ADDITIVE_ULTRA:
      // 15 amplitudes (17..31) [-1,1], then Mix [0,1].
      if (key < 15) { *lo = -1.0f; *hi = 1.0f; } else { *lo = 0.0f; *hi = 1.0f; }
      break;
    default: *lo = 0.0f; *hi = 1.0f; break;
  }
}

// A warp param is "at default" when its quantized value equals the catalog
// default's quantized value (so it need not be transmitted).
inline bool wte_param_is_default(uint8_t type, uint8_t key, float v)
{
  const WteWarpMeta &m = wte_warp_meta(type);
  if (key >= m.param_count) return true;
  float lo, hi;
  wte_param_range(type, key, &lo, &hi);
  return q12_param_quant(v, lo, hi) == q12_param_quant(m.params[key].def, lo, hi);
}

// ---- Canonical Huffman (wire v5, REPORT §27) ---------------------------------
// The compact stream carries only the CODE LENGTHS (4 bits/symbol); the
// canonical codes are reconstructed from the lengths by the DEFLATE construct
// (within each length, symbols are assigned in ascending index order) — the
// SAME construction in the TS encoder (buildHuffman) and here, so both sides
// derive identical codes from the same lengths.
//
// wte_huff_lengths() builds the lengths with a deterministic Huffman merge
// (nodes ordered by (freq asc, creation-order asc), leaves created in symbol
// order, internal nodes in merge order) — mirrors buildHuffman() in
// wte_compress.ts EXACTLY so the two encoders emit byte-identical tables.

// Build canonical code codes from lengths (0 = absent). `code` gets n entries.
inline void wte_huff_codes(const uint8_t *lens, int n, uint16_t *code)
{
  // next_code[len+1] = (first_code[len] + count[len]) << 1, next_code[1] = 0
  // (RFC 1951 3.2.2; NOT (next_after + count[len-1]) — that shifts every
  // following length by count[len-1] bits and emits codes wider than their
  // own length, corrupting the stream).
  int next = 0;
  for (int len = 1; len < 16; len++)
  {
    const int first = next;
    int c = first;
    for (int s = 0; s < n; s++)
      if (lens[s] == (uint8_t)len) code[s] = (uint16_t)(c++);
    next = c << 1; // c == first + count[len]
  }
}

struct WteHuffNode
{
  uint32_t f;   // frequency (leaves) or sum (internals)
  int o;        // creation order (tie-break)
  int sym;      // symbol index (leaves) or -1
  int a, b;     // child indices or -1
  bool used;
};

// Deterministic Huffman code lengths. Returns false if a length would exceed
// 15 (unrepresentable in the 4-bit table field) — unreachable for 16-wave
// documents over 31/16 symbols.
inline bool wte_huff_lengths(const uint16_t *freqs, int n, uint8_t *lens)
{
  for (int i = 0; i < n; i++) lens[i] = 0;
  WteHuffNode nd[64];
  int nn = 0, order = 0;
  for (int v = 0; v < n; v++)
    if (freqs[v] > 0)
      nd[nn++] = {freqs[v], order++, v, -1, -1, false};
  if (nn == 0) return true;
  if (nn == 1) { lens[nd[0].sym] = 1; return true; }
  int alive = nn;
  while (alive > 1)
  {
    int i0 = -1, i1 = -1;
    for (int i = 0; i < nn; i++)
      if (!nd[i].used && (i0 < 0 || nd[i].f < nd[i0].f ||
                          (nd[i].f == nd[i0].f && nd[i].o < nd[i0].o)))
        i0 = i;
    nd[i0].used = true;
    for (int i = 0; i < nn; i++)
      if (!nd[i].used && (i1 < 0 || nd[i].f < nd[i1].f ||
                          (nd[i].f == nd[i1].f && nd[i].o < nd[i1].o)))
        i1 = i;
    nd[i1].used = true;
    nd[nn] = {nd[i0].f + nd[i1].f, order++, -1, i0, i1, false};
    nn++;
    alive--;
  }
  // The root is the most recently created node. Assign depths iteratively
  // (explicit stack — no recursion, no <functional> on the device).
  int stack_i[64], stack_d[64], sp = 0;
  stack_i[0] = nn - 1; stack_d[0] = 0; sp = 1;
  while (sp > 0)
  {
    sp--;
    const int i = stack_i[sp], d = stack_d[sp];
    if (nd[i].a < 0)
    {
      lens[nd[i].sym] = (d > 15) ? 16 : (uint8_t)d; // 16 = "too deep" sentinel
    }
    else
    {
      stack_i[sp] = nd[i].a; stack_d[sp] = d + 1; sp++;
      stack_i[sp] = nd[i].b; stack_d[sp] = d + 1; sp++;
    }
  }
  for (int i = 0; i < n; i++)
    if (lens[i] > 15) return false;
  return true;
}

// Decode one symbol from the bitstream. Returns false on underflow/corruption.
inline bool wte_huff_decode(BitReader &r, const uint16_t *code, const uint8_t *lens, int n, uint8_t *out)
{
  uint32_t c = 0;
  int len = 0;
  for (;;)
  {
    const uint32_t b = r.get(1);
    if (!r.ok) return false;
    c = (c << 1) | b;
    len++;
    for (int s = 0; s < n; s++)
      if (lens[s] == (uint8_t)len && code[s] == (uint16_t)c)
      {
        *out = (uint8_t)s;
        return true;
      }
    if (len >= 16) return false;
  }
}

// ---- Sparse mask (wire v5) ---------------------------------------------------
// flag(1); 1 -> k (nk bits) + k set-bit indices (iw bits each, ascending);
// 0 -> raw nParams-bit mask. The encoder emits sparse iff k<=3.

inline bool wte_read_mask(BitReader &r, int nParams, int nk, int iw, uint32_t *mask)
{
  const uint32_t flag = r.get(1);
  if (!r.ok) return false;
  uint32_t m = 0;
  if (flag)
  {
    const uint32_t k = r.get((uint32_t)nk);
    if (!r.ok) return false;
    if (k > (uint32_t)nParams) return false;
    for (uint32_t i = 0; i < k; i++)
    {
      const uint32_t idx = r.get((uint32_t)iw);
      if (!r.ok) return false;
      if (idx >= (uint32_t)nParams) return false;
      if (m & (1u << idx)) return false; // duplicate index
      m |= (1u << idx);
    }
  }
  else
  {
    m = r.get((uint32_t)nParams);
    if (!r.ok) return false;
  }
  *mask = m;
  return true;
}

inline void wte_write_mask(BitWriter &w, uint32_t mask, int nParams, int nk, int iw)
{
  int k = 0;
  for (int i = 0; i < nParams; i++)
    if (mask & (1u << i)) k++;
  if (k <= 3)
  {
    w.put(1u, 1);
    w.put((uint32_t)k, (uint32_t)nk);
    for (int i = 0; i < nParams; i++)
      if (mask & (1u << i)) w.put((uint32_t)i, (uint32_t)iw);
  }
  else
  {
    w.put(0u, 1);
    w.put(mask, (uint32_t)nParams);
  }
}

// ---- Adaptive q12 value (wire v5) --------------------------------------------
// Δ = q − qdef (NONZERO — the mask already omits Δ=0). 2-bit flag:
//   01 | sign(1) | mag(5)   |Δ|<=31
//   10 | sign(1) | mag(7)   |Δ|<=127
//   11 | raw(12)            otherwise

inline bool wte_read_value(BitReader &r, uint32_t qdef, float lo, float hi, float *out)
{
  const uint32_t t = r.get(2);
  if (!r.ok) return false;
  uint32_t q;
  if (t == 1u)
  {
    const uint32_t s = r.get(1);
    const uint32_t m = r.get(5);
    if (!r.ok) return false;
    q = s ? (qdef > m ? qdef - m : 0u) : (qdef + m);
  }
  else if (t == 2u)
  {
    const uint32_t s = r.get(1);
    const uint32_t m = r.get(7);
    if (!r.ok) return false;
    q = s ? (qdef > m ? qdef - m : 0u) : (qdef + m);
  }
  else if (t == 3u)
  {
    q = r.get(12);
    if (!r.ok) return false;
  }
  else
  {
    return false; // flag 00 is reserved/invalid
  }
  if (q > 4095u) q = 4095u;
  *out = q12_param_dequant(q, lo, hi);
  return true;
}

inline void wte_write_value(BitWriter &w, uint32_t q, uint32_t qdef)
{
  const int32_t d = (int32_t)q - (int32_t)qdef;
  const int32_t a = d < 0 ? -d : d;
  if (a <= 31)
  {
    w.put(1u, 2);
    w.put(d < 0 ? 1u : 0u, 1);
    w.put((uint32_t)a, 5);
  }
  else if (a <= 127)
  {
    w.put(2u, 2);
    w.put(d < 0 ? 1u : 0u, 1);
    w.put((uint32_t)a, 7);
  }
  else
  {
    w.put(3u, 2);
    w.put(q, 12);
  }
}

// ---- Teeth param quantization (v4) ------------------------------------------
// Param index p (0..23) = peak (p/3, 0..7) · field (p%3): 0 = position
// (phase 0..1, q8 grid, default 0.0), 1 = width (kTeethSigGrid index, 4
// bits — the grid has NINE values, idx 8 = 9.0; v4's 3-bit field silently
// truncated idx 8 to 0 (σ 9.0 → 0.3), fixed in v5), 2 = amplitude (q12
// [-1,1], default 0.0 — a 0-amplitude peak is OFF). Mirrored 1:1 in
// wte_compress.ts (teethParamBits/teethQuant/teethDequant) and wte-fit
// (types.rs).
inline uint32_t wte_teeth_bits(uint32_t p)
{
  const uint32_t f = p % 3U;
  return (f == 0U) ? 8U : (f == 1U) ? 4U : 12U;
}
inline float wte_teeth_default(uint32_t p)
{
  const uint32_t f = p % 3U;
  if (f == 1U) return kTeethSigGrid[WTE_TEETH_SIG_DEFAULT];
  return 0.f; // pos and amp default to 0
}
inline uint32_t wte_teeth_quant(uint32_t p, float v)
{
  const uint32_t f = p % 3U;
  if (f == 0U) return q8_phase_quant(v);
  if (f == 1U) return wte_teeth_width_idx(v);
  return q12_param_quant(v, -1.f, 1.f);
}
inline float wte_teeth_dequant(uint32_t p, uint32_t q)
{
  const uint32_t f = p % 3U;
  if (f == 0U) return q8_phase_dequant(q);
  if (f == 1U) return kTeethSigGrid[q & 7U];
  return q12_param_dequant(q, -1.f, 1.f);
}
inline bool wte_teeth_is_default(uint32_t p, float v)
{
  return wte_teeth_quant(p, v) == wte_teeth_quant(p, wte_teeth_default(p));
}

// ---- DECODE (device side) ----------------------------------------------------
// Inflate the compressed payload and decode the compact stream into `doc`.
// `payload`/`payload_len` is the FULL packet (header + compressed body).
// Returns true on success; on any failure (bad magic/version, crc mismatch,
// inflate error, decode overflow) returns false and leaves `doc` unmodified so
// the caller keeps the last good table.
inline bool wte_wire_decode(const uint8_t *payload, size_t payload_len, WTEDoc *doc)
{
  if (payload == nullptr || doc == nullptr) return false;
  if (payload_len < WTE_WIRE_HDR_LEN) return false;
  // ---- header ----
  if (payload[0] != 0x57u || payload[1] != 0x54u || payload[2] != WTE_WIRE_VERSION) return false;
  if (payload[3] != WTE_WIRE_VERSION) return false;
  const uint8_t flags = payload[4];
  const uint32_t crc = (uint32_t)payload[5] | ((uint32_t)payload[6] << 8) |
                       ((uint32_t)payload[7] << 16) | ((uint32_t)payload[8] << 24);
  const uint32_t raw_len = (uint32_t)payload[9] | ((uint32_t)payload[10] << 8);
  if (raw_len == 0u || raw_len > WTE_WIRE_COMPACT_MAX) return false;
  const uint32_t comp_len = (uint32_t)(payload_len - WTE_WIRE_HDR_LEN);
  if (comp_len > WTE_WIRE_COMPRESSED_MAX) return false;
  const uint8_t *body = payload + WTE_WIRE_HDR_LEN;

  // ---- inflate (device side) ----
  uint8_t compact[WTE_WIRE_COMPACT_MAX];
  if (flags & WTE_WIRE_FLAG_DEFLATE)
  {
    size_t out_len = raw_len;
    size_t got = tinfl_decompress_mem_to_mem(compact, out_len, body, comp_len, 0 /* raw deflate */);
    if (got != raw_len) return false;
  }
  else // no-deflate fallback: body is the raw compact stream
  {
    if (comp_len < raw_len) return false;
    for (uint32_t i = 0; i < raw_len; i++) compact[i] = body[i];
  }

  // ---- CRC check (over the compact stream) ----
  if (wte_crc32(compact, raw_len) != crc) return false;

  // ---- decode compact -> WTEDoc ----
  BitReader r;
  r.init(compact, raw_len);
  // v5: document-wide canonical Huffman tables — 31 source + 16 warp symbols,
  // 4-bit code lengths each (0 = absent). The canonical codes are derived from
  // the lengths (DEFLATE construct), identically here and in the encoders.
  uint8_t slens[31], wlens[16];
  for (int i = 0; i < 31; i++) slens[i] = (uint8_t)r.get(4);
  for (int i = 0; i < 16; i++) wlens[i] = (uint8_t)r.get(4);
  if (!r.ok) return false;
  uint16_t scode[31], wcode[16];
  wte_huff_codes(slens, 31, scode);
  wte_huff_codes(wlens, 16, wcode);

  for (uint32_t f = 0; f < WTE_WAVE_COUNT; f++)
  {
    WTEWaveDoc *w = &doc->waves[f];
    w->combine = (uint8_t)r.get(3);
    w->invert = (uint8_t)r.get(1);
    w->mirror = (uint8_t)r.get(1);
    uint32_t sc = r.get(4); // v3: packed source count (0..8)
    if (sc > WTE_SOURCES_PER_WAVE) sc = WTE_SOURCES_PER_WAVE;
    for (uint32_t s = 0; s < WTE_SOURCES_PER_WAVE; s++)
    {
      WTESourceDoc *src = &w->sources[s];
      if (s < sc)
      {
        src->enabled = 1u;
        uint8_t t;
        if (!wte_huff_decode(r, scode, slens, 31, &t)) return false; // v5: Huffman type
        src->type = t;
        src->harmonic = q8_harmonic_dequant(r.get(8));
        src->phase = q8_phase_dequant(r.get(8));
        src->gain = q8_gain_dequant(r.get(8));
        src->bias = q8_bias_dequant(r.get(8));
        // v4/v5: the Teeth source (type 30) carries a default-omitted 24-param
        // block. v5: the mask is SPARSE and the amp values are Δ-CODED
        // (pos/width fields keep their raw widths; width = 4 bits in v5 —
        // the 9-entry sig grid needs idx 8).
        if (src->type == WTE_SOURCE_TEETH)
        {
          uint32_t tmask;
          if (!wte_read_mask(r, WTE_TEETH_PARAMS, 5, 5, &tmask)) return false;
          for (uint32_t p = 0; p < WTE_TEETH_PARAMS; p++)
          {
            if (!(tmask & (1u << p))) { src->teeth[p] = wte_teeth_default(p); continue; }
            const uint32_t fld = p % 3U;
            if (fld == 0u)
              src->teeth[p] = q8_phase_dequant(r.get(8));
            else if (fld == 1u)
            {
              // 4-bit index into the 9-entry grid; the encoder only ever
              // writes 0..8 — clamp for robustness against corrupt data.
              const uint32_t qi = r.get(4);
              src->teeth[p] = kTeethSigGrid[qi < 9U ? qi : 8U];
            }
            else
            {
              const uint32_t qdef = q12_param_quant(wte_teeth_default(p), -1.f, 1.f);
              if (!wte_read_value(r, qdef, -1.f, 1.f, &src->teeth[p])) return false;
            }
          }
        }
        else
        {
          for (uint32_t p = 0; p < WTE_TEETH_PARAMS; p++) src->teeth[p] = 0.f;
        }
        uint32_t pc = r.get(3);
        if (pc > WTE_MAX_WARPS_PER_STACK) pc = WTE_MAX_WARPS_PER_STACK;
        w->psr_cnt[s] = (uint8_t)pc;
        for (uint32_t k = 0; k < pc; k++)
        {
          WTEWarpDoc *wr = &w->psr[s][k];
          if (!wte_huff_decode(r, wcode, wlens, 16, &wr->type)) return false; // v5: Huffman type
          wr->enabled = (uint8_t)r.get(1);
          uint32_t mask;
          if (!wte_read_mask(r, WTE_MAX_WARP_PARAMS, 4, 4, &mask)) return false; // v5: sparse mask
          wr->param_count = WTE_MAX_WARP_PARAMS;
          const WteWarpMeta &m = wte_warp_meta(wr->type);
          for (uint32_t p = 0; p < WTE_MAX_WARP_PARAMS; p++)
          {
            if (p < m.param_count && (mask & (1u << p)))
            {
              float lo, hi;
              wte_param_range(wr->type, (uint8_t)p, &lo, &hi);
              const uint32_t qdef = q12_param_quant(m.params[p].def, lo, hi);
              if (!wte_read_value(r, qdef, lo, hi, &wr->params[p])) return false; // v5: Δ-coded
            }
            else
            {
              wr->params[p] = (p < m.param_count) ? m.params[p].def : 0.0f;
            }
          }
        }
      }
      else
      {
        src->enabled = 0u;
        src->type = 0; src->harmonic = 1.0f; src->phase = 0.0f; src->gain = 1.0f; src->bias = 0.0f;
        for (uint32_t p = 0; p < WTE_TEETH_PARAMS; p++) src->teeth[p] = 0.f;
        w->psr_cnt[s] = 0u;
      }
    }
    uint32_t oc = r.get(4);
    if (oc > WTE_MAX_WARPS_PER_STACK) oc = WTE_MAX_WARPS_PER_STACK;
    w->out_cnt = (uint8_t)oc;
    for (uint32_t k = 0; k < oc; k++)
    {
      WTEWarpDoc *wr = &w->out[k];
      if (!wte_huff_decode(r, wcode, wlens, 16, &wr->type)) return false; // v5: Huffman type
      wr->enabled = (uint8_t)r.get(1);
      uint32_t mask;
      if (!wte_read_mask(r, WTE_MAX_WARP_PARAMS, 4, 4, &mask)) return false; // v5: sparse mask
      wr->param_count = WTE_MAX_WARP_PARAMS;
      const WteWarpMeta &m = wte_warp_meta(wr->type);
      for (uint32_t p = 0; p < WTE_MAX_WARP_PARAMS; p++)
      {
        if (p < m.param_count && (mask & (1u << p)))
        {
          float lo, hi;
          wte_param_range(wr->type, (uint8_t)p, &lo, &hi);
          const uint32_t qdef = q12_param_quant(m.params[p].def, lo, hi);
          if (!wte_read_value(r, qdef, lo, hi, &wr->params[p])) return false; // v5: Δ-coded
        }
        else
        {
          wr->params[p] = (p < m.param_count) ? m.params[p].def : 0.0f;
        }
      }
    }
    if (!r.ok) return false;
  }
  return true;
}

// ---- ENCODE (reference / web-mirror) -----------------------------------------
// Produce the compact stream for `doc` into `compact` (>= WTE_WIRE_COMPACT_MAX
// bytes). Returns the compact length, or 0 on overflow. Canonical layout spec;
// the web encoder (wte_compress.ts) must match it byte-for-byte (verified by
// the round-trip harness).

// v5 warp writer: Huffman type | enabled(1) | sparse mask | Δ-coded values.
inline void wte_wire_write_warp_v5(BitWriter &w, const WTEWarpDoc &wr,
                                   const uint16_t *wcode, const uint8_t *wlens)
{
  w.put(wcode[wr.type], wlens[wr.type]); // v5: Huffman type
  w.put(wr.enabled ? 1u : 0u, 1);
  uint32_t mask = 0;
  const WteWarpMeta &m = wte_warp_meta(wr.type);
  for (uint32_t p = 0; p < m.param_count && p < WTE_MAX_WARP_PARAMS; p++)
    if (!wte_param_is_default(wr.type, (uint8_t)p, wr.params[p]))
      mask |= (1u << p);
  wte_write_mask(w, mask, WTE_MAX_WARP_PARAMS, 4, 4); // v5: sparse mask
  for (uint32_t p = 0; p < m.param_count && p < WTE_MAX_WARP_PARAMS; p++)
    if (mask & (1u << p))
    {
      float lo, hi;
      wte_param_range(wr.type, (uint8_t)p, &lo, &hi);
      const uint32_t qdef = q12_param_quant(m.params[p].def, lo, hi);
      wte_write_value(w, q12_param_quant(wr.params[p], lo, hi), qdef); // v5: Δ-coded
    }
}

// v5 teeth writer: sparse 24-param mask; pos raw 8, width raw 4, amp
// Δ-coded.
inline void wte_wire_write_teeth_v5(BitWriter &w, const WTESourceDoc &src)
{
  uint32_t tmask = 0;
  for (uint32_t p = 0; p < WTE_TEETH_PARAMS; p++)
    if (!wte_teeth_is_default(p, src.teeth[p]))
      tmask |= (1u << p);
  wte_write_mask(w, tmask, WTE_TEETH_PARAMS, 5, 5); // v5: sparse mask
  for (uint32_t p = 0; p < WTE_TEETH_PARAMS; p++)
  {
    if (!(tmask & (1u << p))) continue;
    const uint32_t fld = p % 3U;
    if (fld == 0u)
      w.put(q8_phase_quant(src.teeth[p]), 8);
    else if (fld == 1u)
      w.put(wte_teeth_width_idx(src.teeth[p]), 4); // v5: 4-bit (9-entry grid)
    else
    {
      const uint32_t qdef = q12_param_quant(wte_teeth_default(p), -1.f, 1.f);
      wte_write_value(w, q12_param_quant(src.teeth[p], -1.f, 1.f), qdef); // v5: Δ-coded
    }
  }
}

inline uint32_t wte_wire_encode(const WTEDoc *doc, uint8_t *compact, uint32_t compact_cap)
{
  // ---- pass 1: type frequencies + packed-layout validation ----
  uint16_t sfreq[31] = {0}, wfreq[16] = {0};
  uint32_t sc[WTE_WAVE_COUNT];
  for (uint32_t f = 0; f < WTE_WAVE_COUNT; f++)
  {
    const WTEWaveDoc &wd = doc->waves[f];
    uint32_t n = 0;
    bool packed = true;
    for (uint32_t s = 0; s < WTE_SOURCES_PER_WAVE; s++)
      if (wd.sources[s].enabled) { if (s != n) packed = false; n++; }
    if (!packed) return 0; // gapped layout: refuse (matches the TS encoder)
    sc[f] = n;
    for (uint32_t s = 0; s < n; s++)
    {
      const uint8_t t = wd.sources[s].type;
      if (t < WTE_SOURCE_COUNT) sfreq[t]++;
      uint32_t pc = wd.psr_cnt[s];
      if (pc > 7u) pc = 7u; // 3-bit field
      for (uint32_t k = 0; k < pc; k++)
        if (wd.psr[s][k].type < WTE_WARP_COUNT) wfreq[wd.psr[s][k].type]++;
    }
    uint32_t oc = wd.out_cnt;
    if (oc > WTE_MAX_WARPS_PER_STACK) oc = WTE_MAX_WARPS_PER_STACK;
    for (uint32_t k = 0; k < oc; k++)
      if (wd.out[k].type < WTE_WARP_COUNT) wfreq[wd.out[k].type]++;
  }

  // ---- canonical Huffman tables (mirror buildHuffman in wte_compress.ts) ----
  uint8_t slens[31], wlens[16];
  uint16_t scode[31], wcode[16];
  if (!wte_huff_lengths(sfreq, 31, slens)) return 0;
  if (!wte_huff_lengths(wfreq, 16, wlens)) return 0;
  wte_huff_codes(slens, 31, scode);
  wte_huff_codes(wlens, 16, wcode);

  // ---- pass 2: tables, then the waves ----
  BitWriter w;
  w.init(compact, compact_cap);
  for (int i = 0; i < 31; i++) w.put(slens[i], 4);
  for (int i = 0; i < 16; i++) w.put(wlens[i], 4);
  for (uint32_t f = 0; f < WTE_WAVE_COUNT; f++)
  {
    const WTEWaveDoc &wd = doc->waves[f];
    w.put(wd.combine, 3);
    w.put(wd.invert, 1);
    w.put(wd.mirror, 1);
    w.put(sc[f], 4);
    for (uint32_t s = 0; s < sc[f]; s++)
    {
      const WTESourceDoc &src = wd.sources[s];
      w.put(scode[src.type], slens[src.type]); // v5: Huffman type
      w.put(q8_harmonic_quant(src.harmonic), 8);
      w.put(q8_phase_quant(src.phase), 8);
      w.put(q8_gain_quant(src.gain), 8);
      w.put(q8_bias_quant(src.bias), 8);
      if (src.type == WTE_SOURCE_TEETH)
        wte_wire_write_teeth_v5(w, src);
      uint32_t pc = wd.psr_cnt[s];
      if (pc > 7u) pc = 7u; // 3-bit field (matches the TS encoder's slice(0,7))
      w.put(pc, 3);
      for (uint32_t k = 0; k < pc; k++)
        wte_wire_write_warp_v5(w, wd.psr[s][k], wcode, wlens);
    }
    uint32_t oc = wd.out_cnt;
    if (oc > WTE_MAX_WARPS_PER_STACK) oc = WTE_MAX_WARPS_PER_STACK;
    w.put(oc, 4);
    for (uint32_t k = 0; k < oc; k++)
      wte_wire_write_warp_v5(w, wd.out[k], wcode, wlens);
  }
  if (w.overflow) return 0;
  return w.byte_len();
}

// ---- Packet framing ------------------------------------------------------------
// Write the 11-byte header before a (deflate'd) compact stream. `out` must have
// room for WTE_WIRE_HDR_LEN bytes; the caller fills out[11..] with the deflate
// output. raw_len/crc are set here from the compact stream.
inline void wte_wire_write_header(uint8_t *out, const uint8_t *compact, uint32_t compact_len, bool deflate)
{
  out[0] = 0x57u; out[1] = 0x54u; out[2] = WTE_WIRE_VERSION;
  out[3] = WTE_WIRE_VERSION;
  out[4] = deflate ? (uint8_t)WTE_WIRE_FLAG_DEFLATE : 0u;
  const uint32_t crc = wte_crc32(compact, compact_len);
  out[5] = (uint8_t)(crc & 0xFFu);
  out[6] = (uint8_t)((crc >> 8) & 0xFFu);
  out[7] = (uint8_t)((crc >> 16) & 0xFFu);
  out[8] = (uint8_t)((crc >> 24) & 0xFFu);
  out[9] = (uint8_t)(compact_len & 0xFFu);
  out[10] = (uint8_t)((compact_len >> 8) & 0xFFu);
}
} // namespace wte_wire