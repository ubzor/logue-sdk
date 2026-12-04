// ============================================================================
// wte-wire.test.ts — WTE wire-compressor test (src/lib/editor/wte_compress.ts)
// against the PRODUCTION C++ decoder (osc_wte_wire.h `wte_wire_decode` +
// osc_wte_render.h `render_wave`) via the wte_harness binary
// (platform/nts-1_mkii/drone-chain/wte_harness).
//
// Run (from websim/app):
//   ./node_modules/.bin/esbuild test/wte-wire.run.ts --bundle --platform=node \
//       --format=esm --outfile=/tmp/opencode/wte-wire.test.mjs
//   node /tmp/opencode/wte-wire.test.mjs                 # full suite
//   node /tmp/opencode/wte-wire.test.mjs --gen-fixture   # print the current
//                                                         # GUL packet hex
// (wte-wire.test.ts is a plain module — importable by diagnostic scripts —
// wte-wire.run.ts is the entry that triggers the suite.)
//
// Sections
//   A. FIXTURE INVARIANT — compressWteDoc(default GUL) must be byte-identical
//      to the capture in GUL_FIXTURE_HEX below (re-captured 2026-12-03 after
//      the source-type fix; see the comment above the constant). The GUL doc
//      has no warps and modifiers {invert:false, mirror:false}; ANY further
//      encoder change must move a byte here (that is the point of the
//      invariant).
//   B. ROUND-TRIP — compress -> .wte file -> `wte_harness --packet` (the real
//      device decoder + renderer) -> frame 0 float[256]. The JS side feeds
//      renderWave() with the DEQUANTIZED config, i.e. the exact values the C++
//      decoder produces for the packet (8-bit source quant, 12-bit warp-param
//      quant, enum index -> [lo,hi) float -> (uint8_t)(p+0.5) -> enum string,
//      default-omission back to catalog defaults). If the encoder dropped or
//      misplaced ANY in-scope field, the C++ render would diverge from the JS
//      render (the dequant mirror follows the C++ SPEC, not the encoder's
//      code path). Tolerance 5e-4 (f32 / sine-LUT / fast-math).
//      - B.1  full config: 4 sources, combine AM, invert+mirror, per-source
//             warps (Wavefold, Waveshape enum 'Atan', Additive Shape, a
//             DISABLED warp), output Ring Mod + Bitcrush
//      - B.1a same config with wire-safe warp SHAPES (source-0: Formant
//             instead of Wavefold; source-1: Waveshape 'Cubic' instead of
//             'Atan' — both exact in the C++ renderer) — the HARD wire gate
//             for every in-scope field. Needed because the C++ renderer has
//             known discrepancies (Wavefold missing-abs bug at
//             osc_wte_render.h:260; fastatanf fit that is not an atan
//             approximation; coarse fasterpowf/fastertanh2f) — see the
//             diagnostics. B.1 passes if C++ is fixed, or if B.1a passes
//             (discrepancy attributed to the C++ renderer, not the wire).
//      - B.4  sensitivity control: the SAME (wire-safe) config UNQUANTIZED
//             through renderWave must differ from C++ MORE than the quantized
//             one (proof the comparison actually sees the wire quantization)
//      - B.5  combine 'Sum' / 'Multiply' variants + a short 1-source doc with
//             one output warp
//      - B.6  edge: perSourceWarp with 8 items -> console.warn + only the
//             first 7 encoded; the decoded render matches the 7-warp config
//      - B.7  MANDATORY non-Sine round-trip: Triangle h1 + Saw h0.5 +
//             Sharkfin h0.25 (fractional) + per-source Bend + output
//             Exponent — exercises the 5-bit source-TYPE wire path (the
//             pre-fix warpTypeIdx bug decoded all of these as Sine)
//   B.12 WIRE v5 BYTE-IDENTITY (2026-12-04, REPORT §27) — the v5 entropy-
//      coding paths (document Huffman tables, sparse masks, Δ-coded values,
//      hybrid outer deflate) are validated at the strongest level: TS
//      encode -> C++ DECODE -> C++ re-ENCODE (`wte_harness --reencode`) must
//      produce a BYTE-IDENTICAL compact stream. Any field the decoder loses
//      changes the re-encode. (The v4 round-trip above keeps the render gate.)
//
// NOTE on source shapes: the encoder writes the 5-bit source `type` via
// sourceTypeIdx() (the SOURCE_TYPES catalog order == the C++ decoder's type
// switch). An earlier revision reused the WARP name table (warpTypeIdx) here,
// which decoded every non-matching source as 0 = Sine; that bug is FIXED —
// the fix changed the GUL fixture bytes, so GUL_FIXTURE_HEX was re-captured
// (see the comment above the constant). The dequant config below therefore
// uses the REAL source type (what the C++ decoder now receives), so the
// comparison exercises the source shapes for real too. Everything else
// (h/p/g/b quant, combine, invert, mirror, per-source + output warps, masks,
// enums, counts) is exercised for real.
// ============================================================================

import { execFileSync } from 'node:child_process';
import { writeFileSync, mkdirSync, existsSync } from 'node:fs';
import { dirname, join } from 'node:path';

import { compressWteDoc } from '../src/lib/editor/wte_compress';
import { renderWave } from '../src/lib/wavetable/render';
import {
	WARP_META,
	WAVESHAPE_MODES,
	CZ_WINDOWS,
	TEETH_SIG_GRID,
	teethWidthIdx,
	type WaveConfig,
	type SourceConfig,
	type SourceType,
	type TeethPeak,
	type WarpItem,
	type WarpParams,
	type WarpType,
	type CombineMode,
	type WaveshapeMode,
	type CzWindow,
} from '../src/lib/editor/types';
import { gulWaves } from './wte-gul';

// ---------------------------------------------------------------------------
// Paths / harness
// ---------------------------------------------------------------------------

// Locate the repo root: walk up from cwd (the run instructions start from
// websim/app), so the test works whether node runs it unbundled or via an
// esbuild bundle located anywhere.
function findRepoRoot(): string {
	let d = process.cwd();
	for (let i = 0; i < 12; i++) {
		if (existsSync(join(d, 'platform', 'nts-1_mkii', 'drone-chain', 'wte_harness', 'wte_harness'))) {
			return d;
		}
		const parent = dirname(d);
		if (parent === d) break;
		d = parent;
	}
	return '/var/www/logue-sdk'; // this test belongs to that checkout
}

const REPO_ROOT = findRepoRoot();
const HARNESS_BIN = join(REPO_ROOT, 'platform/nts-1_mkii/drone-chain/wte_harness/wte_harness');
const SCRATCH = process.env.WTE_TEST_SCRATCH || '/tmp/opencode/wte-test';

const WAVE_COUNT = 16;
const POINTS = 256;
const FLOAT_TOL = 5e-4; // f32 + sine-LUT (~7.5e-5) + fast-math (~1e-4)

// ---------------------------------------------------------------------------
// A. Fixture (captured with the PRE-fix encoder on the default GUL doc)
// ---------------------------------------------------------------------------

