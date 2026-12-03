#!/usr/bin/env python3
"""
fit_coefficients.py — fit the committed approximation families used by the
fixed osc_wte_render.h (no libm on device — everything is committed
coefficients, verified here against the f64 golden (math.atan / math.log2)).

  1. fastatanf kernel on [0, 1]: an ODD polynomial
        k(x) = x * (p0 + p1*x^2 + ... + pD*x^(2D))
     (the same clamp +/-1000, |x|>1 -> pi/2 - atan(1/x) and oddness are kept
     outside the kernel — see osc_wte_render.h). The kernel is a fit of
     g(u) = atan(sqrt(u))/sqrt(u) on u in [0,1] (g(0) := 1), so k(0) = 0
     exactly and k is odd. Method: Chebyshev fit (dense grid) + classical
     Remez (LINEAR alternation equations for a polynomial) to equiripple.
     Target: max|k - atan| <= 1e-4 on [0,1] (measured on a 200001 grid).
  2. wte_log2_1pt(t) = log2(1+t) for t in [0, 1) — Chebyshev polynomial
     (dense-grid fit, measured on a 200001 grid), used by wte_powf:
     x = (1+t)*2^e  ->  log2(x) = e + log2(1+t).

Output: prints C++-ready coefficient lines + the measured max|delta| for the
osc_wte_render.h comment, and writes fit_coefficients.json. Deterministic.
"""

import json

import numpy as np
from numpy.polynomial.chebyshev import chebfit, chebval, cheb2poly


# ---------------------------------------------------------------------------
# Remez machinery (1-D)
# ---------------------------------------------------------------------------

def local_maxima_idx(v):
    """Indices of local maxima of |v| on a dense 1-D grid."""
    ae = np.abs(v)
    return [i for i in range(1, len(v) - 1) if ae[i] > ae[i - 1] and ae[i] >= ae[i + 1]]


def pick_alternation(x, E, n):
    """Max-min |E| subsequence of exactly n local-maxima points with strictly
    alternating signs. Returns indices into x or None."""
    cands = local_maxima_idx(E)
    if len(cands) < n:
        return None
    cands = sorted(cands, key=lambda i: -np.abs(E[i]))[:400]
    cands.sort()
    ae = np.abs(E)

    def feasible(T):
        states = {(0, 0)}
        for i in cands:
            if ae[i] < T:
                continue
            s = 1 if E[i] > 0 else -1
            add = [(cnt + 1, s) for (cnt, ls) in states if cnt < n and ls != s]
            states |= set(add)
            if any(cnt == n for cnt, _ in states):
                return True
        return any(cnt == n for cnt, _ in states)

    vals = sorted({ae[i] for i in cands}, reverse=True)
    lo, hi, best = 0, len(vals) - 1, None
    while lo <= hi:
        mid = (lo + hi) // 2
        if feasible(vals[mid]):
            best, lo = vals[mid], mid + 1
        else:
            hi = mid - 1
    if best is None:
        return None
    chain = {(0, 0): None}
    for i in cands:
        if ae[i] < best:
            continue
        s = 1 if E[i] > 0 else -1
        for (cnt, ls) in list(chain.keys()):
            if cnt < n and ls != s and (cnt + 1, s) not in chain:
                chain[(cnt + 1, s)] = (i, (cnt, ls))
    for (cnt, s2), tr in chain.items():
        if cnt == n:
            out = []
            t = (cnt, s2)
            while t != (0, 0):
                i, t = chain[t]
                out.append(i)
            return list(reversed(out))
    return None


