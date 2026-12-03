// listen.ts — A/B "hear the difference" for the Import Wave tab.
//
// A wavetable frame is ONE PERIOD of a waveform, so "playing a wave" means
// tiling that period at a chosen pitch — exactly what a wavetable oscillator
// does. BOTH sides go through this same path (no engine, no wavetable —
// this is offline buffer rendering only):
//   original — the 256-point target frame the fitter approximated
//              (FitOutput.target), or the raw uploaded frame as fallback;
//   fit      — renderWave(recipe, 256, 0) of the local recipe.
//
// The frame (n points) is resampled to the AudioContext rate by LINEAR
// interpolation of the periodic table — the same class of resampler the
// engine's wavetable uses, and the honest aliasing of the shape is kept
// (no band-limiting): what you hear is what the oscillator would do.
//
// `renderFrame` is PURE (no AudioContext) so headless tests can compare its
// output against a reference implementation sample-for-sample.

/** Playback parameters (tab-local, no store). */
export const LISTEN = {
	/** One side of an A/B cycle (s). */
	abCycleSeconds: 0.75,
	/** A/B cycles = abCycles * 2 * abCycleSeconds ≈ 6 s total. */
	abCycles: 4,
	/** Solo (Original / Fit) play length (s). */
	soloSeconds: 4,
	/** Common gain for both sides (no per-side normalization — amplitude
	 *  mismatch must stay audible in A/B). */
	gain: 0.7,
} as const;

/**
 * Render one period of `frame` (n points, values in [-1, 1]) at `freq` Hz
 * into `seconds` of mono audio at `sampleRate`. Pure — no DOM/AudioContext.
 * Phase advances `freq / sampleRate` periods per sample; the frame is
 * treated as periodic (linear interp wraps the last→first point).
 */
export function renderFrame(
	frame: ArrayLike<number>,
	freq: number,
	sampleRate: number,
	seconds: number,
	gain: number
): Float32Array {
	const n = frame.length;
	const len = Math.max(1, Math.round(sampleRate * seconds));
	const out = new Float32Array(len);
	if (n < 2) {
		out.fill(0);
		return out;
	}
	const step = (freq / sampleRate) * n; // table units per output sample
	for (let i = 0; i < len; i++) {
		const x = i * step;
		const xi = Math.floor(x);
		const f = x - xi;
		const a = frame[xi % n];
		const b = frame[(xi + 1) % n];
		out[i] = (a + (b - a) * f) * gain;
	}
	return out;
}

/**
 * Build an AudioBuffer for one side (frame resampled as above) and start it
 * at `when` (AudioContext time). The source self-stops after `seconds`.
 * Returns the node so the caller can stop it early (early stop() is safe).
 */
export function playSegment(
	ctx: BaseAudioContext,
	frame: ArrayLike<number>,
	freq: number,
	seconds: number,
	gain: number,
	when: number
): AudioBufferSourceNode {
	const buf = ctx.createBuffer(1, Math.max(1, Math.round(ctx.sampleRate * seconds)), ctx.sampleRate);
	buf.copyToChannel(renderFrame(frame, freq, ctx.sampleRate, seconds, gain), 0);
	const src = ctx.createBufferSource();
	src.buffer = buf;
	src.connect(ctx.destination);
	src.start(when);
	src.stop(when + seconds);
	return src;
}
