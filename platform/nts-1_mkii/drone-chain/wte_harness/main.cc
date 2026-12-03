//
// File: main.cc
//
// Standalone verification harness for the C++ WAVE-TABLE-EDITOR stack
// (drone-osc: osc_wte_doc.h / osc_wte_render.h / osc_wte_wire.h).
//
// WHY IT EXISTS
// -------------
// The C++ renderer (osc_wte_render.h) is a port of the web editor's
// reference renderer (websim/app/src/lib/wavetable/render.ts, f64 + Math.*).
// The 2026-12 "osc_sinf argument is in CYCLES, not radians" fix touched every
// osc_sinf() call site (30 source shapes + 15 warps + the 4 FM/comb shape
// sites in osc_mix.h). This program renders single-source built-in documents
// and decoded wire packets to one 256-point frame and prints both the float
// row and the int16 row (quantized EXACTLY like WteTable::regen,
// osc_wte.h:72-88) as JSON, so a host script (python3) can compute the
// reference formulas in f64 and check C++ <-> JS parity within the
// LUT/fast-math error (LUT ~7.5e-5 abs, fast-math helpers a bit more).
//
// It compiles the REAL production headers unmodified (no mocks), so a host
// run exercises exactly the code that ships in the wasm sim.
//
// USAGE
// -----
//   wte_harness --builtin sine1      # type 0 (Sine),      h=1 p=0 g=1 b=0
//   wte_harness --builtin tri1       # type 1 (Triangle),  h=1 p=0 g=1 b=0
//   wte_harness --builtin square1    # type 3 (Square),    h=1 p=0 g=1 b=0
//                                    #   (checks the sign convention: JS
//                                    #    sin>=0 ? +1 : -1)
//   wte_harness --packet SRC         # decode a serialized WTE wire packet
//                                    # (11-byte header + raw-deflate; future
//                                    # round-trip test input; osc_wte_wire.h).
//                                    # SRC: a file, '-' (stdin), or
//                                    # 'b64:DATA' (packet bytes base64'd in
//                                    # the arg — the emscripten/node route to
//                                    # host data: node harness.js --packet
//                                    # "b64:$(base64 -w0 doc.wte)")
//
// OUTPUT (stdout): two JSON objects, one per line:
//   {"points":256,"frame":[ <256 x int16> ]}
//   {"float":[ <256 x float, 17 significant digits = full float32> ]}
//
// EXIT CODES: 0 = ok, 1 = bad usage, 2 = file/decode error.
//
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <vector>

// Host-only: the production osc_api.h pulls in utils/fixed_math.h on
// non-EMSCRIPTEN builds — and the wasm build therefore NEVER compiles it
// (the include is #ifndef __EMSCRIPTEN__'d). fixed_math.h's q15/q31 helpers
// need ARM SIMD intrinsics (CMSIS core_cm7.h, ARM_MATH_CM7) that do not
// exist on a host, and the harness uses none of them (osc_sinf is pure
// float), so on a non-EMSCRIPTEN build we pre-set fixed_math.h's include
// guard below to compile EXACTLY the same declaration set the wasm build
// sees. Everything else (osc_api.h, osc_wte_*.h, miniz) is the real
// production code, unmodified.
#ifndef __EMSCRIPTEN__
#define __fixed_math_h  // suppress utils/fixed_math.h (host has no ARM SIMD)
#endif

// Include order matters: osc_wte_render.h USES osc_sinf() without declaring
// it (in the real unit build osc.h pulls osc_api.h in first, which is what
// this harness mirrors), so osc_api.h must come before the render header.
#include "osc_api.h"        // osc_sinf(): sine LUT lookup, argument in CYCLES
#include "osc_wte_doc.h"    // WTEDoc / WTEWaveDoc / WTESourceDoc
#include "osc_wte_render.h" // wte::render_wave — the C++ port of render.ts
#include "osc_wte_wire.h"   // wte_wire::wte_wire_decode — wire packet -> WTEDoc