def remez_polynomial(fit_fn, target_fn, domain, c0, iters=200):
    """Minimax-polish an initial Chebyshev coefficient set c0. fit_fn(c, xx)
    evaluates the polynomial (linear in c) at the points xx; target_fn(xx) is
    the golden. The Remez alternation equations are LINEAR in (c, e).
    Returns (coeffs, max_err, e)."""
    c = np.array(c0, dtype=float)
    fine = np.linspace(*domain, 40001)
    npar = len(c)
    e = 0.0
    for _it in range(iters):
        E = fit_fn(c, fine) - target_fn(fine)
        alt = pick_alternation(fine, E, npar + 1)
        if alt is None:
            break
        xa = fine[alt]
        fa = target_fn(xa)
        signs = np.array([1 if E[i] > 0 else -1 for i in alt])
        # LINEAR system: fit_c(xa_i) = fa_i + sigma_i * e
        # solve A_p * c + e_col * sigma = fa  ->  [A_p | sigma] [c; e] = fa
        A_p = np.column_stack([fit_fn(np.zeros_like(c) + np.eye(len(c))[j], xa)
                               for j in range(len(c))])
        sol = np.linalg.solve(np.hstack([A_p, signs.reshape(-1, 1)]), fa)
        c_new, e = sol[:len(c)], sol[len(c)]
        if np.max(np.abs(c_new - c)) < 1e-14 * max(1.0, np.max(np.abs(c))):
            c = c_new
            break
        c = c_new
    g = np.linspace(*domain, 200001)
    err = float(np.max(np.abs(fit_fn(c, g) - target_fn(g))))
    return c, err, e


# ---------------------------------------------------------------------------
# 1. atan kernel: k(x) = x * P(x^2), P(u) ~ atan(sqrt(u))/sqrt(u)
# ---------------------------------------------------------------------------

def g_of_u(u):
    """atan(sqrt(u))/sqrt(u) with the removable singularity at u = 0 := 1."""
    out = np.ones_like(u, dtype=float)
    m = u > 0
    out[m] = np.arctan(np.sqrt(u[m])) / np.sqrt(u[m])
    return out


def fit_atan_poly(deg_u: int = 6):
    """P(u) degree deg_u on u in [0,1]; kernel k(x) = x*P(x^2)."""
    def fit_fn(c, xx):
        u = xx * xx
        return chebval(u, c)  # chebfit/chebval pair, consistent (verified)

    def target_fn(xx):
        out = np.ones_like(xx)
        m = xx > 0
        out[m] = np.arctan(xx[m]) / xx[m]
        return out

    # initial: Chebyshev fit of g(u) = atan(sqrt(u))/sqrt(u) on u in [0,1]
    u = np.linspace(0.0, 1.0, 1001)
    c0 = chebfit(u, g_of_u(u), deg_u)
    c, err, e = remez_polynomial(fit_fn, target_fn, (0.0, 1.0), c0)
    # convert to the power basis on u (cheb2poly returns ASCENDING powers;
    # chebfit/chebval/cheb2poly are the consistent trio in numpy 1.21):
    powc = cheb2poly(c)
    grid = np.linspace(0.0, 1.0, 200001)
    err_pow = float(np.max(np.abs(grid * np.polyval(powc[::-1], grid * grid)
                               - np.arctan(grid))))
    return {"deg_u": deg_u, "cheb": list(c), "pow": list(powc),
            "e": float(e), "max_err": err, "max_err_powcheck": err_pow}


def check_full_fastatanf(powc):
    """Max error of the FULL fastatanf (clamp +/-1000, |x|>1 identity, odd)
    on [-4, 4] (the max warp argument: Waveshape Atan drive*|v| <= 4)."""
    def kernel(x):
        x2 = x * x
        s = 0.0
        for v in powc[::-1]:
            s = s * x2 + v  # power basis on x^2, low->high
        return x * s

    def fastatanf(x):
        if x > 1000:
            return np.pi / 2
        if x < -1000:
            return -np.pi / 2
        if x > 1:
            return np.pi / 2 - fastatanf(1 / x)
        if x < -1:
            return -np.pi / 2 - fastatanf(1 / x)
        return kernel(x)

    xs = np.linspace(-4.0, 4.0, 400001)[::40]
    return float(max(abs(fastatanf(v) - np.arctan(v)) for v in xs))


# ---------------------------------------------------------------------------
# 2. log2(1+t) polynomial on t in [0,1)
# ---------------------------------------------------------------------------