// GUL_FIXTURE_HEX — hex of compressWteDoc(gulWaves()) captured 2026-12-03
// with `node wte-wire.test.mjs --gen-fixture` on the SOURCE-TYPE-FIXED
// encoder (sourceTypeIdx, wte_compress.ts).
//
// INTENTIONAL BREAK vs the earlier capture: the old encoder wrote the 5-bit
// source type via warpTypeIdx(), so every non-Sine GUL source (Triangle,
// Bell, FM Sine, Parabola, Half Sine, Pulse, Organ, Sine², Ring Sine,
// Stairs, Trapezoid, S-Curve, Sync Saw, Two Bumps, Pinch — 15 of the 16
// waves) was scrambled to type 0 (Sine) on the wire. The fix restores the
// real type bits, which changes the compact stream (and hence the deflate
// output + crc): old compact 134 B -> new 326 B.
//   before (old warpTypeIdx encoder): 57540101010a179a0c1e0175cca10ec1511886f1e7fb1c...
//   after  (sourceTypeIdx encoder):   57540101015e1600e01e015dccb14e02411485e1ff5e...
// (first 48 hex chars of each; full old constant was 296 hex chars = 148
// bytes, new is 428 hex chars = 214 bytes).
//
// RE-CAPTURED again for wire v3 (8 source slots, 2026-12-03): the per-slot
// 1-bit enabled flag is replaced by one 4-bit packed source count per wave
// (16 waves x +3 bits = 6 bits -> a few extra deflate bytes after the header
// bytes move). The GUL doc itself is unchanged (4-voice frames = 4 enabled +
// 4 disabled slots): 214 bytes -> 230 bytes.
//
// RE-CAPTURED again for wire v4 (Teeth source, 2026-12-04): ONLY the two
// magic/version header bytes moved (57 54 03 03 -> 57 54 04 04). The compact
// stream, CRC and deflate body are byte-identical to the v3 capture —
// verified programmatically: GUL has no Teeth sources, so the wave bits are
// unchanged (classic shapes carry NO extra bits in v4). Still 230 bytes.
//
// RE-CAPTURED again for wire v5 (entropy coding, REPORT §27, 2026-12-04):
// magic 57 54 05 05. The v5 coded stream (Huffman tables + sparse masks +
// Δ-coded values) is 290 B; the encoder's hybrid picks the smaller of raw
// coded vs outer-deflate — for GUL (no warps: zero heavy) deflate wins
// (229 B, beating v4's 230 B by 1 B).
const GUL_FIXTURE_HEX =
	'5754050501b40254ae22013dcc214b435118c6f1fffbb2cb39b2721405d3f52003b5c84d2' +
	'6c31b0c0b860beec6c1101d0b0b0b7e8013058ba8c160985fc27c3fc23ec20d46111906a3' +
	'ec327dda2ffc9f6dc657d79501196595f1b7dd202798c99407984011f58579d209053ed149' +
	'499fe52bf18492d702a770f04a36c3734707294974c135263d94a35a1267edef3153634c69' +
	'bc43ae74e704c9f168034de40d612bbafeca4272330217287aafb76884cf40056963a1fdd6' +
	'1f81e1ca052336c1fd98dca0f44c60007b8a8f04b924200d2cfff3f336ff5ee70163079c90' +
	'2df03c7258b30fbf';

// ---------------------------------------------------------------------------
// C++ decoder-spec mirror (quant formulas identical to osc_wte_wire.h)
// ---------------------------------------------------------------------------

// Catalog order — index == C++ WTE_WARP_* id (== WARP_TYPES in types.ts).
const WARP_TYPE_ORDER = [
	'Wavefold', 'Hard Sync', 'FM', 'Waveshape', 'Bitcrush', 'Exponent',
	'CZ Reso', 'Bend', 'PWM', 'Asym', 'Formant', 'Spectral Tilt', 'Ring Mod',
	'Additive Shape', 'Additive Hi',
] as const;



function q8Harmonic(v: number): number { return Math.round(Math.max(0, Math.min(16, v)) * (255 / 16)); }
function dq8Harmonic(q: number): number { return q * (16 / 255); }
function q8Phase(v: number): number { return Math.round(Math.max(0, Math.min(1, v)) * 255); }
function dq8Phase(q: number): number { return q / 255; }
function q8Gain(v: number): number { return Math.round(Math.max(0, Math.min(2, v)) * (255 / 2)); }
function dq8Gain(q: number): number { return q * (2 / 255); }
function q8Bias(v: number): number { return Math.round(Math.max(-1, Math.min(1, v)) * (255 / 2) + 127.5); }
function dq8Bias(q: number): number { return (q - 127.5) * (2 / 255); }

function q12(v: number, lo: number, hi: number): number {
	let t = hi > lo ? (v - lo) / (hi - lo) : 0;
	t = Math.max(0, Math.min(1, t));
	return Math.round(t * 4095);
}
function dq12(q: number, lo: number, hi: number): number { return lo + (q / 4095) * (hi - lo); }

// Per-param [lo,hi) — mirror of wteParamRange (wte_compress.ts) and
// wte_param_range (osc_wte_wire.h). `key` = param index in the catalog.
function wteParamRange(type: string, key: number): [number, number] {
	switch (type) {
		case 'Wavefold':      return key === 0 ? [0, 4] : [-1, 1];
		case 'Hard Sync':     return [0, 4];
		case 'FM':            return key === 0 ? [0, 8] : [0, 4];
		case 'Waveshape':     return [0, 4];
		case 'Bitcrush':      return key === 0 ? [1, 16] : [0, 1];
		case 'Exponent':      return [0.1, 8];
		case 'CZ Reso':       return key === 0 ? [0, 1] : [0, 2];
		case 'Bend':          return [-1, 1];
		case 'PWM':           return [0, 1];
		case 'Asym':          return [-1, 1];
		case 'Formant':       return [-1, 1];
		case 'Spectral Tilt': return key === 0 ? [0, 2] : [0, 1];
		case 'Ring Mod':      return key === 0 ? [0, 8] : [0, 1];
		case 'Additive Shape':return key < 8 ? [-1, 1] : [0, 1];
		case 'Additive Hi':   return key < 8 ? [-1, 1] : [0, 1];
		case 'Additive Ultra':return key < 15 ? [-1, 1] : [0, 1];
		default:              return [0, 1];
	}
}

// The wire float for one param slot (catalog order) — the SPEC mapping:
//   'number' -> the number (missing -> catalog def)
//   'mode'   -> index in WAVESHAPE_MODES (0..3), carried in [0,4)
//   'window' -> index in CZ_WINDOWS (0..2), carried in [0,2)
function wireParamValue(
	type: string,
	spec: { key: string; kind: string; def: number | string },
	params: WarpParams,
): number | null {
	const v = params ? params[spec.key] : undefined;
	if (spec.kind === 'mode') {
		const s = (typeof v === 'string' ? v : spec.def) as WaveshapeMode;
		const i = WAVESHAPE_MODES.indexOf(s);
		return i >= 0 ? i : 0;
	}
	if (spec.kind === 'window') {
		const s = (typeof v === 'string' ? v : spec.def) as CzWindow;
		const i = CZ_WINDOWS.indexOf(s);
		return i >= 0 ? i : 0;
	}
	return typeof v === 'number' ? v : (spec.def as number);
}

// Rebuild one warp with the values the C++ decoder would hold after decoding
// the packet: non-default params -> q12 dequant; default params -> the C++
// catalog default; enums -> the string the C++ renderer selects
// ((uint8_t)(p + 0.5f)).
function dequantWarp(w: WarpItem): WarpItem {
	const meta = WARP_META[w.type as WarpType];
	const params: WarpParams = { ...w.params };
	const spec = meta ? meta.params : [];
	for (let i = 0; i < spec.length; i++) {
		const s = spec[i];
		const [lo, hi] = wteParamRange(w.type, i);
		const value = wireParamValue(w.type, s, w.params) as number;
		const defValue = wireParamValue(w.type, s, {}) as number;
		const qv = q12(value, lo, hi);
		const qd = q12(defValue, lo, hi);
		const dq = qv !== qd ? dq12(qv, lo, hi) : defValue;
		if (s.kind === 'mode') {
			// C++ apply_warp: mode = (uint8_t)(p + 0.5f)
			const idx = Math.floor(dq + 0.5);
			params[s.key] = idx >= 0 && idx < WAVESHAPE_MODES.length ? WAVESHAPE_MODES[idx] : 'Tahn';
		} else if (s.kind === 'window') {
			const idx = Math.floor(dq + 0.5);
			params[s.key] = idx >= 0 && idx < CZ_WINDOWS.length ? CZ_WINDOWS[idx] : 'Saw';
		} else {
			params[s.key] = dq;
		}
	}
	return { id: w.id, type: w.type, enabled: w.enabled, params };
}

