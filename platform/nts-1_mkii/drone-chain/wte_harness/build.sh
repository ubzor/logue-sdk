#!/usr/bin/env bash
#
# build.sh — build the WTE verification harness (wte_harness/main.cc).
#
# The harness compiles the REAL production headers (drone-osc/osc_wte_*.h,
# common/osc_api.h, common/compress/miniz_tinfl.h) unmodified, plus the two C
# translation units the link needs:
#   - common/compress/miniz_tinfl.c  (raw-deflate inflate for --packet)
#   - websim/dsp/wavetable_lut.c     (the wt_sine_lut_f sine LUT osc_sinf uses)
# so the host binary exercises exactly the code that ships in the wasm sim.
#
# Build paths:
#   native (default / "auto"): g++ for main.cc, gcc for the .c files.
#   wasm   ("auto" fallback / forced): emcc/em++ -> harness.js, run with
#         node:  node harness.js --builtin sine1
#         (only needed if a native toolchain chokes on something).
#
# Usage:
#   ./build.sh           # auto: native, fall back to emscripten on failure
#   ./build.sh native    # force the native g++/gcc build
#   ./build.sh wasm      # force the emscripten build
#
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MKII="$(cd "$HERE/../.." && pwd)"   # platform/nts-1_mkii
ROOT="$(cd "$MKII/../.." && pwd)"   # repo root (logue-sdk)
DSP="$ROOT/websim/dsp"
EMCC="$ROOT/tools/emsdk/upstream/emscripten/emcc"
EMXX="$ROOT/tools/emsdk/upstream/emscripten/em++"

# Include paths:
#   drone-osc/          osc_wte_doc.h / osc_wte_render.h / osc_wte_wire.h
#   common/             osc_api.h (osc_sinf) + attributes.h + utils/float_math.h
#   common/compress/    miniz_tinfl.h / miniz_common.h
#   websim/dsp/         wavetable_lut.h (k_wt_sine_* sizes + wt_sine_lut_f decl)
# (main.cc pre-sets fixed_math.h's include guard on non-EMSCRIPTEN hosts, so
#  no CMSIS/arm_math.h is needed here — the host compiles the same
#  declaration set as the wasm build.)
# NOTE: osc_wte_wire.h finds miniz_tinfl.h by ITS OWN relative path
# (#include "../common/compress/miniz_tinfl.h"), and each .c file finds its own
# header by directory, so the two -I's for the .c dirs also keep the quoted
# includes of the C sources happy.
INC=(-I"$MKII/drone-osc" -I"$MKII/common" -I"$MKII/common/compress" -I"$DSP")

build_native() {
  echo "[wte_harness] native build (g++/gcc) -> $HERE/wte_harness"
  gcc -O2 -Wall "${INC[@]}" -c "$MKII/common/compress/miniz_tinfl.c" -o "$HERE/miniz_tinfl.o"
  gcc -O2 -Wall "${INC[@]}" -c "$DSP/wavetable_lut.c" -o "$HERE/wavetable_lut.o"
  g++ -O2 -Wall -std=c++17 "${INC[@]}" "$HERE/main.cc" \
      "$HERE/miniz_tinfl.o" "$HERE/wavetable_lut.o" -o "$HERE/wte_harness"
}

build_wasm() {
  echo "[wte_harness] emscripten build -> $HERE/harness.js (run: node harness.js ...)"
  "$EMCC" -O2 "${INC[@]}" -c "$MKII/common/compress/miniz_tinfl.c" -o "$HERE/miniz_tinfl.o"
  "$EMCC" -O2 "${INC[@]}" -c "$DSP/wavetable_lut.c" -o "$HERE/wavetable_lut.o"
  "$EMXX" -O2 -std=c++17 "${INC[@]}" "$HERE/main.cc" \
      "$HERE/miniz_tinfl.o" "$HERE/wavetable_lut.o" -o "$HERE/harness.js"
}

MODE="${1:-auto}"
case "$MODE" in
  native) build_native ;;
  wasm)   build_wasm ;;
  auto)
    if build_native; then :; else
      echo "[wte_harness] native build failed — falling back to emscripten..." >&2
      build_wasm
    fi
    ;;
  *) echo "usage: $0 [auto|native|wasm]" >&2; exit 1 ;;
esac
