// ceiling.ts — «механизм ограничен» diagnostic for the Import Wave tab.
//
// The WTE mechanism's LINEAR reach — what the additive warps and the sine
// sources can span, no matter how well the optimizer works:
//   - sine   k = 1..31  (Additive Shape 1..8 + Additive Hi 9..16 +
//                        Additive Ultra 17..31)
//   - cosine k = 1..16  (sine sources at phase 0.25/0.75, harmonic ≤ 16) —
//                        AT MOST 8 of them at once (stage-2 slot capacity;
//                        the «пол» floor badge models it as the top-8
//                        largest-|A_k| cosines)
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

/**
 * The mechanism's FULL-SPAN floor (STAGE 2 capacity: EIGHT source slots):
 * the best rms a "8 sources (cosine 1..16) + additive 32-partial stack
 * (sine 1..31) + DC" structure could reach for this target, as a percent of
 * the target's rms.
 *
 * The N−1 unique render-grid phases span exactly one period, so the basis
 * (DC + cos 1..16 + sin 1..31) is strictly orthogonal there — the LSQ
 * solution IS the DFT. Stage-2 capacity: the additive warps carry the SINE
 * part of every harmonic 1..31 (and the DC), but the COSINE part of a
 * harmonic k≤16 is reachable only if one of the EIGHT source slots is
 * assigned to it — so the practical floor keeps the 8 largest-|A_k| cosine
 * harmonics and drops the rest (dropping a column of an orthogonal basis =
 * zeroing its coefficient, still an exact LSQ).
 *
 * Reading the badge row: `rel` (rmsErr/targetRms) near this floor → the
 * mechanism is the limit; `rel` well above it → the optimizer hasn't found
 * the recipe yet (search gap, e.g. REPORT §13 on 6042_07).
 */
export function spanFloorPct(target: ArrayLike<number>): number | null {
	const n = target.length;
	if (!target || n < 8) return null;
	const N = n - 1; // unique phases (the duplicated period endpoint)
	// DFT coefficients of the unique-phase sequence (exact LSQ solution).
	const a = new Float64Array(17); // cos k = 1..16
	const b = new Float64Array(32); // sin k = 1..31
	let mean = 0;
	for (let i = 0; i < N; i++) mean += target[i];
	mean /= N;
	for (let k = 1; k <= 31; k++) {
		const w = (2 * Math.PI * k) / N;
		let ck = 0;
		let sk = 0;
		for (let i = 0; i < N; i++) {
			const x = target[i] - mean;
			ck += x * Math.cos(w * i);
			sk += x * Math.sin(w * i);
		}
		const B = (2 * sk) / N;
		b[k] = B;
		if (k <= 16) a[k] = (2 * ck) / N;
	}
	// Stage-2 slot capacity: only 8 cosines can be carried — keep the 8
	// largest |A_k| (the fitter's best choice), drop the rest.
	const keep = new Uint8Array(17); // cosine harmonics that survive
	{
		const order = Array.from({ length: 16 }, (_, i) => i + 1)
			.sort((x, y) => Math.abs(a[y]) - Math.abs(a[x]));
		for (let j = 0; j < 8; j++) keep[order[j]] = 1;
	}
	// floor over the FULL point set (the period endpoint re-uses phase 0 —
	// every basis function is periodic in t with period 1)
	let ss = 0;
	let tot = 0;
	for (let i = 0; i < n; i++) {
		const t = i % N;
		let p = mean;
		for (let k = 1; k <= 16; k++) {
			if (keep[k]) p += a[k] * Math.cos((2 * Math.PI * k * t) / N);
		}
		for (let k = 1; k <= 31; k++) p += b[k] * Math.sin((2 * Math.PI * k * t) / N);
		const r = target[i] - p;
		ss += r * r;
		tot += target[i] * target[i];
	}
	if (tot <= 1e-12) return null;
	return (100 * Math.sqrt(ss / n)) / Math.sqrt(tot / n);
}