// Rebuild the wave with the values the C++ decoder would hold after decoding
// the packet (the JS-side half of the round-trip).
function dequantWave(wave: WaveConfig): WaveConfig {
	const sources: SourceConfig[] = wave.sources.map((s) => {
		const d: SourceConfig = {
			...s,
			// The encoder writes sourceTypeIdx(s.type) — the REAL type — so the
			// C++ decoder receives it unchanged; the dequant config uses it as-is.
			type: s.type,
			harmonic: dq8Harmonic(q8Harmonic(s.harmonic)),
			phase: dq8Phase(q8Phase(s.phase)),
			gain: dq8Gain(q8Gain(s.gain)),
			bias: dq8Bias(q8Bias(s.bias)),
		};
		// Wire v4 (REPORT §25): the teeth peak bank, decoded per the C++
		// spec — pos: q8 phase; width: 3-bit index into TEETH_SIG_GRID;
		// amp: q12 [-1,1] WITH default-omission (q == q(0) decodes to the
		// EXACT default 0.0 = peak OFF, not dequant(2048) = +4.9e-4).
		if (s.type === 'Teeth' && Array.isArray(s.teeth)) {
			const qAmp0 = q12(0, -1, 1);
			d.teeth = s.teeth.map((pk) => ({
				pos: dq8Phase(q8Phase(pk.pos)),
				width: TEETH_SIG_GRID[teethWidthIdx(pk.width)],
				amp: q12(pk.amp, -1, 1) === qAmp0 ? 0 : dq12(q12(pk.amp, -1, 1), -1, 1),
			}));
		}
		return d;
	});
	// psr_count is 3 bits: the encoder clamps per-source stacks to 7.
	const perSourceWarp = wave.perSourceWarp.map((list) =>
		list.slice(0, 7).map(dequantWarp),
	);
	const outputWarp = wave.outputWarp.slice(0, 8).map(dequantWarp);
	return {
		...wave,
		sources,
		perSourceWarp,
		outputWarp,
	};
}

// ---------------------------------------------------------------------------
// Harness plumbing
// ---------------------------------------------------------------------------

function makeDoc(wave0: WaveConfig): WaveConfig[] {
	const empty = (): WaveConfig => ({
		name: 'empty',
		sources: [0, 1, 2, 3].map(() => ({
			enabled: false, type: 'Sine' as const, harmonic: 1, phase: 0, gain: 1, bias: 0,
		})),
		combine: 'Sum' as CombineMode,
		modifiers: { invert: false, mirror: false },
		perSourceWarp: [[], [], [], []],
		outputWarp: [],
	});
	return [wave0, ...Array.from({ length: WAVE_COUNT - 1 }, empty)];
}

function runHarness(wtePath: string): number[] {
	const out = execFileSync(HARNESS_BIN, ['--packet', wtePath], {
		maxBuffer: 4 * 1024 * 1024,
	});
	const lines = out.toString('utf8').split('\n').filter((l) => l.trim());
	if (lines.length < 2) {
		throw new Error(`harness produced ${lines.length} lines, want 2:\n${out}`);
	}
	const frow: number[] = JSON.parse(lines[1]).float;
	if (frow.length !== POINTS) throw new Error(`harness float row length ${frow.length} != ${POINTS}`);
	return frow;
}

function maxDelta(a: number[], b: number[]): number {
	let m = 0;
	for (let i = 0; i < a.length; i++) m = Math.max(m, Math.abs(a[i] - b[i]));
	return m;
}

export { dequantWave, compressAndDecode, maxDelta, makeFullConfig, makeShortConfig, makeEdge8WarpConfig, makeEightVoiceConfig, makeFiveVoiceConfig, FLOAT_TOL, POINTS };

function compressAndDecode(name: string, wave0: WaveConfig): {
	cpp: number[]; js: number[]; warnings: string[];
} {
	mkdirSync(SCRATCH, { recursive: true });
	const warnings: string[] = [];
	const origWarn = console.warn;
	let packet: Uint8Array;
	try {
		console.warn = (...a: unknown[]) => { warnings.push(a.join(' ')); };
		packet = compressWteDoc(makeDoc(wave0));
	} finally {
		console.warn = origWarn;
	}
	const wtePath = join(SCRATCH, `${name}.wte`);
	writeFileSync(wtePath, Buffer.from(packet));
	const cpp = runHarness(wtePath);
	const js = renderWave(dequantWave(wave0), POINTS, 0);
	return { cpp, js, warnings };
}

// ---------------------------------------------------------------------------
// Test configs
// ---------------------------------------------------------------------------

// B.1 — uses EVERYTHING in scope: 4 enabled sources (distinct shapes; h
// 0.25/0.5/2.5/3; phase 0/0.25/0.5/0.75), combine AM (not Sum), invert+mirror,
// per-source warps: Wavefold (Gain 2.5, Bias -0.75 — both non-default),
// Waveshape (Mode 'Atan' — enum->index! — + Drive 3.0), Additive Shape
// ('3'=0.5, '7'=-0.25, Mix=1.0), one DISABLED warp (mask 0); output: Ring Mod
// (Freq 4.0, Depth 0.5) + Bitcrush (Bits 6).
//
// `wireSafe` selects the warp shapes used on source 0/1:
//   false — the SPEC'd B.1 config (Wavefold + Waveshape 'Atan');
//   true  — B.1a "wire-safe" config: Formant instead of Wavefold and
//           Waveshape 'Cubic' instead of 'Atan' (both exactly mirrored in the
//           C++ renderer — they never exercise the fast-math paths). Both
//           variants still exercise every wire field: 4 sources with distinct
//           h/p/g/b, enum param (Waveshape Mode -> index), numeric params,
//           masks, invert, mirror, combine, output stack.
function makeFullConfig(combine: CombineMode = 'AM', wireSafe = false): WaveConfig {
	const src0Warp: WarpItem = wireSafe
		? { id: 'ps0', type: 'Formant', enabled: true, params: { Shift: 0.75 } }
		: { id: 'ps0', type: 'Wavefold', enabled: true, params: { Gain: 2.5, Bias: -0.75 } };
	const src1Warp: WarpItem = wireSafe
		? { id: 'ps1', type: 'Waveshape', enabled: true, params: { Mode: 'Cubic', Drive: 3.0 } }
		: { id: 'ps1', type: 'Waveshape', enabled: true, params: { Mode: 'Atan', Drive: 3.0 } };
	return {
		name: 'full',
		sources: [
			{ enabled: true, type: 'Sine',     harmonic: 0.25, phase: 0,    gain: 1.25, bias: 0.10 },
			{ enabled: true, type: 'Triangle', harmonic: 0.5,  phase: 0.25, gain: 0.75, bias: -0.25 },
			{ enabled: true, type: 'Square',   harmonic: 2.5,  phase: 0.5,  gain: 1.5,  bias: 0.00 },
			{ enabled: true, type: 'Saw',      harmonic: 3,    phase: 0.75, gain: 0.5,  bias: 0.375 },
		],
		combine,
		modifiers: { invert: true, mirror: true },
		perSourceWarp: [
			[src0Warp],
			[src1Warp],
			[{ id: 'ps2', type: 'Additive Shape', enabled: true, params: {
				'1': 0, '2': 0, '3': 0.5, '4': 0, '5': 0, '6': 0, '7': -0.25, '8': 0, Mix: 1.0,
			} }],
			[{ id: 'ps3', type: 'Bend', enabled: false, params: { Amount: 0 } }],
		],
		outputWarp: [
			{ id: 'out0', type: 'Ring Mod', enabled: true, params: { Freq: 4.0, Depth: 0.5 } },
			{ id: 'out1', type: 'Bitcrush', enabled: true, params: { Bits: 6, Rate: 1 } },
		],
	};
}

