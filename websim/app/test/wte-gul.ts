// ============================================================================
// wte-gul.ts — the default GUL document builder for the wte-wire tests.
//
// store.svelte.ts (GUL_RECIPE + createDefaultWaves) uses Svelte 5 runes and
// cannot be imported by plain node, so the recipe table is COPIED here and a
// plain function reproduces createDefaultWaves():
//   - sources from the table: type / harmonic / gain (divided by the
//     per-frame normalizer = sum of the pre-norm gains), phase = 0, bias = 0;
//   - empty slots padded with newSource('Sine', false) defaults
//     (harmonic 1, phase 0, gain 1, bias 0 — SOURCE_PARAM_SPECS defs);
//   - combine 'Sum', modifiers { invert: false, mirror: false },
//     perSourceWarp: 4 empty lists, outputWarp: [].
//
// Keep in sync with GUL_RECIPE / createDefaultWave in store.svelte.ts (and
// kGulRecipe / wte_default_wave in platform/.../drone-osc/osc_wte_doc.h).
// ============================================================================

import type { WaveConfig, SourceConfig, SourceType, CombineMode } from '../src/lib/editor/types';

/** copied from store.svelte.ts (GUL_RECIPE): [shape, harmonic, pre-norm gain] */
type GulSrc = [SourceType, number, number];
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

/** The default drone-gul wave at frame `index` (0..15) — mirrors createDefaultWave. */
export function gulWave(index: number): WaveConfig {
	const norm = defaultWaveNorm(index);
	const srcs: SourceConfig[] = GUL_RECIPE[index].map(([type, harmonic, gain]) => ({
		enabled: true,
		type,
		harmonic,
		phase: 0,
		gain: gain / norm,
		bias: 0,
	}));
	// Stage 2: packed variable 1..8 — NO disabled tail (the wire carries the
	// count, and the logical GUL is unchanged: 3-4 real voices per frame).
	return {
		name: `Wave ${index + 1}`,
		sources: srcs,
		combine: 'Sum' as CombineMode,
		modifiers: { invert: false, mirror: false },
		perSourceWarp: srcs.map(() => []),
		outputWarp: [],
	};
}

/** All 16 default waves — mirrors createDefaultWaves. */
export function gulWaves(): WaveConfig[] {
	return Array.from({ length: 16 }, (_, i) => gulWave(i));
}
