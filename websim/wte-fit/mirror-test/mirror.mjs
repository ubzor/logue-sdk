// Mirror test: does the Rust render (wtefit-cli --render) match the golden
// JS render (render.ts) to < 1e-9, on unquantized AND snapped (quantized)
// configs?
//
// Test set:
//   * the 16 default GUL waves (frame i rendered at frameIndex i)
//   * 30 single-source configs covering EVERY source type (fractional +
//     integer harmonics, random phase/gain/bias)
//   * 16 Noise-only configs (frames 0..15, fractional harmonic) — exercises
//     the mulberry32 seed chain bit-exactly
//   * multi-source configs covering all 6 combine modes, invert/mirror
//   * warp-heavy configs: random output stacks (all 15 types incl. Math and
//     disabled warps), per-source warps, enum modes, non-integer Bitcrush Bits
//
// The JS-side snap mirrors the fitter spec (q8 h/p/g/b, q12 warp params per
// WARP_META min/max, Bitcrush Bits = integer round 1..16, enums = index —
// identity on valid names). JS `Math.round` == Rust `js_round` on all
// non-negative snap inputs (the only inputs that occur after clamping).
//
// Run:  node mirror.mjs   (from this directory; needs ./bundle.cjs + the
//       release CLI at ../target/release/wtefit-cli)

import { spawnSync } from 'node:child_process';
import { writeFileSync, mkdtempSync } from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import { fileURLToPath } from 'node:url';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const here = path.dirname(fileURLToPath(import.meta.url));
const W = require(path.join(here, 'bundle.cjs'));
const {
	renderWave,
	SOURCE_TYPES,
	WARP_TYPES,
	WAVESHAPE_MODES,
	CZ_WINDOWS,
	COMBINE_MODES,
	WARP_META,
	newSource,
	createDefaultWaves,
	TEETH_SIG_GRID,
	TEETH_SIG_DEFAULT,
	teethWidthIdx,
} = W;

const CLI = path.resolve(here, '..', 'target', 'release', 'wtefit-cli');
const workdir = mkdtempSync(path.join(os.tmpdir(), 'wtefit-mirror-'));
const THRESHOLD = 1e-9;

// ---------------------------------------------------------------------------
// JS-side snap (fitter spec)
// ---------------------------------------------------------------------------

const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));

function snapSourceParam(v, kind) {
	switch (kind) {
		case 'harmonic': return clamp(Math.round(clamp(v, 0, 16) * (255 / 16)), 0, 255) * (16 / 255);
		case 'phase': return clamp(Math.round(clamp(v, 0, 1) * 255), 0, 255) / 255;
		case 'gain': return clamp(Math.round(clamp(v, 0, 2) * (255 / 2)), 0, 255) * (2 / 255);
		case 'bias': return (clamp(Math.round(clamp(v, -1, 1) * (255 / 2) + 127.5), 0, 255) - 127.5) * (2 / 255);
	}
}

function snapWarpParam(wtype, key, v) {
	const spec = WARP_META[wtype].params.find((p) => p.key === key);
	if (!spec) return v; // Math warp — no catalog params
	if (spec.kind === 'mode' || spec.kind === 'window') {
		const table = spec.kind === 'mode' ? WAVESHAPE_MODES : CZ_WINDOWS;
		const i = table.indexOf(v);
		return table[clamp(Math.round(clamp(i < 0 ? 0 : i, 0, table.length - 1)), 0, table.length - 1)];
	}
	if (wtype === 'Bitcrush' && key === 'Bits') {
		return clamp(Math.round(v), 1, 16);
	}
	const lo = spec.min, hi = spec.max;
	const t = clamp(hi > lo ? (v - lo) / (hi - lo) : 0, 0, 1);
	return lo + clamp(Math.round(t * 4095), 0, 4095) / 4095 * (hi - lo);
}

function snapTeethPeak(pk) {
	// Mirrors Rust RenderCfg::snapped() teeth branch 1:1 (wire default-
	// omission: amp 0.0 = peak OFF -> exact 0.0).
	const q = (v, lo, hi) => {
		const t = clamp(hi > lo ? (v - lo) / (hi - lo) : 0, 0, 1);
		return clamp(Math.round(t * 4095), 0, 4095);
	};
	const dq = (qq, lo, hi) => lo + qq / 4095 * (hi - lo);
	const qp = clamp(Math.round(clamp(pk.pos, 0, 1) * 255), 0, 255);
	pk.pos = qp === 0 ? 0 : qp / 255;
	const wi = teethWidthIdx(pk.width);
	pk.width = wi === TEETH_SIG_DEFAULT ? TEETH_SIG_GRID[TEETH_SIG_DEFAULT] : TEETH_SIG_GRID[wi];
	const qa = q(pk.amp, -1, 1);
	pk.amp = qa === q(0, -1, 1) ? 0 : dq(qa, -1, 1);
}

