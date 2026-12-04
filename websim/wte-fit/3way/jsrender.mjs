// JS row renderer for the 3-way test:
//   node jsrender.mjs <recipe.json> <frame> <snap: none|fitter|wire>
// Prints a 256-element JSON array (f64) of renderWave(cfg, 256, frame),
// optionally after snapping the config.
//   fitter — the fitter spec (Bitcrush Bits = integer round 1..16)
//   wire   — the wire/C++ semantics (every numeric param q12 in its range,
//            incl. Bits in [1,16]) — matches what wte_harness decodes,
//            INCLUDING default omission: a param at its catalog default's
//            q12 decodes to the EXACT default (not dequant(qdef)).
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const here = path.dirname(fileURLToPath(import.meta.url));
const W = require(path.join(here, '..', 'mirror-test', 'bundle.cjs'));
const { renderWave, WAVESHAPE_MODES, CZ_WINDOWS, WARP_META, TEETH_SIG_GRID, TEETH_SIG_DEFAULT, teethWidthIdx } = W;

const [recipePath, frameArg, snap] = process.argv.slice(2);
const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));

function snapSourceParam(v, kind) {
	switch (kind) {
		case 'harmonic': return clamp(Math.round(clamp(v, 0, 16) * (255 / 16)), 0, 255) * (16 / 255);
		case 'phase': return clamp(Math.round(clamp(v, 0, 1) * 255), 0, 255) / 255;
		case 'gain': return clamp(Math.round(clamp(v, 0, 2) * (255 / 2)), 0, 255) * (2 / 255);
		case 'bias': return (clamp(Math.round(clamp(v, -1, 1) * (255 / 2) + 127.5), 0, 255) - 127.5) * (2 / 255);
	}
}

function snapNum(wtype, key, v, bitsInteger, wire) {
	const spec = WARP_META[wtype].params.find((p) => p.key === key);
	if (!spec || spec.kind !== 'number') return v;
	if (bitsInteger && wtype === 'Bitcrush' && key === 'Bits') return clamp(Math.round(v), 1, 16);
	const t = clamp(spec.max > spec.min ? (v - spec.min) / (spec.max - spec.min) : 0, 0, 1);
	const q = clamp(Math.round(t * 4095), 0, 4095);
	if (wire) {
		// WIRE default-omission semantics (osc_wte_wire.h, Key Learning #7):
		// a param whose q12 equals the catalog default's q12 is OMITTED from
		// the bitstream and the decoder restores the EXACT default — not
		// dequant(qdef) (which is off by up to half a q12 step, e.g. an
		// Additive amp of 0.0 on the [-1,1] grid dequantizes to +1/4095, but
		// the device decodes it as exactly 0.0). The fitter snap
		// (bitsInteger) deliberately does NOT apply this (documented
		// 1-q12-step self-consistency detail).
		const td = clamp(spec.max > spec.min ? (spec.def - spec.min) / (spec.max - spec.min) : 0, 0, 1);
		if (q === clamp(Math.round(td * 4095), 0, 4095)) return spec.def;
	}
	return spec.min + q / 4095 * (spec.max - spec.min);
}

function snapTeethPeak(pk) {
	// pos -> q8 phase grid (default 0.0 -> exact 0); width -> sig grid
	// (default idx -> exact grid value); amp -> q12 [-1,1] (default 0.0 =
	// peak OFF -> exact 0.0, the wire default-omission semantics). Mirrors
	// Rust RenderCfg::snapped() teeth branch 1:1.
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

function snapConfig(cfg, bitsInteger) {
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
				const spec = WARP_META[w.type].params.find((p) => p.key === k);
				if (!spec) continue;
				if (spec.kind === 'mode') {
					const i = WAVESHAPE_MODES.indexOf(w.params[k]);
					w.params[k] = WAVESHAPE_MODES[clamp(i < 0 ? 0 : i, 0, 3)];
				} else if (spec.kind === 'window') {
					const i = CZ_WINDOWS.indexOf(w.params[k]);
					w.params[k] = CZ_WINDOWS[clamp(i < 0 ? 0 : i, 0, 2)];
				} else if (spec.kind === 'number') {
					// wire = the 'wire' snap (bitsInteger false): applies the
					// device default-omission semantics.
					w.params[k] = snapNum(w.type, k, w.params[k], bitsInteger, !bitsInteger);
				}
			}
		}
	};
	c.perSourceWarp.forEach(snapList);
	snapList(c.outputWarp);
	return c;
}

const cfg = JSON.parse(readFileSync(recipePath, 'utf8'));
const frame = Number(frameArg ?? 0);
const c = snap === 'fitter' ? snapConfig(cfg, true) : snap === 'wire' ? snapConfig(cfg, false) : cfg;
console.log(JSON.stringify(renderWave(c, 256, frame)));