// B.5c — short doc: 1 source, 1 output warp (Sum, no modifiers).
function makeShortConfig(): WaveConfig {
	const wave = makeFullConfig('Sum');
	return {
		...wave,
		sources: [{ enabled: true, type: 'Sine', harmonic: 1.5, phase: 0.25, gain: 1.5, bias: -0.25 }],
		modifiers: { invert: false, mirror: false },
		perSourceWarp: [[], [], [], []],
		outputWarp: [{
			id: 'o1', type: 'Spectral Tilt', enabled: true, params: { Tilt: 0.25, Mix: 0.75 },
		}],
	};
}

// B.7 — MANDATORY non-Sine round-trip (Part 0b): exercises the 5-bit SOURCE
// TYPE path end-to-end. The pre-fix encoder wrote warpTypeIdx() for the
// source type, so every non-Sine shape decoded as 0 (Sine) on the C++ side —
// this config FAILS under that bug by construction (three distinct shapes).
// Triangle h=1, Saw h=0.5, Sharkfin h=0.25 (fractional harmonic) + a Bend
// per-source warp and an Exponent output warp (both exactly mirrored in the
// C++ renderer post-Part-0b; no fast-math residual on these paths).
function makeNonSineConfig(): WaveConfig {
	return {
		name: 'nonsine',
		sources: [
			{ enabled: true, type: 'Triangle', harmonic: 1,    phase: 0,    gain: 1,    bias: 0 },
			{ enabled: true, type: 'Saw',      harmonic: 0.5,  phase: 0.25, gain: 0.75, bias: -0.25 },
			{ enabled: true, type: 'Sharkfin', harmonic: 0.25, phase: 0,    gain: 1,    bias: 0 },
		],
		combine: 'Sum',
		modifiers: { invert: false, mirror: false },
		perSourceWarp: [
			[{ id: 'ns1', type: 'Bend', enabled: true, params: { Amount: 0.5 } }],
			[],
			[],
		],
		outputWarp: [{ id: 'ns2', type: 'Exponent', enabled: true, params: { Power: 2 } }],
	};
}

// B.10 — v3 8-voice round-trip (the new wire maximum). Sources 4..7 live past
// the old 4-slot boundary and exercise every per-source field there (type /
// h / p / g / b + the per-source warp stack). Sum combine + modest gains keep
// the sum below the clip for most of the period; Exponent(Power 2) on the
// output exercises the output stack. Sum is order-insensitive in math, but
// the f32 add order is slot order — so a decoder that mis-counts `sc` or
// mis-assigns a slot is caught by the delta.
function makeEightVoiceConfig(): WaveConfig {
	const types: SourceType[] = [
		'Sine', 'Triangle', 'Saw', 'Square', 'Pulse', 'Half Sine', 'Parabola', 'Ring Sine',
	];
	const h = [0.25, 0.5, 1, 2, 3, 4, 6, 8];
	const g = [0.3, 0.25, 0.25, 0.2, 0.2, 0.2, 0.15, 0.1];
	return {
		name: 'eight',
		sources: types.map((t, i) => ({
			enabled: true, type: t, harmonic: h[i], phase: i * 0.125, gain: g[i], bias: i % 2 ? 0.05 : -0.05,
		})),
		combine: 'Sum',
		modifiers: { invert: false, mirror: false },
		perSourceWarp: [
			[], [], [], [],
			[{ id: 'ps4', type: 'Bend', enabled: true, params: { Amount: 0.5 } }],
			[], [],
			[{ id: 'ps7', type: 'Formant', enabled: true, params: { Shift: 0.25 } }],
		],
		outputWarp: [{ id: 'o0', type: 'Exponent', enabled: true, params: { Power: 2 } }],
	};
}

// B.10b — 5 voices: the count field at an odd middle value (sc=5) with the
// three trailing slots disabled — the C++ decoder must fill them with the
// disabled defaults (and NOT read stray warp bits for them). Output warp is
// Exponent Power 2 (derivative 0 at the zero crossing — Power 0.5 amplifies
// the sine-LUT error ~1/sqrt(v) at shallow crossings into the documented
// LUT-amplified residual class, above FLOAT_TOL by construction).
function makeFiveVoiceConfig(): WaveConfig {
	const e = makeEightVoiceConfig();
	return {
		...e,
		name: 'five',
		sources: e.sources.slice(0, 5).concat(
			[0, 1, 2].map(() => ({ enabled: false, type: 'Sine' as SourceType, harmonic: 1, phase: 0, gain: 1, bias: 0 })),
		),
		perSourceWarp: e.perSourceWarp.slice(0, 5).concat([[], [], []]),
	};
}

// B.8 — Additive Hi (k=9..16) round-trip: non-default amplitudes + Mix, and
// the default-omission path (all amps 0 / Mix 0.5 — the whole 9-bit param
// mask must come back 0), plus the 16-harmonic chain (Additive Shape +
// Additive Hi as the two output warps).
function makeAdditiveHiConfig(): WaveConfig {
	return {
		name: 'addhi',
		sources: [
			{ enabled: true, type: 'Saw', harmonic: 1, phase: 0, gain: 1, bias: 0 },
		],
		combine: 'Sum',
		modifiers: { invert: false, mirror: false },
		perSourceWarp: [[], [], [], []],
		outputWarp: [
			{ id: 'a1', type: 'Additive Shape', enabled: true, params: {
				Mix: 1, '1': 0.5, '2': -0.3, '3': 0.2, '4': -0.1 } },
			{ id: 'a2', type: 'Additive Hi', enabled: true, params: {
				Mix: 0.75, '9': 0.4, '10': -0.25, '11': 0.15, '12': -0.1,
				'13': 0.05, '14': -0.05, '15': 0.02, '16': -0.02 } },
		],
	};
}

// B.8b — Additive Hi at all defaults: every param's q12 equals the catalog
// default's q12, so the encoder must omit ALL 9 (mask = 0) and the C++
// decoder must reconstruct the exact defaults (render = identity warp).
function makeAdditiveHiDefaultConfig(): WaveConfig {
	return {
		name: 'addhi_def',
		sources: [
			{ enabled: true, type: 'Sine', harmonic: 1, phase: 0, gain: 1, bias: 0 },
		],
		combine: 'Sum',
		modifiers: { invert: false, mirror: false },
		perSourceWarp: [[], [], [], []],
		outputWarp: [
			{ id: 'd1', type: 'Additive Hi', enabled: true, params: {} },
		],
	};
}

// B.9 — Additive Ultra (k=17..31) round-trip: the full 32-harmonic chain
// (Additive Shape + Additive Hi + Additive Ultra as the three output warps)
// with non-default amplitudes + Mix — exercises the 16-param warp, the v2
// 16-bit param mask and the type-15 decode path.
function makeAdditiveUltraConfig(): WaveConfig {
	return {
		name: 'addultra',
		sources: [
			{ enabled: true, type: 'Sine', harmonic: 1, phase: 0, gain: 1, bias: 0 },
		],
		combine: 'Sum',
		modifiers: { invert: false, mirror: false },
		perSourceWarp: [[], [], [], []],
		outputWarp: [
			{ id: 'u1', type: 'Additive Shape', enabled: true, params: {
				Mix: 1, '1': 0.5, '2': -0.3, '3': 0.2, '4': -0.1 } },
			{ id: 'u2', type: 'Additive Hi', enabled: true, params: {
				Mix: 1, '9': 0.3, '10': -0.2, '11': 0.15, '12': -0.1 } },
			{ id: 'u3', type: 'Additive Ultra', enabled: true, params: {
				Mix: 0.75, '17': 0.4, '19': -0.25, '21': 0.15, '23': -0.1,
				'25': 0.05, '27': -0.05, '29': 0.02, '31': -0.02 } },
		],
	};
}