function snapConfig(cfg) {
	const c = JSON.parse(JSON.stringify(cfg));
	for (const s of c.sources) {
		if (!s.enabled) continue;
		s.harmonic = snapSourceParam(s.harmonic, 'harmonic');
		s.phase = snapSourceParam(s.phase, 'phase');
		s.gain = snapSourceParam(s.gain, 'gain');
		s.bias = snapSourceParam(s.bias, 'bias');
		if (s.type === 'Teeth' && Array.isArray(s.teeth)) {
			for (const pk of s.teeth) snapTeethPeak(pk);
		}
	}
	const snapList = (list) => {
		for (const w of list) {
			for (const k of Object.keys(w.params)) {
				w.params[k] = snapWarpParam(w.type, k, w.params[k]);
			}
		}
	};
	c.perSourceWarp.forEach(snapList);
	snapList(c.outputWarp);
	return c;
}

// ---------------------------------------------------------------------------
// Rust render via the CLI
// ---------------------------------------------------------------------------

let seq = 0;
function rustRender(cfg, frame) {
	const f = path.join(workdir, `r${seq++}.json`);
	writeFileSync(f, JSON.stringify(cfg));
	const r = spawnSync(CLI, ['--render', f, '--frame', String(frame)], { encoding: 'utf8' });
	if (r.status !== 0) {
		throw new Error(`CLI failed on ${f}: ${r.stderr}`);
	}
	return JSON.parse(r.stdout);
}

function maxDiff(a, b) {
	let m = 0;
	for (let i = 0; i < a.length; i++) m = Math.max(m, Math.abs(a[i] - b[i]));
	return m;
}

// ---------------------------------------------------------------------------
// Random config generation (seeded — deterministic across runs)
// ---------------------------------------------------------------------------

function mulberry32(seed) {
	let a = seed >>> 0;
	return () => {
		a = (a + 0x6d2b79f5) | 0;
		let t = a ^ (a >>> 15);
		t = Math.imul(t, (t ^ (t >>> 15)) | 1);
		t ^= t + Math.imul(t ^ (t >>> 7), t ^ (t >>> 1));
		return (((t ^ (t >>> 14)) >>> 0) / 4294967296);
	};
}
const rng = mulberry32(0x5eed);
const Rf = (lo, hi) => lo + (hi - lo) * rng();
const Ri = (lo, hi) => Math.floor(Rf(lo, hi + 1));
const pick = (arr) => arr[Math.floor(rng() * arr.length)];
const chance = (p) => rng() < p;

let warpSeq = 0;
function randWarpItem(wtype, { withParams = true } = {}) {
	const meta = WARP_META[wtype];
	const params = {};
	for (const p of meta.params) {
		if (p.kind === 'mode') { params[p.key] = pick([...WAVESHAPE_MODES]); continue; }
		if (p.kind === 'window') { params[p.key] = pick([...CZ_WINDOWS]); continue; }
		if (p.kind === 'math') continue;
		if (!withParams && chance(0.3)) continue; // exercise missing -> def
		// Bitcrush Bits: sometimes non-integer (exercises the integer snap)
		const v = wtype === 'Bitcrush' && p.key === 'Bits'
			? (chance(0.5) ? Rf(p.min, p.max) : Ri(p.min, p.max))
			: Rf(p.min, p.max);
		params[p.key] = v;
	}
	return {
		id: `w${warpSeq++}`,
		type: wtype,
		enabled: chance(0.85),
		params,
	};
}

function randSource(enabled = true) {
	const type = pick([...SOURCE_TYPES]);
	// harmonic mix: integer 1..16, half/sub-octaves, small fractions, extremes
	const hMode = Ri(0, 4);
	const harmonic =
		hMode === 0 ? Ri(1, 16)
		: hMode === 1 ? [0.25, 0.5, 0.75, 1.5, 2.5, 3.5][Ri(0, 5)]
		: hMode === 2 ? Rf(0.01, 16)
		: hMode === 3 ? [16, 0.01, 0.25, 0.5][Ri(0, 3)]
		: Rf(1, 4);
	const s = newSource(type, enabled);
	s.harmonic = harmonic;
	s.phase = chance(0.2) ? 0 : Rf(0, 1);
	s.gain = chance(0.15) ? (chance(0.5) ? 0 : 2) : Rf(0, 2);
	s.bias = chance(0.15) ? (chance(0.5) ? -1 : 1) : Rf(-1, 1);
	return s;
}