namespace {

// One morph frame of the table is 256 points (WteTable::kPoints).
constexpr uint32_t kPoints = 256U;

// Render frame 0 of `doc` into float row `frow`, then quantize into `irow`
// EXACTLY like WteTable::regen() does (osc_wte.h:72-88):
//   int32 v = (int32)(row * 32767.f); clamp to [-32768, +32767].
// (The frame index fed to render_wave is 0 — it only seeds the Noise source's
//  mulberry32, which none of these single-source docs use.)
void render_frame0(const WTEDoc &doc, float *frow, int16_t *irow)
{
  wte::render_wave(doc.waves[0], frow, kPoints, 0);
  for (uint32_t i = 0; i < kPoints; i++)
  {
    int32_t v = (int32_t)(frow[i] * 32767.f);
    if (v > 32767) v = 32767;
    else if (v < -32768) v = -32768;
    irow[i] = (int16_t)v;
  }
}

// Built-in test document: WTEDoc zeroed, then ONE enabled source in wave 0
// (frame 0): the given type at harmonic 1, phase 0, gain 1, bias 0; Sum
// combine; no per-source warps, no output warps, no invert/mirror. This
// isolates one raw source shape — exactly what render.ts's SOURCE_FNS[type]
// produces for (t, h=1, p=0) — with everything else of the document ruled
// out.
void make_builtin(uint8_t type, WTEDoc *doc)
{
  std::memset(doc, 0, sizeof(*doc));
  WTEWaveDoc &w = doc->waves[0];
  WTESourceDoc &s = w.sources[0];
  s.enabled = 1U;
  s.type = type;
  s.harmonic = 1.f;
  s.phase = 0.f;
  s.gain = 1.f;
  s.bias = 0.f;
  w.combine = WTE_COMBINE_SUM; // 0, set explicitly for clarity
  // w.invert / w.mirror / psr_cnt[*] / out_cnt stay 0 from the memset.
}

// Print the rendered frame as the two JSON objects (see file header).
int render_to_stdout(const WTEDoc &doc)
{
  float frow[kPoints];
  int16_t irow[kPoints];
  render_frame0(doc, frow, irow);

  std::printf("{\"points\":%u,\"frame\":[", kPoints);
  for (uint32_t i = 0; i < kPoints; i++)
    std::printf("%s%d", (i ? "," : ""), (int)irow[i]);
  std::printf("]}\n");

  // 17 significant digits round-trip every float32 value exactly, so a host
  // script can reload the row without any float32->float64 ambiguity.
  std::printf("{\"float\":[");
  for (uint32_t i = 0; i < kPoints; i++)
    std::printf("%s%.17g", (i ? "," : ""), frow[i]);
  std::printf("]}\n");
  return 0;
}

// Standard base64 (RFC 4648: A-Z a-z 0-9 + / and '=' padding; whitespace
// skipped). Returns the number of decoded bytes written, or -1 on an illegal
// character / data-after-padding / output overflow. ~20 lines, no deps.
int b64_decode(const char *in, uint8_t *out, size_t cap)
{
  auto val = [](char c) -> int
  {
    if (c >= 'A' && c <= 'Z') return c - 'A';
    if (c >= 'a' && c <= 'z') return c - 'a' + 26;
    if (c >= '0' && c <= '9') return c - '0' + 52;
    if (c == '+') return 62;
    if (c == '/') return 63;
    return -1;  // '=', whitespace, or illegal (handled by caller)
  };
  size_t n = 0;
  uint32_t acc = 0;
  int bits = 0;
  bool padding = false;
  for (const char *p = in; *p; p++)
  {
    if (*p == '=' || *p == ' ' || *p == '\t' || *p == '\n' || *p == '\r')
    {
      if (*p == '=') padding = true;
      continue;
    }
    const int v = val(*p);
    if (v < 0) return -1;
    if (padding) return -1;  // data after '='
    acc = (acc << 6) | (uint32_t)v;
    bits += 6;
    if (bits >= 8)
    {
      bits -= 8;
      if (n >= cap) return -1;
      out[n++] = (uint8_t)((acc >> bits) & 0xFF);
    }
  }
  return (int)n;
}

// --packet SOURCE: load the full serialized wire packet (11-byte header +
// raw-deflate body) and decode it with the production decoder
// wte_wire_decode (magic/version/flags/crc32/inflate/bitstream — all of it).
//
// SOURCE may be:
//   FILE      — a host file
//   -         — STDIN (standard CLI convention; note: under the emscripten/
//               node fallback stdin is a UTF-8 TEXT channel, so binary
//               packets must use b64: there)
//   b64:DATA  — the packet bytes base64-encoded IN THE ARGUMENT. This is the
//               emscripten/node route to host data: under node the emscripten
//               FS is a private MEMFS with no host-file access, but argv is
//               intact:
//                 node harness.js --packet "b64:$(base64 -w0 doc.wte)"
int run_packet(const char *path)
{
  std::vector<uint8_t> buf;

  if (std::strncmp(path, "b64:", 4) == 0)
  {
    const char *b64 = path + 4;
    buf.resize(std::strlen(b64) / 4 * 3 + 4);  // upper bound on decoded size
    const int n = b64_decode(b64, buf.data(), buf.size());
    if (n < 0)
    {
      std::fprintf(stderr, "error: bad base64 in '--packet b64:...'\n");
      return 2;
    }
    buf.resize((size_t)n);
  }
  else
  {
    const bool from_stdin = (path[0] == '-' && path[1] == '\0');
    std::FILE *f = from_stdin ? stdin : std::fopen(path, "rb");
    if (!from_stdin && !f)
    {
      std::fprintf(stderr, "error: cannot open packet file '%s'\n", path);
      return 2;
    }

    if (from_stdin)
    {
      // Packets are tiny (<= WTE_WIRE_COMPRESSED_MAX + header); grow until
      // EOF, hard-capped at 1 MB so a stray pipe cannot OOM the harness.
      buf.resize(4096);
      size_t total = 0;
      while (total < (1U << 20))
      {
        if (total == buf.size()) buf.resize(buf.size() * 2);
        const size_t got =
            std::fread(buf.data() + total, 1, buf.size() - total, f);
        total += got;
        if (got == 0) break;  // EOF (or read error)
      }
      buf.resize(total);
      if (total == 0)
      {
        std::fprintf(stderr, "error: empty packet on stdin\n");
        return 2;
      }
    }
    else
    {
      std::fseek(f, 0, SEEK_END);
      const long sz = std::ftell(f);
      std::fseek(f, 0, SEEK_SET);
      if (sz <= 0)
      {
        std::fclose(f);
        std::fprintf(stderr, "error: packet file '%s' is empty\n", path);
        return 2;
      }
      buf.resize((size_t)sz);
      if (std::fread(buf.data(), 1, buf.size(), f) != buf.size())
      {
        std::fclose(f);
        std::fprintf(stderr, "error: short read on packet file '%s'\n", path);
        return 2;
      }
      std::fclose(f);
    }
  }

  WTEDoc doc;
  if (!wte_wire::wte_wire_decode(buf.data(), buf.size(), &doc))
  {
    std::fprintf(stderr,
                 "error: wte_wire_decode failed (bad magic/version, crc32 "
                 "mismatch, inflate error, or bitstream overflow)\n");
    return 2;
  }
  return render_to_stdout(doc);
}

} // namespace

int main(int argc, char **argv)
{
  if (argc == 3 && std::strcmp(argv[1], "--builtin") == 0)
  {
    WTEDoc doc;
    if (std::strcmp(argv[2], "sine1") == 0)
      make_builtin(0U, &doc); // Sine — the LUT path + the 1-period sanity check
    else if (std::strcmp(argv[2], "tri1") == 0)
      make_builtin(1U, &doc); // Triangle — the fracf/trif path
    else if (std::strcmp(argv[2], "square1") == 0)
      make_builtin(3U, &doc); // Square — the sign(sin) convention
    else
    {
      std::fprintf(stderr,
                   "usage: %s --builtin {sine1|tri1|square1}\n"
                   "       %s --packet FILE | - | b64:DATA\n",
                   argv[0], argv[0]);
      return 1;
    }
    return render_to_stdout(doc);
  }
  if (argc == 3 && std::strcmp(argv[1], "--packet") == 0)
    return run_packet(argv[2]);

  std::fprintf(stderr,
               "usage: %s --builtin {sine1|tri1|square1}\n"
               "       %s --packet FILE | - | b64:DATA\n",
               argv[0], argv[0]);
  return 1;
}