// B.9b — Additive Ultra at all defaults: every param's q12 equals the
// catalog default's q12, so the encoder must omit ALL 16 (mask = 0) and the
// C++ decoder must reconstruct the exact defaults (render = identity warp).
function makeAdditiveUltraDefaultConfig(): WaveConfig {
	return {
		name: 'addultra_def',
		sources: [
			{ enabled: true, type: 'Sine', harmonic: 1, phase: 0, gain: 1, bias: 0 },
		],
		combine: 'Sum',
		modifiers: { invert: false, mirror: false },
		perSourceWarp: [[], [], [], []],
		outputWarp: [
			{ id: 'ud1', type: 'Additive Ultra', enabled: true, params: {} },
		],
	};
}

// B.6 — 8 per-source warps on source 0 (the 8th must be truncated with a warn).
// The warp shapes here were chosen when the C++ renderer still had the
// fast-math discrepancies (see the history block below); post-Part-0b they
// are all exact anyway, and the stack deliberately contains no Tahn mode.
function makeEdge8WarpConfig(): WaveConfig {
	const wave = makeShortConfig();
	const stack: WarpItem[] = [
		{ id: 'e1', type: 'PWM', enabled: true, params: { Width: 0.25 } },
		{ id: 'e2', type: 'Hard Sync', enabled: true, params: { Ratio: 2.0 } },
		{ id: 'e3', type: 'FM', enabled: true, params: { Ratio: 2.0, Index: 0.25 } },
		{ id: 'e4', type: 'Waveshape', enabled: true, params: { Mode: 'Cubic', Drive: 2.0 } },
		{ id: 'e5', type: 'Bitcrush', enabled: true, params: { Bits: 4, Rate: 0.5 } },
		{ id: 'e6', type: 'Spectral Tilt', enabled: true, params: { Tilt: 0.75, Mix: 0.5 } },
		{ id: 'e7', type: 'CZ Reso', enabled: true, params: { Reso: 0.25, Window: 'Tri' } },
		{ id: 'e8', type: 'Bend', enabled: true, params: { Amount: 0.5 } }, // <- must NOT reach C++
	];
	wave.perSourceWarp = [stack, [], [], []];
	return wave;
}

// ---------------------------------------------------------------------------
// C++ RENDERER HISTORY (the diagnostics below keep the pre-Part-0b formula
// ports as regression references, informational only — NOT part of the
// pass/fail gate). Before Part 0b the C++ renderer (osc_wte_render.h +
// float_math.h) deviated from the JS golden (render.ts) in several places:
//   1. WTE_WARP_WAVEFOLD was missing the abs: 1 - (2*frac(x) - 1) == 2 -
//      2*frac(x) instead of 1 - |2*frac(x) - 1| (max divergence 1.0).
//   2. fastatanf's rational fit x*(1351 + 54x^2)/(1459 + 8x^2) was not an
//      atan approximation (0.9577 at x=1 vs 0.7854).
//   3. fasterpowf (FastFloat bit-trick) was coarse (err up to ~0.19); the
//      Exponent warp's fast-math error exceeded the 5e-4 gate.
// Part 0b FIXED 1–3 (Wavefold abs restored; fastatanf -> Remez-fitted
// odd-polynomial kernel, max|Δ| ~ 3e-7; wte_powf for the pow paths,
// ~1e-6 relative) and additionally fixed a family of formula ports the
// full 3-way sweep surfaced (Stairs, S-Curve/Smooth Sq, Wave Pkt/Two
// Bumps exp range, FM Sine/PD Sine TAU scaling, Sinc/FM/Bend/Waveshape-Sin
// negative-arg LUT wrap, mulberry32f's missing `61 | t`, the Noise seed
// ToUint32 semantics, Bitcrush/Bit-Crush round-half-toward-+inf, Wrap
// combine floor-frac, Asym dead clamp, Noise seed f64). The only remaining
// documented residual is Waveshape 'Tahn' (fastertanh2f, do-NOT-fix;
// max|Δ| ~ 2.4e-2 at Drive 2). wavefoldDiag / atanDiag below compare the
// harness against the OLD (buggy) formula ports: post-fix, dOldFormula is
// EXPECTED to be large (proof the fix is in) and dTsGolden must be back to
// LUT noise (<= FLOAT_TOL).
function wavefoldDiag(): { dCpp: number; dTs: number } {
	const e = emptyDiagWave();
	const wave: WaveConfig = {
		...e,
		sources: [{ enabled: true, type: 'Sine', harmonic: 1, phase: 0, gain: 1, bias: 0 },
			e.sources[1], e.sources[2], e.sources[3]],
		outputWarp: [{ id: 'wf', type: 'Wavefold', enabled: true, params: { Gain: 1, Bias: 0 } }],
	};
	// Dequantized values the C++ decoder holds for this doc (8-bit q8 of
	// h=1, g=1, b=0 — see wte_wire.h).
	const h = 16 * (16 / 255);
	const g = 128 * (2 / 255);
	const b = (128 - 127.5) * (2 / 255);
	const { cpp } = compressAndDecode('diag_wavefold', wave);
	const frac = (x: number) => x - Math.floor(x);
	const clip = (x: number) => Math.max(-1, Math.min(1, x));
	const TAU = Math.PI * 2;
	let dCpp = 0;
	let dTs = 0;
	for (let i = 0; i < POINTS; i++) {
		const t = i / (POINTS - 1);
		const v = g * Math.sin(TAU * h * t) + b;
		const x = (v * 1 + 0 + 1) / 2; // Wavefold with Gain 1, Bias 0
		dCpp = Math.max(dCpp, Math.abs(cpp[i] - clip(1 - (2 * frac(x) - 1))));
		dTs = Math.max(dTs, Math.abs(cpp[i] - clip(1 - Math.abs(2 * frac(x) - 1))));
	}
	return { dCpp, dTs };
}

// Same methodology for the Waveshape 'Atan' path: minimal doc (1 Sine source
// h=1 p=0 g=1 b=0, no modifiers, output Waveshape Mode 'Atan' Drive 3.0).
// `fastatanfPort` models the PRE-Part-0b A&S rational fit (kept as the
// regression witness — the current C++ kernel is a Remez-fitted odd
// polynomial, see fit_coefficients.py); the true-atan (TS golden) row must
// match the harness to LUT noise post-fix.
function fastatanfPort(x: number): number {
	const kPiOver2 = Math.PI / 2;
	if (x > 1000) return kPiOver2;
	if (x < -1000) return -kPiOver2;
	if (x > 1) return kPiOver2 - fastatanfPort(1 / x);
	if (x < -1) return -kPiOver2 - fastatanfPort(1 / x);
	const x2 = x * x;
	return (x * (1351 + 54 * x2)) / (1459 + 8 * x2);
}

function atanDiag(): { dCpp: number; dTs: number } {
	const e = emptyDiagWave();
	const wave: WaveConfig = {
		...e,
		sources: [{ enabled: true, type: 'Sine', harmonic: 1, phase: 0, gain: 1, bias: 0 },
			e.sources[1], e.sources[2], e.sources[3]],
		outputWarp: [{ id: 'ws', type: 'Waveshape', enabled: true, params: { Mode: 'Atan', Drive: 3.0 } }],
	};
	const h = 16 * (16 / 255);      // q8 dequant of 1.0
	const g = 128 * (2 / 255);      // q8 dequant of 1.0
	const b = (128 - 127.5) * (2 / 255); // q8 dequant of 0.0
	const drive = (3071 / 4095) * 4; // q12 dequant of 3.0 (Drive, [0,4))
	const { cpp } = compressAndDecode('diag_atan', wave);
	const TAU = Math.PI * 2;
	let dCpp = 0;
	let dTs = 0;
	for (let i = 0; i < POINTS; i++) {
		const t = i / (POINTS - 1);
		const v = g * Math.sin(TAU * h * t) + b;
		dCpp = Math.max(dCpp, Math.abs(cpp[i] - ((2 / Math.PI) * fastatanfPort(drive * v))));
		dTs = Math.max(dTs, Math.abs(cpp[i] - ((2 / Math.PI) * Math.atan(drive * v))));
	}
	return { dCpp, dTs };
}

