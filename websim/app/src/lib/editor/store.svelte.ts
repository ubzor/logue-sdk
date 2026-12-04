// ============================================================================
// Wave Table Editor — reactive store (Svelte 5 runes).
//
// A single EditorStore holds the whole document: 16 waves, each with 1..8
// sources (packed, variable), a combine mode, two boolean modifiers, a
// per-source warp stack and an output warp stack. The store exposes the raw
// `waves` array (deeply reactive via $state) plus a set of helper functions
// that mutate it in a predictable, UI-friendly way.
//
// This module is STRUCTURE ONLY — it does not render any wave. The future
// renderer will read editor.waves and turn each WaveConfig into a polyline.
// ============================================================================

import {
	WAVE_COUNT,
	MAX_SOURCES_PER_WAVE,
	newSource,
	defaultTeeth,
	newWarp,
	defaultWarpParams,
	newWarpId,
	type WaveConfig,
	type SourceConfig,
	type SourceType,
	type CombineMode,
	type CombineModifiers,
	type WarpList,
	type WarpItem,
	type WarpType,
	type WarpParams,
} from './types';

// ---------------------------------------------------------------------------
// Factories (defaults)
// ---------------------------------------------------------------------------

// The DEFAULT document is a 16-frame DRONE-GUL wavetable (mirrors kGulRecipe /
// wte_default_wave in osc_wte_doc.h — keep the two in sync). The A+B voices
// read it at a shared morph position (frame ~7.5 at rest = the table middle),
// so the "default sound" is the middle waves and the Wave-LFO sweep moves
// across the rest.
//
// DESIGN GOAL: a low, sub-bass-heavy "drone gul". Every frame carries an
// explicit SUB-BASS source (h=0.25 = f/4 or h=0.5 = f/2) with a dominant gain,
// plus one or two mid-low character sources (h<=1). The 16 frames are 16
// DIFFERENT waveform recipes so a full Wave-LFO sweep morphs through distinct
// low timbres instead of crossfading one shape.
// BASS BOOST: the sub-bass (h=0.25/0.5) gains are boosted ~x1.5 vs the
// character sources (h>=1, kept at base level), so the f/2 + f/4 pair carries
// ~80-95% of each frame's normalized level — the default table reads clearly
// bass-forward in both the 3D view and the audio. Only h = 0.25 / 0.5 / 1 / 2
// are used: 0.25 and 0.5 quantize EXACTLY in the 8-bit wire format (step
// 16/255), so they are bit-stable web-sim <-> wasm.
// Gains are divided by a per-frame normalizer (sum of enabled gains) so every
// frame peaks in roughly [-1, +1] — the morph stays level-stable.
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

/** The default drone-gul wave at frame `index` (0..15). See the comment above.
 *  Stage 2: the GUL recipes are 3-4 voices and stay UNPADDED (the model is
 *  packed variable 1..8 — no disabled tail slots). */
export function createDefaultWave(index: number): WaveConfig {
	const norm = defaultWaveNorm(index);
	const srcs: SourceConfig[] = GUL_RECIPE[index].map(([type, harmonic, gain]) => ({
		...newSource(type, true),
		harmonic,
		gain: gain / norm,
	}));
	return {
		name: `Wave ${index + 1}`,
		sources: srcs,
		combine: 'Sum',
		modifiers: { invert: false, mirror: false },
		perSourceWarp: srcs.map(() => [] as WarpList),
		outputWarp: [] as WarpList,
	};
}

/** All 16 default waves. */
export function createDefaultWaves(): WaveConfig[] {
	return Array.from({ length: WAVE_COUNT }, (_, i) => createDefaultWave(i));
}

// ---------------------------------------------------------------------------
// Warp-list helpers (operate on a WarpList in place; safe under $state)
// ---------------------------------------------------------------------------

function warpIndex(list: WarpList, id: string): number {
	return list.findIndex((w) => w.id === id);
}

function addToWarpList(list: WarpList, item: WarpItem): void {
	list.push(item);
}

function removeWarpFromList(list: WarpList, id: string): void {
	const i = warpIndex(list, id);
	if (i !== -1) list.splice(i, 1);
}

