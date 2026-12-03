// ceiling.ts — «механизм ограничен» diagnostic for the Import Wave tab.
//
// The WTE mechanism's LINEAR reach — what the additive warps and the sine
// sources can span, no matter how well the optimizer works:
//   - sine   k = 1..31  (Additive Shape 1..8 + Additive Hi 9..16 +
//                        Additive Ultra 17..31)
//   - cosine k = 1..16  (sine sources at phase 0.25/0.75, harmonic ≤ 16)
//   - DC
// Everything else — sine k ≥ 32 and cosine k ≥ 17 — cannot be produced (nor
// cancelled) by the mechanism at all. So the share of the RESIDUAL
// (target − fit) power that lives in that band is structurally unremovable:
// the badge reports it, and «механизм ограничен: N%» means "N% of the
// remaining error is not the optimizer's fault".
//
// Grid note: the fit contract's `target` is sampled on the render grid
// t = i/(N−1) — point N−1 duplicates the period start. The DFT below runs on
// the N−1 unique phases (uniform weights); the duplicated endpoint biases
// the power ratio by < 0.5%, irrelevant for a diagnostic badge.

const K_MAX = 64; // well past any target content (Roikat frames: 100% in k≤32)

/**
 * Share (percent, 0..100) of the residual (target − fit) power that lies in
 * the mechanism-inexpressible band (sine k ≥ 32 + cosine k ≥ 17). `null`
 * when the inputs are unusable (length mismatch, zero-length residual).
 */
export function ceilingPct(target: ArrayLike<number>, fit: ArrayLike<number>): number | null {
	const n = target.length;
	if (!fit || n !== fit.length || n < 8) return null;
	const N = n - 1; // unique phases
	// DFT of the residual on the unique-phase grid.
	const cosT = new Float64Array((K_MAX + 1) * N);
	const sinT = new Float64Array((K_MAX + 1) * N);
	for (let k = 0; k <= K_MAX; k++) {
		const w = (2 * Math.PI * k) / N;
		for (let i = 0; i < N; i++) {
			cosT[k * N + i] = Math.cos(w * i);
			sinT[k * N + i] = Math.sin(w * i);
		}
	}
	let total = 0; // over ALL 256 points (the duplicated endpoint included —
	// same point set rmsErr uses)
	for (let i = 0; i < n; i++) {
		const r = target[i] - fit[i];
		total += r * r;
	}
	let band = 0;
	for (let k = 1; k <= K_MAX; k++) {
		let c = 0;
		let s = 0;
		const base = k * N;
		for (let i = 0; i < N; i++) {
			const r = target[i] - fit[i];
			c += r * cosT[base + i];
			s += r * sinT[base + i];
		}
		// point-sum power of harmonic k's parts: A = 2c/N, B = 2s/N,
		// Σ x² = N(A²+B²)/2  ->  cos part = 2c²/N, sin part = 2s²/N
		const pkc = (2 * c * c) / N;
		const pks = (2 * s * s) / N;
		// inexpressible: sine k ≥ 32 OR cosine k ≥ 17
		if (k >= 32) band += pkc + pks; // both parts unreachable
		else if (k >= 17) band += pkc; // k 17..31: only the cosine part
	}
	if (total <= 1e-12) return null;
	return Math.min(100, (100 * band) / total);
}