// Shared empty wave for the diagnostics.
function emptyDiagWave(): WaveConfig {
	return {
		name: 'empty',
		sources: [0, 1, 2, 3].map(() => ({
			enabled: false, type: 'Sine' as const, harmonic: 1, phase: 0, gain: 1, bias: 0,
		})),
		combine: 'Sum' as CombineMode,
		modifiers: { invert: false, mirror: false },
		perSourceWarp: [[], [], [], []],
		outputWarp: [],
	};
}

// ---------------------------------------------------------------------------
// Suite
// ---------------------------------------------------------------------------

function hex(u8: Uint8Array): string {
	return Buffer.from(u8).toString('hex');
}

function checkFixture(): { pass: boolean; detail: string } {
	const h = hex(compressWteDoc(gulWaves()));
	if (GUL_FIXTURE_HEX === '__GUL_FIXTURE_HEX__') {
		return { pass: false, detail: 'GUL_FIXTURE_HEX not filled — run --gen-fixture first' };
	}
	if (h.length !== GUL_FIXTURE_HEX.length) {
		return { pass: false, detail: `length ${h.length} != ${GUL_FIXTURE_HEX.length}` };
	}
	if (h !== GUL_FIXTURE_HEX) {
		const first = h.indexOf(GUL_FIXTURE_HEX.slice(0, Math.min(48, GUL_FIXTURE_HEX.length)));
		return {
			pass: false,
			detail: `mismatch (before: ${GUL_FIXTURE_HEX.slice(0, 48)}... / after: ${h.slice(0, 48)}..., first common prefix ${first >= 0 ? first : 0} chars)`,
		};
	}
	return { pass: true, detail: `byte-identical (${h.length / 2} bytes; hex prefix ${h.slice(0, 48)}...)` };
}

interface RTResult {
	name: string;
	delta: number;
	pass: boolean;
	extra?: string;
	/** decoded+C++-rendered row (and the JS golden row) — for extra checks */
	cpp: number[];
	js: number[];
}

function runRT(name: string, wave0: WaveConfig, opts: { expectTruncWarn?: boolean } = {}): RTResult {
	const { cpp, js, warnings } = compressAndDecode(name, wave0);
	const delta = maxDelta(cpp, js);
	const truncWarned = warnings.some((x) => /first 7|truncat/i.test(x));
	let pass = delta <= FLOAT_TOL;
	if (opts.expectTruncWarn) pass = pass && truncWarned;
	else pass = pass && warnings.length === 0; // unexpected warns = encoder regression
	const extra = opts.expectTruncWarn
		? `; warnings=${JSON.stringify(warnings)} (expect truncation warn)`
		: warnings.length ? `; UNEXPECTED warnings=${JSON.stringify(warnings)}` : '';
	return { name, delta, pass, extra, cpp, js };
}

// ---------------------------------------------------------------------------
// B.11 — Wire v4 Teeth: JS GOLDEN render check (NO C++ harness — by design)
// ---------------------------------------------------------------------------
// The v4 Teeth package is validated on the JS side only (user decision,
// 2026-12-04): this is a RENDERING check, not a quantization round-trip.
// `renderWave`'s Teeth branch (the golden f64 Math.exp formula) is compared
// against an INDEPENDENT reference computed below straight from the spec —
// circular point distance to round(pos·(N−1)), per-peak Gaussian bank,
// amp 0 = peak OFF, gain/bias applied AFTER the bank, clip last. Cross-
// language rendering parity (Rust fitter / C++ device) is covered by the
// mirror test (Rust vs JS, ≤1e-16 on the TEETH group) and the device build
// gates. The GUL fixture (A) already proves the classic shapes are
// byte-identical in v4 (only the 2 magic/version bytes moved).
function teethBank(spec: Array<[number, number, number]>): TeethPeak[] {
	return Array.from({ length: 8 }, (_, j) =>
		j < spec.length
			? { pos: spec[j][0], width: spec[j][1], amp: spec[j][2] }
			: { pos: 0, width: TEETH_SIG_GRID[3], amp: 0 },
	);
}
function teethWave(name: string, peaks: TeethPeak[], g: number, b: number): WaveConfig {
	return {
		name,
		sources: [{
			enabled: true, type: 'Teeth', harmonic: 1, phase: 0, gain: g, bias: b, teeth: peaks,
		}],
		combine: 'Sum',
		modifiers: { invert: false, mirror: false },
		perSourceWarp: [[]],
		outputWarp: [],
	};
}
// The SPEC, hand-rolled independently of render.ts (same op order: bank sum
// in peak order, then g/b, then clip).
function teethReference(cfg: WaveConfig, points: number): number[] {
	const src = cfg.sources.find((s) => s.enabled);
	if (!src || src.type !== 'Teeth') throw new Error('teethReference: single enabled Teeth source expected');
	const peaks = (src.teeth ?? []) as TeethPeak[];
	const n1 = points - 1;
	const row: number[] = [];
	for (let i = 0; i < points; i++) {
		let acc = 0;
		for (const pk of peaks) {
			if (pk.amp === 0) continue;
			const pos = Math.round(pk.pos * n1);
			let d = Math.abs(i - pos);
			d = Math.min(d, points - d);
			const u = d / pk.width;
			acc += pk.amp * Math.exp(-0.5 * u * u);
		}
		row.push(Math.max(-1, Math.min(1, acc * src.gain + src.bias)));
	}
	return row;
}
function runTeethJsChecks(report: (ok: boolean, label: string, detail: string) => void): void {
	const cases: Array<[string, WaveConfig]> = [
		['B.11a teeth single peak (pos 0.25, σ 1.0, amp 0.7)',
			teethWave('t1', teethBank([[0.25, 1.0, 0.7]]), 1, 0)],
		['B.11b teeth wrap (wide peak at pos 0.004 crossing the period boundary, negative amp)',
			teethWave('t2', teethBank([[0.004, 9.0, 0.9], [0.5, 1.0, -0.3]]), 1, 0)],
		['B.11c teeth all-8-off (amp 0 skip = exact zero bank)',
			teethWave('t3', teethBank([]), 1, 0)],
		['B.11d teeth mixed widths (0.3/1.5/5.6 grid) + gain 0.5 + bias 0.125',
			teethWave('t4', teethBank([[0.1, 0.3, 0.6], [0.4, 1.5, -0.4], [0.75, 5.6, 0.5]]), 0.5, 0.125)],
	];
	for (const [label, cfg] of cases) {
		const d = maxDelta(renderWave(cfg, POINTS, 0), teethReference(cfg, POINTS));
		report(d <= 1e-12, label, `max|Δ| = ${d.toExponential(3)} (tol 1e-12, f64 both sides)`);
	}
	// The all-off bank must be EXACTLY the bias at every point (the amp===0
	// fast path contributes 0.0, not ~0): any off-peak leaking would break
	// the device's peak-OFF morph. 0.25 is a power of two -> exact in f64.
	const offRow = renderWave(teethWave('toff', teethBank([]), 2.5, 0.25), POINTS, 0);
	let offBad = 0;
	for (const v of offRow) if (v !== 0.25) offBad++;
	report(
		offBad === 0,
		'B.11e teeth all-off + gain 2.5 + bias 0.25 (every point EXACTLY 0.25 — off peaks contribute 0.0)',
		`off points = ${offBad}`,
	);
}

