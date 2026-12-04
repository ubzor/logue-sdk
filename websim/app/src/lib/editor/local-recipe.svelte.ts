// ============================================================================
// Wave Table Editor — LOCAL recipe store (Svelte 5 runes).
//
// A LocalRecipeStore is a drop-in mirror of EditorStore for exactly ONE
// recipe (one wave). It exists for the "Import Wave" tab: the Rust fitter
// (the native Rust fit sidecar, wtefit-server over HTTP) turns an uploaded .wav into a WaveConfig
// recipe, and that recipe is edited in a SourceEdit bound to THIS store —
// not the global `editor`. Nothing in this store ever touches the engine's
// 16x256 wavetable (no compressWteDoc / setWteDocument path): it is pure
// tab-local preview state.
//
// The mutation API is 1:1 with EditorStore (same signatures, same in-place
// `this.waves[waveIndex]` mutations, same revision bump per change), so the
// editor components (SourceEdit / CombineEdit / WarpStack) accept any
// `RecipeStoreApi` via their `store` prop.
// ============================================================================

import {
	MAX_SOURCES_PER_WAVE,
	newSource,
	defaultTeeth,
	newWarp,
	defaultWarpParams,
	packWave,
	type WaveConfig,
	type SourceType,
	type CombineMode,
	type CombineModifiers,
	type WarpList,
	type WarpItem,
	type WarpType,
	type WarpParams,
} from './types';
import type { EditorStore } from './store.svelte';

// ---------------------------------------------------------------------------
// Warp-list helpers (operate on a WarpList in place; safe under $state) —
// same bodies as store.svelte.ts (which keeps its copies module-private).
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

export class LocalRecipeStore {
	/** This store holds exactly one recipe (waves.length === 1 after setWave). */
	waves: WaveConfig[] = $state([]);
	/** Revision counter: bumped on every mutation (same contract as EditorStore). */
	revision = $state(0);

	/** Bump the revision (call at the end of every mutating method). */
	private bump(): void {
		this.revision += 1;
	}

	// ---- document -----------------------------------------------------------

	/** Install ONE recipe as the whole document (replaces the waves array).
	 *  Packed-normalized (legacy disabled tails stripped) before install. */
	setWave(cfg: WaveConfig): void {
		this.waves = [packWave(cfg)];
		this.revision += 1;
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
	// Stage 2: packed variable 1..8 (no disabled slots) — same API as
	// EditorStore (append/splice; `enabled=false` = remove).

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

	/** Legacy toggle: unchecking REMOVES the voice (packed model). */
	setSourceEnabled(waveIndex: number, srcIndex: number, enabled: boolean): void {
		if (!enabled) {
			this.removeSource(waveIndex, srcIndex);
		}
	}

	setSourceType(waveIndex: number, srcIndex: number, type: SourceType): void {
		const s = this.waves[waveIndex]?.sources[srcIndex];
		if (s) {
			s.type = type;
			// Wire v4: (re)create the 8-peak bank on the way in (all OFF).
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

/**
 * The shared API surface the editor components (SourceEdit / CombineEdit /
 * WarpStack) rely on. Both the global `editor` (EditorStore) and a
 * LocalRecipeStore satisfy it structurally — same `waves`/`revision` fields
 * and same method signatures — so a component can be pointed at either by
 * its `store` prop without any other change.
 */
export type RecipeStoreApi = Pick<
	EditorStore,
	| 'waves'
	| 'revision'
	| 'setWaveName'
	| 'setSourceEnabled'
	| 'setSourceType'
	| 'setSourceParam'
	| 'setCombine'
	| 'setModifier'
	| 'warpList'
	| 'addWarp'
	| 'removeWarp'
	| 'setWarpType'
	| 'setWarpEnabled'
	| 'setWarpParam'
	| 'setWarpParams'
	| 'moveWarp'
>;