function moveWarpInList(list: WarpList, id: string, dir: -1 | 1): void {
	const i = warpIndex(list, id);
	const j = i + dir;
	if (i === -1 || j < 0 || j >= list.length) return;
	const [item] = list.splice(i, 1);
	list.splice(j, 0, item);
}

// ---------------------------------------------------------------------------
// The store
// ---------------------------------------------------------------------------

export class EditorStore {
	/** The full document: 16 waves. Deeply reactive. */
	waves: WaveConfig[] = $state(createDefaultWaves());
	/**
	 * Revision counter: incremented on every mutation so that external
	 * consumers (e.g. the 3D view's $effect in +page.svelte) can react to
	 * changes without having to read every nested field manually.
	 */
	revision = $state(0);

	/** Bump the revision (call at the end of every mutating method). */
	private bump(): void {
		this.revision += 1;
	}

	// ---- document -----------------------------------------------------------

	/** Replace the whole document with a freshly generated default one. */
	reset(): void {
		this.waves = createDefaultWaves();
		this.bump();
	}

	/** Randomize every wave (sources, combine, modifiers, warps). */
	randomize(): void {
		this.waves = createRandomWaves();
		this.bump();
	}

	/**
	 * Bulk-replace the whole document with a saved seed (16 WaveConfigs in
	 * slot order) — the Seeds panel's one-click load from the local DB.
	 * The document is ALWAYS exactly 16 waves (the wire format's fixed
	 * slot count), so anything else is a corrupt record and is rejected.
	 */
	setWaves(waves: WaveConfig[]): void {
		if (!Array.isArray(waves) || waves.length !== 16) return;
		this.waves = waves;
		this.bump();
	}

	// ---- wave-level ---------------------------------------------------------

	setWaveName(waveIndex: number, name: string): void {
		const w = this.waves[waveIndex];
		if (w) {
			w.name = name;
			this.bump();
		}
	}

	// ---- source-level -------------------------------------------------------
	// Stage 2: the model is PACKED variable 1..8 (no disabled slots).
	// "Enable/disable" became append/splice: the cards ARE the voices.

	/** Append a new voice (no-op at MAX_SOURCES_PER_WAVE). Returns the new index. */
	addSource(waveIndex: number, type: SourceType = 'Sine'): number {
		const w = this.waves[waveIndex];
		if (!w || w.sources.length >= MAX_SOURCES_PER_WAVE) return -1;
		w.sources.push(newSource(type, true));
		w.perSourceWarp.push([] as WarpList);
		this.bump();
		return w.sources.length - 1;
	}

	/** Remove a voice (no-op for the last one — a wave needs ≥1 source). */
	removeSource(waveIndex: number, srcIndex: number): void {
		const w = this.waves[waveIndex];
		if (!w || w.sources.length <= 1 || srcIndex < 0 || srcIndex >= w.sources.length) return;
		w.sources.splice(srcIndex, 1);
		w.perSourceWarp.splice(srcIndex, 1);
		this.bump();
	}

	/**
	 * Legacy toggle: unchecking a voice REMOVES it (packed model); checking
	 * is a no-op (a removed card is gone — re-add via addSource). Kept so
	 * older call sites keep working.
	 */
	setSourceEnabled(waveIndex: number, srcIndex: number, enabled: boolean): void {
		if (!enabled) {
			this.removeSource(waveIndex, srcIndex);
		}
	}

	setSourceType(waveIndex: number, srcIndex: number, type: SourceType): void {
		const s = this.waves[waveIndex]?.sources[srcIndex];
		if (s) {
			s.type = type;
			// Wire v4: a Teeth source carries the 8-peak bank — (re)create it
			// on the way in (all peaks OFF) so the card editor has a bank to
			// edit. Switching back to a classic type leaves the array in
			// place (render-inert; the encoder skips non-Teeth sources).
			if (type === 'Teeth' && !s.teeth) s.teeth = defaultTeeth();
			this.bump();
		}
	}

	setSourceParam(
		waveIndex: number,
		srcIndex: number,
		key: 'harmonic' | 'phase' | 'gain' | 'bias',
		value: number
	): void {
		const s = this.waves[waveIndex]?.sources[srcIndex];
		if (s) {
			s[key] = value;
			this.bump();
		}
	}

