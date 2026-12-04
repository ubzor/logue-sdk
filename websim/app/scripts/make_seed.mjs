#!/usr/bin/env node
// Seed pipeline: selection.json (from select.py) -> fit the 16 picked frames
// (wtefit-cli — bit-identical to the HTTP service) -> pack into the DEVICE
// wire-v5 16-wave document (the production TS encoder, esbuild-bundled) ->
// upsert into the local SQLite seed store (Prisma).
//
//   node scripts/make_seed.mjs "scripts/selection/29 Vocal-ish 20.json"
//   WTEFIT_CLI=/path/to/wtefit-cli node scripts/make_seed.mjs ...
//
// Re-running for the same source folder UPSERTS (the sourceDir is @unique).
import { readFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { createRequire } from 'node:module';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import pkg from '@prisma/client';

const { PrismaClient } = pkg;
const HERE = path.dirname(fileURLToPath(import.meta.url));
const CLI = process.env.WTEFIT_CLI || '/var/www/logue-sdk/websim/wte-fit/target/release/wtefit-cli';

const selPath = process.argv[2];
if (!selPath) {
	console.error('usage: node make_seed.mjs <selection.json>');
	process.exit(2);
}
const sel = JSON.parse(readFileSync(selPath, 'utf8'));
if (!sel.indices || sel.indices.length !== sel.k) process.exit(`selection ${selPath} is malformed`);
const tableDir = sel.sourceDir;
const table = sel.table;
// "29 Vocal-ish 20" -> "Vocal-ish 20" (the leading NN sort prefix is noise for wave names)
const shortName = table.replace(/^\d+\s+/, '');

// The production wire encoder, bundled (pako + types inlined).
const enc = createRequire(import.meta.url)(path.join(HERE, 'seed', 'encoder.bundle.cjs'));

// ---- fit the 16 picked frames (slot order = sorted source indices) --------
console.log(`fitting ${sel.k} frames of "${table}" (CLI ${CLI})`);
const t0 = Date.now();
const fits = [];
for (const fr of sel.frames) {
	const wav = path.join(tableDir, fr.file);
	const r = spawnSync(CLI, ['--fast', wav], { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 });
	if (r.status !== 0) throw new Error(`fit failed for ${fr.file}: ${r.stderr.slice(-400)}`);
	const out = JSON.parse(r.stdout);
	if (!out.config || !out.metrics) throw new Error(`bad FitOutput for ${fr.file}`);
	out.config.name = `${shortName} #${String(fr.idx).padStart(2, '0')}`;
	fits.push({ fr, out });
	const m = out.metrics;
	console.log(
		`  #${String(fr.idx).padStart(2, '0')}  rmsErr ${m.rmsErr.toFixed(5)}  rel ${(100 * m.rmsErr / m.targetRms).toFixed(2)}%  k=${out.config.sources.length}  ${((Date.now() - t0) / 1000).toFixed(1)}s`
	);
}

const waves = fits.map((f) => f.out.config);
for (const w of waves) {
	if (!Array.isArray(w.sources) || w.sources.length < 1 || w.sources.length > 8) {
		throw new Error(`bad wave "${w.name}": sources ${w.sources && w.sources.length}`);
	}
	if (!Array.isArray(w.perSourceWarp) || w.perSourceWarp.length !== w.sources.length) {
		throw new Error(`bad wave "${w.name}": perSourceWarp length`);
	}
}

// ---- the seed: wire-v5 16-wave document (the production encoder) ----------
const packet = enc.compressWteDoc(waves);
const perSeed = waves.map((w) => enc.singleWaveSeed(w).length);

const metrics = fits.map(({ fr, out }) => {
	const m = out.metrics;
	return {
		idx: fr.idx,
		name: out.config.name,
		rmsErr: m.rmsErr,
		rel: +((100 * m.rmsErr) / m.targetRms).toFixed(3),
		maxErr: m.maxErr,
		corr: m.corr,
		k: out.config.sources.length,
		ms: out.ms ?? 0,
	};
});

// ---- store -----------------------------------------------------------------
const prisma = new PrismaClient();
// The pack = the folder the table dir lives in (table numbers are relative
// to it). Upsert by absolute path: new packs appear automatically as their
// first table lands, re-runs hit the existing row.
const packPath = path.dirname(tableDir);
const packName = path.basename(packPath);
const pack = await prisma.pack.upsert({
	where: { path: packPath },
	update: { name: packName },
	create: { name: packName, path: packPath },
});
const rec = await prisma.waveTableSeed.upsert({
	where: { sourceDir: tableDir },
	update: {
		name: table,
		packPath: pack.path,
		selectedIndices: JSON.stringify(sel.indices),
		method: sel.method,
		waves: JSON.stringify(waves),
		packet,
		packetBytes: packet.length,
		metrics: JSON.stringify(metrics),
	},
	create: {
		name: table,
		sourceDir: tableDir,
		packPath: pack.path,
		selectedIndices: JSON.stringify(sel.indices),
		method: sel.method,
		waves: JSON.stringify(waves),
		packet,
		packetBytes: packet.length,
		metrics: JSON.stringify(metrics),
	},
});
await prisma.$disconnect();

const mean = (a) => a.reduce((s, x) => s + x, 0) / a.length;
const rels = metrics.map((m) => m.rel);
console.log(`\nseed: ${packet.length} B (wire v5, 16 waves, raw/deflate)`);
console.log(`per-wave seed bytes: ${perSeed.join(' ')}`);
console.log(`fit quality: mean rel ${mean(rels).toFixed(2)}%  worst ${Math.max(...rels).toFixed(2)}%  mean rmsErr ${mean(metrics.map((m) => m.rmsErr)).toFixed(5)}`);
console.log(`db: id=${rec.id}  name="${rec.name}"  pack="${packName}"  (upsert on sourceDir)`);
