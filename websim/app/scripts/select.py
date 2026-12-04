#!/usr/bin/env python3
"""Seed selection: 64 frames of a wavetable -> 16 waves (pure FPS).

The first and last frames are taken as-is; the other 14 are chosen by
Farthest Point Sampling on unit-normalized spectral feature vectors
([DC, power(k=1..32)] on the fitter's 256-point target grid — the SAME
resample as wte-fit/src/resample.rs: circular linear interp -> 512,
31-tap Blackman-windowed-sinc FIR (cutoff 0.45) -> take every 2nd sample).

Deterministic: ties break to the lowest index; FPS order is recorded.

Usage:
  python3 select.py "<table dir>" [--k 16] [--out selection.json]
Prints a report to stdout; writes the selection JSON (consumed by
make_seed.mjs) next to the table or to --out.
"""
import argparse
import json
import math
import os
import struct
import sys


# ---------------------------------------------------------------- RIFF ----
def read_wav(path):
    """RIFF/WAVE -> mono float samples in [-1,1] (PCM 8/16/32, IEEE float32)."""
    with open(path, "rb") as f:
        head = f.read(12)
        if len(head) < 12 or head[:4] != b"RIFF" or head[8:12] != b"WAVE":
            raise ValueError(f"{path}: not a RIFF/WAVE file")
        fmt = None
        data = None
        while True:
            hdr = f.read(8)
            if len(hdr) < 8:
                break
            name, size = hdr[:4], struct.unpack("<I", hdr[4:8])[0]
            body = f.read(size)
            pad = size & 1
            if pad:
                f.read(pad)
            if name == b"fmt " and fmt is None:
                audio_fmt, ch, rate, _, _, bps = struct.unpack("<HHIIHH", body[:16])
                fmt = (audio_fmt, ch, rate, bps)
            elif name == b"data" and data is None:
                data = body
        if fmt is None or data is None:
            raise ValueError(f"{path}: missing fmt/data chunk")
        audio_fmt, ch, rate, bps = fmt
        if ch == 0:
            raise ValueError(f"{path}: 0 channels")
        n = len(data) // (ch * (bps // 8))
        out = []
        for i in range(n):
            row = data[i * ch * (bps // 8):(i + 1) * ch * (bps // 8)]
            if bps == 8:
                v = sum(struct.unpack(f"<{ch}B", row)) / ch / 128.0 - 1.0
            elif bps == 16:
                v = sum(struct.unpack(f"<{ch}h", row)) / ch / 32768.0
            elif bps == 32 and audio_fmt == 3:
                v = sum(struct.unpack(f"<{ch}f", row)) / ch
            elif bps == 32:
                v = sum(struct.unpack(f"<{ch}i", row)) / ch / 2147483648.0
            else:
                raise ValueError(f"{path}: unsupported format (fmt={audio_fmt}, bps={bps})")
            out.append(v)
        return out


# ------------------------------------- resample.rs mirror (bitwise intent) --
_TAPS = None


def fir_taps():
    global _TAPS
    if _TAPS is not None:
        return _TAPS
    TAPS, CUTOFF = 31, 0.45
    c = (TAPS - 1) / 2
    h, s = [], 0.0
    for n in range(TAPS):
        m = (n - c) * 2.0 * CUTOFF
        sinc = 1.0 if abs(m) < 1e-12 else math.sin(math.pi * m) / (math.pi * m)
        w = 0.42 - 0.5 * math.cos(2 * math.pi * n / (TAPS - 1)) + 0.08 * math.cos(4 * math.pi * n / (TAPS - 1))
        v = 2.0 * CUTOFF * sinc * w
        s += v
        h.append(v)
    _TAPS = [v / s for v in h]
    return _TAPS


def to_256(samples):
    n = len(samples)
    taps = fir_taps()
    c = (len(taps) - 1) // 2
    if n == 512:
        x = list(samples)
    else:
        x = []
        for i in range(512):
            pos = ((i + 0.5) * n / 512.0) % n
            i0 = int(pos)
            i1 = (i0 + 1) % n
            fr = pos - i0
            x.append(samples[i0] * (1.0 - fr) + samples[i1] * fr)
    filtered = [0.0] * 512
    for i in range(512):
        acc = 0.0
        for k, t in enumerate(taps):
            acc += t * x[(i - c + k) % 512]
        filtered[i] = acc
    return [max(-1.0, min(1.0, filtered[2 * k])) for k in range(256)]


# ------------------------------------------------------------- features ----
def features(x256):
    """[DC, power k=1..32] on the N-1=255 unique-phase grid, unit L2-norm."""
    N = len(x256) - 1
    fea = [sum(x256) / len(x256)]
    for k in range(1, 33):
        w = 2.0 * math.pi * k / N
        c = 0.0
        s = 0.0
        for i in range(N):
            c += x256[i] * math.cos(w * i)
            s += x256[i] * math.sin(w * i)
        fea.append(c * c + s * s)
    nrm = math.sqrt(sum(v * v for v in fea)) or 1.0
    return [v / nrm for v in fea]


def dist(a, b):
    return math.sqrt(sum((x - y) * (x - y) for x, y in zip(a, b)))


# ------------------------------------------------------------------ FPS ----
def fps(feats, k):
    n = len(feats)
    picked = [0, n - 1]
    chosen = {0, n - 1}
    dmin = [min(dist(feats[i], feats[0]), dist(feats[i], feats[n - 1])) for i in range(n)]
    order = []
    for _ in range(k - 2):
        best, bd = -1, -1.0
        for i in range(n):
            if i in chosen:
                continue
            if dmin[i] > bd:  # strict '>' -> ties keep the LOWEST index
                bd = dmin[i]
                best = i
        picked.append(best)
        chosen.add(best)
        order.append((best, bd))
        for i in range(n):
            if i not in chosen:
                d = dist(feats[i], feats[best])
                if d < dmin[i]:
                    dmin[i] = d
    return picked, order


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("table_dir")
    ap.add_argument("--k", type=int, default=16)
    ap.add_argument("--out", default=None)
    args = ap.parse_args()

    d = args.table_dir
    files = sorted(f for f in os.listdir(d) if f.lower().endswith(".wav"))
    if len(files) < 2 * args.k:
        sys.exit(f"need >= {2*args.k} wavs, found {len(files)}")
    n = len(files)

    feats, x256s = [], []
    for f in files:
        x256 = to_256(read_wav(os.path.join(d, f)))
        x256s.append(x256)
        feats.append(features(x256))

    picked, order = fps(feats, args.k)
    indices = sorted(picked)
    # nearest neighbour of each picked (for the report)
    meta = []
    for i in indices:
        best_j, bd = -1, -1.0
        for j in indices:
            if j == i:
                continue
            dd = dist(feats[i], feats[j])
            if dd < bd or best_j == -1:
                bd = dd
                best_j = j
        meta.append({"idx": i, "file": files[i], "nearest": {"idx": best_j, "dist": round(bd, 4)}})

    table = os.path.basename(os.path.normpath(d))
    sel = {
        "table": table,
        "sourceDir": os.path.normpath(d),
        "nFrames": n,
        "k": args.k,
        "method": "fps",
        "fixed": [0, n - 1],
        "fpsOrder": [{"idx": i, "minDist": round(v, 4)} for i, v in order],
        "indices": indices,
        "frames": meta,
    }
    out = args.out or os.path.join(os.path.dirname(os.path.abspath(__file__)), "selection", f"{table}.json")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    with open(out, "w") as f:
        json.dump(sel, f, indent=1)

    print(f"table: {table}  ({n} frames -> {args.k})")
    print("fixed: 0, " + str(n - 1))
    print("fps order (step, index, min-dist to picked):")
    for st, (i, v) in enumerate(order, 1):
        print(f"  {st:2d}. #{i:02d}  d={v:.4f}")
    print("slot order (sorted): " + " ".join(f"{i:02d}" for i in indices))
    print(f"out: {os.path.normpath(out)}")


if __name__ == "__main__":
    main()
