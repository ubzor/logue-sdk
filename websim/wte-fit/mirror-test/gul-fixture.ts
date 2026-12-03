// READ-ONLY copy of the pure parts of `websim/app/src/lib/editor/store.svelte.ts`
// (GUL_RECIPE + createDefaultWave) and `newSource` from types.ts — used as the
// GUL fixture for the Rust<->JS render mirror test. Do not edit: keep in sync
// with the source of truth in the app (which this file must mirror verbatim).

import {
	newSource,
	SOURCES_PER_WAVE,
	WAVE_COUNT,
} from '../../app/src/lib/editor/types';
import type {
	SourceType,
	WaveConfig,
	SourceConfig,
	WarpList,
} from '../../app/src/lib/editor/types';

type GulSrc = [SourceType, number, number]; // [shape, harmonic, pre-norm gain]
const GUL_RECIPE: readonly GulSrc[][] = [
	// 0: deep throb -- fat f/4 + f/2, quiet bell h2 sparkle
	[['Sine', 0.25, 1.8], ['Triangle', 0.5, 1.05], ['Bell', 2, 0.15]],
	// 1: breathing bass -- fat f/4, FM wobble f/2, sine h3 shimmer
	[['Sine', 0.25, 1.65], ['FM Sine', 0.5, 0.75], ['Sine', 3, 0.15]],
	// 2: rounded moog-ish -- triangle f/2 + parabola h1, fat f/4, sine h2
	[['Triangle', 0.5, 0.9], ['Parabola', 1, 0.4], ['Sine', 0.25, 1.35], ['Sine', 2, 0.15]],
	// 3: asymmetric growl -- half-sine f/2, fat f/4, sine h2, sine h4 pinch
	[['Half Sine', 0.5, 0.85], ['Sine', 0.25, 1.35], ['Sine', 2, 0.2], ['Sine', 4, 0.1]],
	// 4: square-ish drone -- pulse f/2, fat f/4, sine h3
	[['Pulse', 0.5, 0.65], ['Sine', 0.25, 1.5], ['Sine', 3, 0.15]],
	// 5: organ drone -- fat f/4, organ h1 (built-in h2/h3), FM f/2
	[['Sine', 0.25, 1.5], ['Organ', 1, 0.5], ['FM Sine', 0.5, 0.55]],
	// 6: squared-sine mid-low -- sine^2 f/2, fat f/4, sine h2
	[['Sine²', 0.5, 0.85], ['Sine', 0.25, 1.3], ['Sine', 2, 0.2]],
	// 7: ringing low -- triangle f/2, fat f/4, ring sine h2
	[['Triangle', 0.5, 0.85], ['Sine', 0.25, 1.35], ['Ring Sine', 2, 0.2]],
	// 8: CLASSIC GUL (resting) -- fat f/4 + f/2 + fundamental + breathing h2
	[['Sine', 0.25, 1.5], ['Sine', 0.5, 1.05], ['Sine', 1, 0.5], ['FM Sine', 2, 0.2]],
	// 9: stepped drone -- stairs f/2, fat f/4, bell h2
	[['Stairs', 0.5, 0.75], ['Sine', 0.25, 1.4], ['Bell', 2, 0.15]],
	// 10: trapezoid hum -- trap f/2, fat f/4, sine h3
	[['Trapezoid', 0.5, 0.85], ['Sine', 0.25, 1.35], ['Sine', 3, 0.15]],
	// 11: smooth S -- s-curve f/2, fat f/4, sine h2
	[['S-Curve', 0.5, 0.85], ['Sine', 0.25, 1.35], ['Sine', 2, 0.18]],
	// 12: saw hint -- sync saw f/2 (buzz), fat f/4, sine h4
	[['Sync Saw', 0.5, 0.55], ['Sine', 0.25, 1.5], ['Sine', 4, 0.12]],
	// 13: bumpy low -- two bumps f/2, fat f/4, bell h3
	[['Two Bumps', 0.5, 0.75], ['Sine', 0.25, 1.4], ['Bell', 3, 0.15]],
	// 14: pinched -- pinch f/2, fat f/4, sine h2
	[['Pinch', 0.5, 0.85], ['Sine', 0.25, 1.35], ['Sine', 2, 0.18]],
	// 15: asymmetric close (mirror of 3) -- triangle f/2, fat f/4, FM h3
	[['Triangle', 0.5, 0.85], ['Sine', 0.25, 1.35], ['FM Sine', 3, 0.15]],
];

function defaultWaveNorm(index: number): number {
	let n = 0;
	for (const [, , g] of GUL_RECIPE[index]) n += g;
	return n > 0 ? n : 1;
}

export function createDefaultWave(index: number): WaveConfig {
	const norm = defaultWaveNorm(index);
	const srcs: SourceConfig[] = GUL_RECIPE[index].map(([type, harmonic, gain]) => ({
		...newSource(type, true),
		harmonic,
		gain: gain / norm,
	}));
	while (srcs.length < SOURCES_PER_WAVE) srcs.push(newSource('Sine', false));
	return {
		name: `Wave ${index + 1}`,
		sources: srcs,
		combine: 'Sum',
		modifiers: { invert: false, mirror: false },
		perSourceWarp: Array.from({ length: SOURCES_PER_WAVE }, () => [] as WarpList),
		outputWarp: [] as WarpList,
	};
}

export function createDefaultWaves(): WaveConfig[] {
	return Array.from({ length: WAVE_COUNT }, (_, i) => createDefaultWave(i));
}