function emptyWarpLists() {
	return Array.from({ length: 4 }, () => []);
}

function randConfig({ nSources, combine, outWarps = 0, srcWarps = 0 } = {}) {
	const sources = Array.from({ length: 4 }, (_, i) =>
		i < (nSources ?? Ri(1, 4)) ? randSource(true) : randSource(false));
	const perSourceWarp = emptyWarpLists();
	if (srcWarps) {
		for (let s = 0; s < 4; s++) {
			if (!sources[s].enabled || !chance(0.6)) continue;
			const n = Ri(1, Math.min(srcWarps, 3));
			for (let k = 0; k < n; k++) {
				perSourceWarp[s].push(randWarpItem(pick(['Wavefold', 'Asym', 'Waveshape', 'CZ Reso', 'Bitcrush', 'Exponent', 'PWM'])));
			}
		}
	}
	const outputWarp = [];
	if (outWarps) {
		for (let k = 0; k < outWarps; k++) {
			outputWarp.push(randWarpItem(pick([...WARP_TYPES])));
		}
	}
	return {
		name: `rand${warpSeq}`,
		sources,
		combine: combine ?? pick([...COMBINE_MODES]),
		modifiers: { invert: chance(0.5), mirror: chance(0.5) },
		perSourceWarp,
		outputWarp,
	};
}

// ---------------------------------------------------------------------------
// Test set
// ---------------------------------------------------------------------------

const cases = [];
const gul = createDefaultWaves();
for (let i = 0; i < 16; i++) cases.push({ name: `gul_${String(i).padStart(2, '0')}`, cfg: gul[i], frame: i, group: 'GUL' });

// every source type, single source
for (const t of SOURCE_TYPES) {
	const cfg = {
		name: `type_${t}`,
		sources: [randSource(true), randSource(false), randSource(false), randSource(false)],
		combine: 'Sum',
		modifiers: { invert: false, mirror: false },
		perSourceWarp: emptyWarpLists(),
		outputWarp: [],
	};
	cfg.sources[0].type = t;
	// force the exercised type's signature parameters to interesting values
	if (t === 'Sinc' && chance(0.5)) { cfg.sources[0].harmonic = 0; cfg.sources[0].phase = 0.5; } // x=0 center
	cases.push({ name: `type_${t}`, cfg, frame: Ri(0, 15), group: 'TYPES' });
}

// TEETH (type 30, wire v4): the per-peak Gaussian bank — verify the Rust
// teeth_value (std exp) matches the JS golden (Math.exp) on real peaks:
// single / multi (mixed widths + a negative amp) / wrap (pos near 0) /
// all-8-full (worst-case bank) / teeth + classic source.
function teethBank(specs) {
	const b = Array.from({ length: 8 }, () => ({ pos: 0, width: 1.0, amp: 0 }));
	for (let j = 0; j < specs.length; j++) {
		b[j] = { pos: specs[j][0], width: specs[j][1], amp: specs[j][2] };
	}
	return b;
}
function teethCfg(name, specs, extraSource) {
	const src = { ...newSource('Teeth', true), teeth: teethBank(specs) };
	const sources = [src];
	const perSourceWarp = [[]];
	if (extraSource) {
		sources.push(extraSource);
		perSourceWarp.push([]);
	}
	return {
		name, sources, combine: 'Sum',
		modifiers: { invert: false, mirror: false },
		perSourceWarp, outputWarp: [],
	};
}
{
	const tCases = [
		['teeth_single', [[0.25, 1.0, 0.7]]],
		['teeth_multi', [[0.10, 0.5, 0.6], [0.5, 1.5, -0.4], [0.9, 5.6, 0.5]]],
		['teeth_wrap', [[0.02, 3.5, 0.9], [0.5, 1.0, -0.3]]],
		['teeth_8full', [[0.05, 0.3, 0.3], [0.17, 0.5, -0.3], [0.29, 0.75, 0.4], [0.41, 1.0, -0.4], [0.53, 1.5, 0.5], [0.65, 2.2, -0.5], [0.77, 3.5, 0.6], [0.89, 9.0, -0.6]]],
	];
	for (const [name, specs] of tCases) {
		cases.push({ name, cfg: teethCfg(name, specs), frame: 0, group: 'TEETH' });
	}
	// teeth + a classic Sine source (mixed wave)
	cases.push({
		name: 'teeth_mixed',
		cfg: teethCfg('teeth_mixed', [[0.25, 1.0, 0.7], [0.75, 0.5, -0.4]],
			{ ...newSource('Sine', true), harmonic: 1.0, phase: 0.0, gain: 0.5, bias: 0.1 }),
		frame: 0, group: 'TEETH',
	});
}