	/** Wire v4 (REPORT §25): mutate one field of a Teeth source's peak bank. */
	setTeethPeak(
		waveIndex: number,
		srcIndex: number,
		peak: number,
		field: 'pos' | 'width' | 'amp',
		value: number
	): void {
		const s = this.waves[waveIndex]?.sources[srcIndex];
		if (s?.teeth && peak >= 0 && peak < s.teeth.length) {
			s.teeth[peak][field] = value;
			this.bump();
		}
	}

	// ---- combine / modifiers ------------------------------------------------

	setCombine(waveIndex: number, mode: CombineMode): void {
		const w = this.waves[waveIndex];
		if (w) {
			w.combine = mode;
			this.bump();
		}
	}

	setModifier(waveIndex: number, key: keyof CombineModifiers, value: boolean): void {
		const w = this.waves[waveIndex];
		if (w) {
			w.modifiers[key] = value;
			this.bump();
		}
	}

	// ---- warp stacks --------------------------------------------------------
	// target: 'output' -> outputWarp;  'source' + srcIndex -> perSourceWarp[srcIndex]

	warpList(waveIndex: number, target: 'output' | 'source', srcIndex = 0): WarpList {
		const w = this.waves[waveIndex];
		if (!w) return [] as WarpList;
		return target === 'output' ? w.outputWarp : w.perSourceWarp[srcIndex];
	}

	addWarp(waveIndex: number, target: 'output' | 'source', type: WarpType, srcIndex = 0): WarpItem {
		const list = this.warpList(waveIndex, target, srcIndex);
		const item = newWarp(type);
		addToWarpList(list, item);
		this.bump();
		return item;
	}

	removeWarp(waveIndex: number, target: 'output' | 'source', id: string, srcIndex = 0): void {
		const list = this.warpList(waveIndex, target, srcIndex);
		removeWarpFromList(list, id);
		this.bump();
	}

	/**
	 * Change a warp's type in place. The item keeps its `id`, `enabled` flag and
	 * stack position; its `params` are reset to the defaults of the new type
	 * (parameters differ between warp types, so old values are dropped).
	 */
	setWarpType(waveIndex: number, target: 'output' | 'source', id: string, type: WarpType, srcIndex = 0): void {
		const list = this.warpList(waveIndex, target, srcIndex);
		const w = list.find((x) => x.id === id);
		if (w) {
			w.type = type;
			w.params = defaultWarpParams(type);
			this.bump();
		}
	}

	setWarpEnabled(waveIndex: number, target: 'output' | 'source', id: string, enabled: boolean, srcIndex = 0): void {
		const list = this.warpList(waveIndex, target, srcIndex);
		const w = list.find((x) => x.id === id);
		if (w) {
			w.enabled = enabled;
			this.bump();
		}
	}

	setWarpParam(
		waveIndex: number,
		target: 'output' | 'source',
		id: string,
		key: string,
		value: number | string,
		srcIndex = 0
	): void {
		const list = this.warpList(waveIndex, target, srcIndex);
		const w = list.find((x) => x.id === id);
		if (w) {
			w.params[key] = value;
			this.bump();
		}
	}

	/** Replace a warp item's params (shallow-merged). */
	setWarpParams(
		waveIndex: number,
		target: 'output' | 'source',
		id: string,
		params: WarpParams,
		srcIndex = 0
	): void {
		const list = this.warpList(waveIndex, target, srcIndex);
		const w = list.find((x) => x.id === id);
		if (w) {
			w.params = { ...w.params, ...params };
			this.bump();
		}
	}

	/** Reorder a warp within its stack (dir = -1 up, +1 down). */
	moveWarp(
		waveIndex: number,
		target: 'output' | 'source',
		id: string,
		dir: -1 | 1,
		srcIndex = 0
	): void {
		const list = this.warpList(waveIndex, target, srcIndex);
		moveWarpInList(list, id, dir);
		this.bump();
	}
}

/** The shared singleton the /editor route (and UI) consumes. */
export const editor = new EditorStore();

// ---------------------------------------------------------------------------
// Send the document to the WASM OSC (debounced)
// ---------------------------------------------------------------------------

