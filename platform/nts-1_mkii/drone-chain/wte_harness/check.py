#!/usr/bin/env python3
"""
check.py — host-side reference check for the wte_harness output.

For each built-in (sine1 / tri1 / square1) it:
  1. runs the harness binary, parses the two JSON lines ({"points","frame"}
     int16 + {"float"} 17-digit floats);
  2. computes the f64 REFERENCE from the JS golden standard
     (websim/app/src/lib/wavetable/render.ts, SOURCE_FNS):
        t = i / (points-1)                      # renderWave, points=256
        Sine:     sin(2*pi*t)                   # h=1, p=0
        Triangle: tri(t) = 1 - 4*|frac(t)-0.5|
        Square:   +1 if sin(2*pi*t) >= 0 else -1
  3. quantizes the reference the SAME way as WteTable::regen
     (int32 trunc of v*32767, clamp [-32768, 32767]) and reports
        max|C++ int16 - ref int16|   (LSB)
        max|C++ float  - ref f64|    (abs)
  4. for sine1 counts zero crossings of the int16 frame:
        count of i in 1..255 where (f[i-1] < 0) != (f[i] < 0)
     One full period -> 2 (a +/- pair). The pre-fix 2*pi bug would give
     ~12-13 periods -> ~24-26.

Exit code 0 if all checks pass (max int16 delta <= 3 LSB for sine/tri,
<= 1 for square, crossings == 2), 1 otherwise.

Usage:  python3 check.py [HARNESS_BIN]   (default: ./wte_harness)
"""

import json
import math
import subprocess
import sys

TAU = math.pi * 2.0
N = 256
PTS = N - 1  # renderWave: t = i / max(1, points-1)


def frac(x: float) -> float:
    return x - math.floor(x)


def tri(u: float) -> float:
    return 1.0 - 4.0 * abs(frac(u) - 0.5)


def regen_quant(v: float) -> int:
    # C: int32_t v = (int32_t)(row[i] * 32767.f); clamp [-32768, 32767]
    q = int(v * 32767.0)  # int() truncates toward zero, like the C cast
    return max(-32768, min(32767, q))


def square_sign(t: float) -> float:
    """Exact sign of sin(2*pi*t) for t = i/255 (h=1, p=0).

    sign(sin(2*pi*u)) is +1 for u in [0, 0.5) and -1 for u in (0.5, 1),
    with EXACT zeros at u = 0 and u = 0.5 (both read +1 under the
    sin >= 0 convention). Using phase reduction instead of f64 Math.sin
    matters at the endpoints: f64 sin(2*pi*1.0) evaluates to
    -2.4e-16 (rounding artifact) and would falsely flip sample 255.
    """
    u = frac(t)
    if u == 0.0 or u == 0.5:
        return 1.0  # exact zero crossing, sin >= 0 convention
    return 1.0 if u < 0.5 else -1.0


def reference(name: str):
    ref = []
    for i in range(N):
        t = i / PTS
        if name == "sine1":
            ref.append(math.sin(TAU * t))
        elif name == "tri1":
            ref.append(tri(t))
        elif name == "square1":
            ref.append(square_sign(t))
        else:
            raise ValueError(name)
    return ref


def run_harness(hbin: str, name: str):
    out = subprocess.run([hbin, "--builtin", name],
                         capture_output=True, text=True, check=True).stdout
    lines = [l for l in out.strip().splitlines() if l.strip()]
    if len(lines) != 2:
        raise RuntimeError(f"expected 2 JSON lines, got {len(lines)}:\n{out}")
    obj0 = json.loads(lines[0])
    frame = obj0["frame"]
    frow = json.loads(lines[1])["float"]
    if obj0["points"] != N or len(frame) != N or len(frow) != N:
        raise RuntimeError(f"bad row shape: points={obj0['points']}, "
                           f"len(frame)={len(frame)}, len(float)={len(frow)}")
    return frame, frow


def main():
    hbin = sys.argv[1] if len(sys.argv) > 1 else "./wte_harness"
    failures = 0

    for name, lim in (("sine1", 3), ("tri1", 3), ("square1", 1)):
        frame, frow = run_harness(hbin, name)
        ref = reference(name)
        ref16 = [regen_quant(v) for v in ref]

        max_i = max(abs(frame[i] - ref16[i]) for i in range(N))
        max_f = max(abs(frow[i] - ref[i]) for i in range(N))

        crossings = ""
        ok = max_i <= lim
        if name == "sine1":
            zc = sum(1 for i in range(1, N)
                     if (frame[i - 1] < 0) != (frame[i] < 0))
            ok = ok and zc == 2
            crossings = f", zero-crossings={zc} (expect 2)"

        status = "PASS" if ok else "FAIL"
        if not ok:
            failures += 1
        print(f"[{status}] {name:8s} max|d int16| = {max_i} LSB (limit {lim})"
              f", max|d float| = {max_f:.3e}{crossings}")

    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