def fit_log2(deg: int = 12):
    t = np.linspace(0.0, 1.0, 501)
    c = chebfit(t, np.log2(1.0 + t), deg)
    powc = cheb2poly(c)
    full = np.linspace(0.0, 1.0, 200001)
    err = float(np.max(np.abs(np.polyval(powc[::-1], full) - np.log2(1.0 + full))))
    return list(powc), err


# ---------------------------------------------------------------------------
# 3. 2^f polynomial on f in [0, 1] (the fractional-exponent half of wte_powf)
# ---------------------------------------------------------------------------

def fit_pow2frac(deg: int = 10):
    import math
    from numpy.polynomial.chebyshev import cheb2poly
    gx = np.linspace(0.0, 1.0, 1001)
    gy = np.exp(np.log(2.0) * gx)
    c = chebfit(gx, gy, deg)

    def fit_fn(cc, xx):
        return chebval(xx, cc)

    def target_fn(xx):
        return np.exp(math.log(2.0) * xx)

    c, _err, _e = remez_polynomial(fit_fn, target_fn, (0.0, 1.0), c)
    powc = cheb2poly(c)
    full = np.linspace(0.0, 1.0, 200001)
    err = float(np.max(np.abs(np.polyval(powc[::-1], full) - 2.0 ** full)))
    return list(powc), err


def f32_literals(tag: str, coeffs):
    import struct
    print(f"   f32 literals ({tag}):")
    lit = []
    for v in coeffs:
        f = struct.unpack(">f", struct.pack(">f", v))[0]
        lit.append(f)
        print(f"     {v!r}  ->  {f!r}f   (diff {abs(v - f):.2e})")
    return lit


# ---------------------------------------------------------------------------

def main():
    out = {}
    print("=== fastatanf odd-polynomial kernel (max|delta| vs math.atan) ===")
    fits = {}
    for deg_u in (5, 6, 7):
        r = fit_atan_poly(deg_u)
        full = check_full_fastatanf(r["pow"])
        r["full_-4_4"] = full
        print(f"deg_u = {deg_u} (kernel degree {2 * deg_u + 1} in x): "
              f"max|delta| [0,1] = {r['max_err']:.3e} (pow-check "
              f"{r['max_err_powcheck']:.3e}), full fastatanf [-4,4] = {full:.3e}")
        fits[deg_u] = r
    best = fits[7]  # deg_u = 7 chosen: 6x smaller error for +1 coefficient
    print(f"\nCHOSEN: deg_u = {best['deg_u']}")
    print(f"   power-basis coeffs of P (low -> high, kernel = x * P(x^2)):")
    for i, v in enumerate(best["pow"]):
        print(f"   p[{i}] = {v:.17g}")
    f32_literals("atan", best["pow"])
    out["atan"] = best
    out["atan_all"] = {str(k): v for k, v in fits.items()}

    powc, err = fit_log2(12)
    print(f"\n=== wte_log2_1pt (log2(1+t), t in [0,1)) degree {len(powc) - 1} ===")
    print(f"max|delta| = {err:.3e}")
    for i, v in enumerate(powc):
        print(f"   p[{i}] = {v:.17g}")
    f32_literals("log2", powc)
    out["log2"] = {"coeffs": powc, "max_err": err}

    p2c, p2err = fit_pow2frac(10)
    print(f"\n=== wte_pow2frac (2^f, f in [0,1]) degree {len(p2c) - 1} ===")
    print(f"max|delta| = {p2err:.3e}")
    for i, v in enumerate(p2c):
        print(f"   p[{i}] = {v:.17g}")
    f32_literals("pow2frac", p2c)
    out["pow2frac"] = {"coeffs": p2c, "max_err": p2err}

    with open(__file__.replace("fit_coefficients.py", "fit_coefficients.json"), "w") as f:
        json.dump(out, f, indent=1)
    print("\nwrote fit_coefficients.json")


if __name__ == "__main__":
    main()