import { compressWteDoc } from './wte_compress';
import { audioReady } from '../audio/glue-bridge';

let _sendTimer: ReturnType<typeof setTimeout> | null = null;
let _sendPending = false;

/**
 * Schedule a send of the current editor document to the WASM OSC.
 * Debounced: at most one setWteDocument call per 100 ms. The actual
 * 16x256 table regeneration happens at K-rate in blockPrepass (audio
 * thread), so the main thread only does the (cheap) serialization +
 * one embind call.
 */
export function scheduleSendToUnit(): void {
  if (_sendPending) return;
  _sendPending = true;
  if (_sendTimer) clearTimeout(_sendTimer);
  _sendTimer = setTimeout(async () => {
    _sendPending = false;
    _sendTimer = null;
    try {
      const { Module, HEAPU8, wasmExports } = await audioReady as any;
      // Raw wasm export route (NOT embind): copy the compressed packet into
      // emscripten linear memory and call setWteDocumentImpl(ptr, len)
      // directly. embind's std::vector<uint8_t> by-value converter is dropped
      // at finalize on this toolchain (see wasm.cc), so the embind binding
      // would silently never resolve; the raw export + HEAPU8 path is the
      // supported channel (bytes land in shared memory, SHARED_MEMORY=1, the
      // worklet sees them on its next block).
      const fn = wasmExports?.setWteDocumentImpl;
      const malloc = wasmExports?.malloc;
      const free = wasmExports?.free;
      if (typeof fn !== 'function' || typeof malloc !== 'function' || !HEAPU8) {
        console.warn('[wte] wasm exports setWteDocumentImpl/malloc/HEAPU8 missing — packet not sent');
        return;
      }
      const packet = compressWteDoc(editor.waves);
      // Allocate in the wasm heap (returns a byte offset), not in JS-heap:
      // the pointer must index into the wasm linear memory that setWteDocumentImpl
      // reads. The raw exports malloc/free come from the wasm module (exposed
      // via the EM_ASM bridge as wasmExports), NOT from Module._malloc (which
      // is absent on this embind build).
      const ptr = malloc(packet.length);
      try {
        HEAPU8.set(packet, ptr);
        fn(ptr, packet.length);
      } finally {
        // Free the staging buffer: the decoder is synchronous (it copies into
        // a static WTEDoc before returning), so the bytes are no longer needed.
        if (typeof free === 'function') free(ptr);
      }
    } catch (e) {
      console.warn('[wte] setWteDocument failed:', e);
    }
  }, 100);
}

/**
 * Call this from the UI whenever the editor document changes (e.g. in a
 * $effect watching editor.revision). It debounces and sends the whole
 * document in one shot.
 */
export function onDocChange(): void {
  scheduleSendToUnit();
}

// ---------------------------------------------------------------------------
// Randomization (for `randomize()`)
// ---------------------------------------------------------------------------

function pick<T>(arr: readonly T[]): T {
	return arr[Math.floor(Math.random() * arr.length)];
}

function createRandomWaves(): WaveConfig[] {
	return Array.from({ length: WAVE_COUNT }, (_, i) => {
		const nSrc = 1 + Math.floor(Math.random() * MAX_SOURCES_PER_WAVE); // 1..8
		const sources = Array.from({ length: nSrc }, () => {
			const s = newSource(
				pick(['Sine', 'Saw', 'Triangle', 'Square', 'Sine²', 'Parabola']),
				true
			);
			s.harmonic = 1 + Math.floor(Math.random() * 8);
			return s;
		});
		const outputWarp =
			Math.random() < 0.7
				? [newWarp(pick(['Wavefold', 'Waveshape', 'Bitcrush', 'Ring Mod']))]
				: ([] as WarpItem[]);
		return {
			name: `Wave ${i + 1}`,
			sources,
			combine: pick(['Sum', 'Sum', 'Multiply', 'AM', 'Max', 'Min', 'Wrap']),
			modifiers: { invert: Math.random() < 0.25, mirror: Math.random() < 0.25 },
			perSourceWarp: sources.map(() => [] as WarpList),
			outputWarp,
		};
	});
}

// Re-exported for the UI to key new items if it builds them locally.
export { newWarpId };