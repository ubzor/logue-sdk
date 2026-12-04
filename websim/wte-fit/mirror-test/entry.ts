// Bundle entry for the mirror test (esbuild -> CJS -> node).
// Re-exports the golden JS render + catalogs + the GUL fixture.
export { renderWave } from '../../app/src/lib/wavetable/render';
export {
	SOURCE_TYPES,
	WARP_TYPES,
	WAVESHAPE_MODES,
	CZ_WINDOWS,
	COMBINE_MODES,
	WARP_META,
	newSource,
	TEETH_PEAKS,
	TEETH_SIG_GRID,
	TEETH_SIG_DEFAULT,
	teethWidthIdx,
} from '../../app/src/lib/editor/types';
export type {
	SourceType,
	CombineMode,
	WaveConfig,
	SourceConfig,
	WarpItem,
	WarpList,
} from '../../app/src/lib/editor/types';
export {
	createDefaultWave,
	createDefaultWaves,
} from './gul-fixture';