// ---------------------------------------------------------------------------
// B.12 — Wire v5 round-trip BYTE-IDENTITY (REPORT §27, 2026-12-04)
// ---------------------------------------------------------------------------
// The v5 entropy-coding paths (Huffman tables, sparse masks, Δ-coded values,
// hybrid outer deflate) are validated at the strongest available level:
// TS encode -> PRODUCTION C++ decoder (wte_wire_decode) -> PRODUCTION C++
// encoder (wte_wire_encode) -> the re-encoded compact stream must be
// BYTE-IDENTICAL to the TS encoder's compact stream. Any field the decoder
// loses (a wrong Huffman length, a mistread mask bit, a shifted Δ value, a
// mis-built table) changes the re-encode. This is the wire-fidelity gate;
// the render round-trips (B.1–B.10) remain the golden-render gate.
function compactOfPacket(packet: Uint8Array): Buffer {
	if (packet[4] & 1) {
		const { inflate } = require('pako');
		const rawLen = packet[9] | (packet[10] << 8);
		return Buffer.from(
			inflate(Buffer.from(packet.subarray(11)), { windowBits: -15, finalLength: rawLen }),
		);
	}
	return Buffer.from(packet.subarray(11));
}

function runV5Bytes(name: string, waves: WaveConfig[]): { pass: boolean; detail: string } {
	mkdirSync(SCRATCH, { recursive: true });
	const packet = compressWteDoc(waves);
	const tsCompact = compactOfPacket(packet);
	const wtePath = join(SCRATCH, `v5_${name}.wte`);
	writeFileSync(wtePath, Buffer.from(packet));
	let cppCompact: Buffer;
	try {
		cppCompact = Buffer.from(
			execFileSync(HARNESS_BIN, ['--reencode', wtePath], { maxBuffer: 4 * 1024 * 1024 })
				.toString().trim(),
			'hex',
		);
	} catch (e) {
		return { pass: false, detail: `harness --reencode failed: ${(e as Error).message.slice(0, 200)}` };
	}
	const ok = tsCompact.equals(cppCompact);
	const nSrc = waves.reduce((a, w) => a + (w.sources || []).filter((s: any) => s.enabled).length, 0);
	return {
		pass: ok,
		detail: ok
			? `compact ${tsCompact.length} B byte-identical (deflate=${packet[4] & 1 ? 1 : 0}, ${nSrc} sources)`
			: `compact MISMATCH (ts ${tsCompact.length} B vs cpp ${cppCompact.length} B)`,
	};
}