// noise seed chain: one noise source at every frame index
{
	const mk = (frame) => ({
		name: `noise_f${frame}`,
		sources: [
			{ ...newSource('Noise', true), harmonic: 2.5, phase: 0.125, gain: 1.2, bias: 0.1 },
			randSource(false), randSource(false), randSource(false),
		],
		combine: 'Sum',
		modifiers: { invert: false, mirror: false },
		perSourceWarp: emptyWarpLists(),
		outputWarp: [],
	});
	for (let f = 0; f < 16; f++) cases.push({ name: `noise_f${f}`, cfg: mk(f), frame: f, group: 'NOISE' });
}

// multi-source, all combine modes, modifiers
for (const cm of COMBINE_MODES) {
	for (let k = 0; k < 2; k++) {
		const cfg = randConfig({ nSources: Ri(2, 4), combine: cm, outWarps: chance(0.5) ? 0 : 1 });
		cases.push({ name: `combo_${cm}_${k}`, cfg, frame: Ri(0, 15), group: 'COMBINE' });
	}
}

// warp-heavy configs
{
	const all15 = [...WARP_TYPES];
	for (let k = 0; k < 4; k++) {
		if (k === 0) {
			// all 15 types in one config: 8 on the output stack (incl Math +
			// some disabled), the rest split across per-source stacks
			const cfg = randConfig({ nSources: 4, outWarps: 0, srcWarps: 0 });
			cfg.outputWarp = all15.slice(0, 8).map((t) => randWarpItem(t));
			all15.slice(8).forEach((t, i) => {
				cfg.perSourceWarp[i % 4].push(randWarpItem(t));
			});
			cases.push({ name: `warps_${k}`, cfg, frame: 7, group: 'WARPS' });
			continue;
		}
		const cfg = randConfig({ nSources: Ri(2, 4), outWarps: 3 + k, srcWarps: 3 });
		cases.push({ name: `warps_${k}`, cfg, frame: Ri(0, 15), group: 'WARPS' });
	}
}

// ---------------------------------------------------------------------------
// Run
// ---------------------------------------------------------------------------

let worstU = 0, worstQ = 0;
let fails = 0;
let worstName = '';
const perGroup = {};
for (const c of cases) {
	const jsU = renderWave(c.cfg, 256, c.frame);
	const jsQ = renderWave(snapConfig(c.cfg), 256, c.frame);
	const rust = rustRender(c.cfg, c.frame);
	const du = maxDiff(jsU, rust.unquantized);
	const dq = maxDiff(jsQ, rust.quantized);
	worstU = Math.max(worstU, du);
	worstQ = Math.max(worstQ, dq);
	perGroup[c.group] = perGroup[c.group] ?? { u: 0, q: 0, n: 0 };
	perGroup[c.group].u = Math.max(perGroup[c.group].u, du);
	perGroup[c.group].q = Math.max(perGroup[c.group].q, dq);
	perGroup[c.group].n++;
	if (du > THRESHOLD || dq > THRESHOLD) {
		fails++;
		worstName = c.name;
		console.error(`FAIL ${c.name} (frame ${c.frame}): unq Δ=${du.toExponential(3)} quant Δ=${dq.toExponential(3)}`);
	}
}

console.log(`mirror test: ${cases.length} configs`);
for (const [g, v] of Object.entries(perGroup)) {
	console.log(`  ${g.padEnd(8)} n=${v.n}  max|Δ| unq=${v.u.toExponential(3)}  quant=${v.q.toExponential(3)}`);
}
console.log(`overall max|Δ|: unquantized=${worstU.toExponential(3)} quantized=${worstQ.toExponential(3)} (threshold ${THRESHOLD})`);
if (fails) {
	console.error(`MIRROR TEST FAILED: ${fails} config(s) over threshold (worst: ${worstName})`);
	process.exit(1);
}
console.log('MIRROR TEST PASS');