function main(): number {
	const args = process.argv.slice(2);
	if (args.includes('--gen-fixture')) {
		// Print the CURRENT encoder's GUL hex (use pre-fix to fill the fixture).
		console.log(hex(compressWteDoc(gulWaves())));
		return 0;
	}

	let failures = 0;
	const report = (ok: boolean, label: string, detail: string): void => {
		if (!ok) failures++;
		console.log(`[${ok ? 'PASS' : 'FAIL'}] ${label} — ${detail}`);
	};

	// ---- A. fixture invariant ------------------------------------------------
	const fx = checkFixture();
	report(fx.pass, 'A. GUL fixture (pre/post fix)', fx.detail);

	if (args.includes('--js-only')) {
		// JS-only mode (legacy, wire v4 Teeth package era): the C++ harness
		// section is intentionally NOT run. Wire v5 is fully C++-validated
		// (B.12 byte-identity), so the full suite is the default gate.
		runTeethJsChecks(report);
		console.log(failures === 0 ? '\nALL PASS (js-only)' : `\n${failures} FAILURE(S)`);
		return failures === 0 ? 0 : 1;
	}

	// ---- B.1 full round-trip -------------------------------------------------
	// Spec'd config WITH Wavefold + Waveshape 'Atan'. Since the Part-0b C++
	// fixes (Wavefold abs restored; fastatanf replaced by a Remez-fitted
	// odd-polynomial kernel, see the diagnostics), B.1 must PASS ON ITS OWN —
	// no attribution fallback. B.1a stays as an extra wire gate with the
	// exactly-mirrored warp shapes.
	const rt1 = runRT('b1_full_am_spec', makeFullConfig('AM', false));
	// B.1a — identical, but source-0 warp is Formant and source-1 Waveshape
	// mode is 'Cubic' (both exact in the C++ renderer): the HARD wire gate for
	// every in-scope field (incl. the enum->index path).
	const rt1a = runRT('b1a_full_am_wiresafe', makeFullConfig('AM', true));
	report(rt1.pass, 'B.1 full config (4 src, AM, invert+mirror, Wavefold, Waveshape Atan, Additive, 1 disabled, 2 out warps)',
		`max|Δ| = ${rt1.delta.toExponential(3)} (tol ${FLOAT_TOL})${rt1.extra}`);
	report(rt1a.pass, 'B.1a full config, wire-safe warps (Formant + Waveshape Cubic — wire gate for all in-scope fields)',
		`max|Δ| = ${rt1a.delta.toExponential(3)} (tol ${FLOAT_TOL})`);

	// ---- B.4 sensitivity control (same config, UNquantized JS render) --------
	// (run on the wire-safe config: with the C++ bugs present, both sides
	// saturate at the clip and the control would read 1.0 == 1.0)
	const { cpp } = compressAndDecode('b4_control', makeFullConfig('AM', true));
	const rawDelta = maxDelta(cpp, renderWave(makeFullConfig('AM', true), POINTS, 0));
	report(
		rawDelta > rt1a.delta,
		'B.4 sensitivity control (unquantized render must differ MORE)',
		`unquantized max|Δ| = ${rawDelta.toExponential(3)} > quantized ${rt1a.delta.toExponential(3)}`,
	);

	// ---- B.5 combine variants + short doc -------------------------------------
	// (wire-safe warps — the C++-side discrepancies would mask the combine bits)
	const rtSum = runRT('b5a_full_sum', makeFullConfig('Sum', true));
	report(rtSum.pass, "B.5a full config, combine 'Sum'", `max|Δ| = ${rtSum.delta.toExponential(3)}`);
	const rtMul = runRT('b5b_full_multiply', makeFullConfig('Multiply', true));
	report(rtMul.pass, "B.5b full config, combine 'Multiply'", `max|Δ| = ${rtMul.delta.toExponential(3)}`);
	const rtShort = runRT('b5c_short', makeShortConfig());
	report(rtShort.pass, 'B.5c short doc (1 source + 1 output warp, Sum)', `max|Δ| = ${rtShort.delta.toExponential(3)}`);

	// ---- B.6 edge: 8 per-source warps -> warn + 7 encoded ---------------------
	const edgeWave = makeEdge8WarpConfig();
	const { cpp: edgeCpp, js: edgeJs, warnings } = compressAndDecode('b6_edge8', edgeWave);
	const edgeDelta = maxDelta(edgeCpp, edgeJs);
	const warned = warnings.some((x) => /first 7|truncat/i.test(x));
	// Also verify the 7-warp config (what the wire carries) matches C++ exactly:
	const sevenWave = { ...edgeWave, perSourceWarp: [edgeWave.perSourceWarp[0].slice(0, 7), [], [], []] };
	const sevenDelta = maxDelta(edgeCpp, renderWave(dequantWave(sevenWave), POINTS, 0));
	report(
		warned && edgeDelta <= FLOAT_TOL && sevenDelta <= FLOAT_TOL,
		'B.6 edge (8 per-source warps -> warn, first 7 encoded)',
		`warn=${warned} (msg: ${warnings[0] || 'none'}); max|Δ| 8-stack vs C++ = ${edgeDelta.toExponential(3)}, 7-stack vs C++ = ${sevenDelta.toExponential(3)}`,
	);

	// 8 in the OUTPUT stack is legal (4-bit field) — sanity: no warn, passes.
	const out8Wave = makeShortConfig();
	out8Wave.outputWarp = Array.from({ length: 8 }, (_, i) => ({
		id: `o${i}`, type: 'Asym' as WarpType, enabled: i % 2 === 0,
		params: { Amount: (i % 3) * 0.25 },
	}));
	const rtOut8 = runRT('b6b_out8', out8Wave);
	report(rtOut8.pass, 'B.6b edge (8 OUTPUT warps — 4-bit field, legal, no warn)', `max|Δ| = ${rtOut8.delta.toExponential(3)}${rtOut8.extra}`);

	// ---- B.7 non-Sine source round-trip (Part 0b mandatory) ------------------
	const rtNS = runRT('b7_nonsine', makeNonSineConfig());
	report(rtNS.pass, 'B.7 non-Sine sources (Triangle h1, Saw h0.5, Sharkfin h0.25 + Bend + Exponent out) — source-type wire path',
		`max|Δ| = ${rtNS.delta.toExponential(3)} (tol ${FLOAT_TOL})${rtNS.extra}`);

	// ---- B.8 Additive Hi round-trip (16-harmonic stack) ----------------------
	const rtHi = runRT('b8_addhi', makeAdditiveHiConfig());
	report(rtHi.pass, 'B.8 Additive Hi (chained with Additive Shape — 16 harmonics, non-default amps + Mix)',
		`max|Δ| = ${rtHi.delta.toExponential(3)} (tol ${FLOAT_TOL})${rtHi.extra}`);
	const rtHiDef = runRT('b8b_addhi_def', makeAdditiveHiDefaultConfig());
	// The all-defaults warp must render as the bare Sine source (identity) —
	// proves the mask-0 decode path reconstructs the defaults. (dequantWave:
	// the C++ side renders the q8-snapped source params, so the JS reference
	// must be snapped the same way — same as runRT's own js side.)
	const bare: WaveConfig = { ...makeAdditiveHiDefaultConfig(), outputWarp: [] };
	const bareDelta = maxDelta(rtHiDef.cpp, renderWave(dequantWave(bare), POINTS, 0));
	report(rtHiDef.pass && bareDelta <= FLOAT_TOL,
		'B.8b Additive Hi all-defaults (9-bit mask = 0 — omission + exact-default decode; render == bare Sine)',
		`max|Δ| = ${rtHiDef.delta.toExponential(3)}; vs bare Sine = ${bareDelta.toExponential(3)}${rtHiDef.extra}`);

	// ---- B.9 Additive Ultra round-trip (32-harmonic stack, v2 wire) ---------
	const rtUl = runRT('b9_addultra', makeAdditiveUltraConfig());
	report(rtUl.pass, 'B.9 Additive Ultra (chained Shape+Hi+Ultra — 32 harmonics, 16-bit mask, non-default amps + Mix)',
		`max|Δ| = ${rtUl.delta.toExponential(3)} (tol ${FLOAT_TOL})${rtUl.extra}`);
	const rtUlDef = runRT('b9b_addultra_def', makeAdditiveUltraDefaultConfig());
	const bareUl: WaveConfig = { ...makeAdditiveUltraDefaultConfig(), outputWarp: [] };
	const bareUlDelta = maxDelta(rtUlDef.cpp, renderWave(dequantWave(bareUl), POINTS, 0));
	report(rtUlDef.pass && bareUlDelta <= FLOAT_TOL,
		'B.9b Additive Ultra all-defaults (16-bit mask = 0 — omission + exact-default decode; render == bare Sine)',
		`max|Δ| = ${rtUlDef.delta.toExponential(3)}; vs bare Sine = ${bareUlDelta.toExponential(3)}${rtUlDef.extra}`);

	// ---- B.10 v3 8-voice round-trip (packed count, slots 4..7) --------------
	const rtEight = runRT('b10_eight', makeEightVoiceConfig());
	report(rtEight.pass, 'B.10 eight voices (v3 packed count = 8; slots 4..7: type/h/p/g/b + per-source warps; Exponent out)',
		`max|Δ| = ${rtEight.delta.toExponential(3)} (tol ${FLOAT_TOL})${rtEight.extra}`);
	const rtFive = runRT('b10b_five', makeFiveVoiceConfig());
	report(rtFive.pass, 'B.10b five voices (count = 5; trailing slots decode as disabled defaults, no stray bits)',
		`max|Δ| = ${rtFive.delta.toExponential(3)} (tol ${FLOAT_TOL})${rtFive.extra}`);

	// ---- B.11 Wire v4 Teeth: JS golden render check (no C++ harness) --------
	runTeethJsChecks(report);

	// ---- B.12 Wire v5 round-trip byte-identity (TS <-> C++ encoders) --------
	const b12a = runV5Bytes('gul', gulWaves());
	report(b12a.pass, 'B.12a v5 GUL doc (16 frames, classic shapes — hybrid deflate picks smaller)', b12a.detail);
	const b12b = runV5Bytes('full_warps', makeDoc(makeFullConfig('AM', true)));
	report(b12b.pass, 'B.12b v5 full config (enum params, sparse masks, Δ values, out warps)', b12b.detail);
	const b12c = runV5Bytes('teeth_addultra', makeDoc({
		name: 'v5mix',
		sources: [
			{ enabled: true, type: 'Teeth', harmonic: 1, phase: 0, gain: 1, bias: 0,
				teeth: [
					{ pos: 0.125, width: 1.0, amp: 0.8 }, { pos: 0.33, width: 0.5, amp: -0.4 },
					{ pos: 0.0, width: 1.0, amp: 0.0 }, { pos: 0.62, width: 9.0, amp: 0.25 },
				] },
			{ enabled: true, type: 'Sine', harmonic: 2.5, phase: 0.5, gain: 0.5, bias: -0.25 },
		],
		combine: 'Max',
		modifiers: { invert: true, mirror: true },
		perSourceWarp: [[], [{ id: 'm1', type: 'CZ Reso', enabled: true, params: { Reso: 0.9, Window: 'Tri' } }]],
		outputWarp: [{ id: 'm2', type: 'Additive Ultra', enabled: true, params: { '17': 0.1, '23': -0.3, Mix: 0.25 } }],
	}));
	report(b12c.pass, 'B.12c v5 teeth + sparse/off-peak + 16-param Δ values + modifiers', b12c.detail);
	const b12d = runV5Bytes('empty', []);
	report(b12d.pass, 'B.12d v5 all-empty doc (16 empty waves)', b12d.detail);

	// ---- C++ renderer diagnostics (informational — evidence for the report) --
	const wf = wavefoldDiag();
	console.log(
		`[INFO] C++ Wavefold shape check — harness vs OLD formula (2-2*frac, missing abs): ` +
		`max|Δ| = ${wf.dCpp.toExponential(3)}; vs TS golden (1-|2*frac-1|): max|Δ| = ${wf.dTs.toExponential(3)}` +
		(wf.dTs <= FLOAT_TOL
			? ' -> matches the JS golden (Part-0b abs fix in place; the old-formula gap is the regression witness)'
			: ' -> UNEXPECTED: C++ Wavefold diverges from the golden — check osc_wte_render.h'),
	);
	const at = atanDiag();
	console.log(
		`[INFO] C++ Waveshape Atan check — harness vs OLD fastatanf port (A&S rational fit): ` +
		`max|Δ| = ${at.dCpp.toExponential(3)}; vs TS golden (true atan): max|Δ| = ${at.dTs.toExponential(3)}` +
		(at.dTs <= FLOAT_TOL
			? ' -> matches the JS golden (Part-0b kernel fit in place; the old-fit gap is the regression witness)'
			: ' -> UNEXPECTED: C++ atan path diverges from the golden — check osc_wte_render.h'),
	);

	console.log(failures === 0 ? '\nALL PASS' : `\n${failures} FAILURE(S)`);
	return failures === 0 ? 0 : 1;
}

export { main as runSuite };
