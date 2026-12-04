#!/usr/bin/env node
// 100-table batch: for every wavetable folder in --root (64 frames each):
//   select.py (pure FPS: first+last fixed, 14 by spectral FPS) ->
//   make_seed.mjs (16 wtefit-cli fits -> wire-v5 16-wave packet -> Prisma upsert)
//
// Concurrency protocol (the proven one — see REPORT §20/§22 corpus gates):
//   --workers 2 TABLES at a time; each table fits its 16 frames SEQUENTIALLY
//   inside make_seed.mjs, so at most 2 wtefit-cli processes run, each with its
//   default T=4 thread pool => 8 runnable threads = nproc. The OOM trap is
//   ~6 concurrent wtefit processes (248 MB rank cache each) — 2 is the max.
//
// Resume: tables already in the seed DB (by sourceDir) are SKIPPED — re-running
// the script after a crash continues where it stopped. Force a re-fit of a
// table by deleting its row (upsert) or use --force.
//
//   node scripts/batch_tables.mjs [--root <dir>] [--workers 2]
//                                 [--only <substr>] [--limit N] [--force]
import { spawn } from 'node:child_process';
import { readdirSync, appendFileSync, mkdirSync } from 'node:fs';

// Async child runner. spawnSync would BLOCK the event loop, so two "workers"
// would serialize (worker 1's sync call starves worker 2 entirely — measured:
// the whole batch ran single-threaded). With async spawn both make_seed
// children run truly concurrently (2 wtefit processes at once = the protocol).
function run(cmd, args) {
	return new Promise((resolve) => {
		const p = spawn(cmd, args, { env: process.env });
		let out = '';
		let err = '';
		p.stdout.on('data', (d) => (out += d));
		p.stderr.on('data', (d) => (err += d));
		p.on('close', (code) => resolve({ status: code, stdout: out, stderr: err }));
		p.on('error', (e) => resolve({ status: -1, stdout: out, stderr: String(e) }));
	});
}
import path from 'node:path';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

const req = createRequire(import.meta.url);
const { PrismaClient } = req('@prisma/client');
const HERE = path.dirname(fileURLToPath(import.meta.url));

const argv = process.argv.slice(2);
const flag = (n) => {
	const i = argv.indexOf(n);
	return i >= 0 ? argv[i + 1] : undefined;
};
const root = flag('--root') || '/home/ubz/Downloads/wavetables 15';
const workers = Math.max(1, +(flag('--workers') || 2));
const only = flag('--only') || '';
const limit = flag('--limit') ? +flag('--limit') : Infinity;
const force = argv.includes('--force');
const LOG = '/tmp/opencode/batch100.log';

const log = (s) => {
	const line = `[${new Date().toISOString().slice(11, 19)}] ${s}`;
	console.log(line);
	appendFileSync(LOG, line + '\n');
};

const prisma = new PrismaClient();
const tables = readdirSync(root, { withFileTypes: true })
	.filter((d) => d.isDirectory())
	.map((d) => d.name)
	.filter((n) => n.includes(only))
	.sort()
	.slice(0, limit);
const existing = new Set(
	(await prisma.waveTableSeed.findMany({ select: { sourceDir: true } })).map((r) => r.sourceDir),
);
const todo = tables.filter((t) => force || !existing.has(path.join(root, t)));
log(`batch: ${tables.length} tables in ${root} | in DB: ${tables.length - todo.length} | to fit: ${todo.length} | workers=${workers}`);
if (!todo.length) {
	await prisma.$disconnect();
	process.exit(0);
}

const results = new Map(); // name -> {ok, err?}
let cursor = 0;
const tBatch = Date.now();

async function worker(wid) {
	while (true) {
		const i = cursor++;
		if (i >= todo.length) return;
		const name = todo[i];
		const dir = path.join(root, name);
		// Namespaced per pack (basename of the root dir): different packs
		// number their tables identically ("01 Spike 9" exists in several
		// packs), so a flat selection/<table>.json silently overwrote the
		// previous pack's snapshot. The DB stays the source of truth
		// (sourceDir-unique); these are the regenerable intermediates.
		const selPath = path.join(HERE, 'selection', path.basename(root), `${name}.json`);
		mkdirSync(path.dirname(selPath), { recursive: true });
		const t0 = Date.now();
		log(`[${i + 1}/${todo.length}] (w${wid}) START "${name}"`);
		try {
			const r1 = await run('python3', [path.join(HERE, 'select.py'), dir, '--k', '16', '--out', selPath]);
			if (r1.status !== 0) throw new Error('select.py: ' + (r1.stderr || r1.stdout).slice(-300));
			const r2 = await run('node', [path.join(HERE, 'make_seed.mjs'), selPath]);
			const out = (r2.stdout || '') + (r2.stderr ? '\n' + r2.stderr : '');
			appendFileSync(LOG, out); // full per-frame fit log
			if (r2.status !== 0) throw new Error('make_seed: ' + out.slice(-300));
			const m = out.match(/seed: (\d+) B/);
			const meanRel = out.match(/mean rel ([\d.]+)%/);
			const el = ((Date.now() - t0) / 1000).toFixed(0);
			log(`[${i + 1}/${todo.length}] (w${wid}) DONE "${name}"  seed ${m ? m[1] + ' B' : '?'}  mean rel ${meanRel ? meanRel[1] + '%' : '?'}  ${el}s`);
			results.set(name, { ok: true, bytes: m ? +m[1] : null, rel: meanRel ? +meanRel[1] : null });
		} catch (e) {
			log(`[${i + 1}/${todo.length}] (w${wid}) FAIL "${name}"  ${e.message.slice(0, 300)}`);
			results.set(name, { ok: false, err: e.message.slice(0, 300) });
		}
	}
}

await Promise.all(Array.from({ length: workers }, (_, k) => worker(k + 1)));
await prisma.$disconnect();

const mins = ((Date.now() - tBatch) / 60000).toFixed(1);
const ok = [...results.values()].filter((r) => r.ok);
const bad = [...results.entries()].filter(([, r]) => !r.ok);
const sizes = ok.map((r) => r.bytes).filter((x) => x);
const rels = ok.map((r) => r.rel).filter((x) => x != null);
const mean = (a) => (a.length ? a.reduce((s, x) => s + x, 0) / a.length : NaN);
log(`\nbatch done in ${mins} min: ${ok.length} ok / ${bad.length} failed of ${todo.length}`);
if (sizes.length)
	log(`seed sizes: total ${sizes.reduce((s, x) => s + x, 0)} B | mean ${mean(sizes).toFixed(0)} B | min ${Math.min(...sizes)} B | max ${Math.max(...sizes)} B`);
if (rels.length) log(`fit quality: mean rel ${mean(rels).toFixed(2)}% | worst ${Math.max(...rels).toFixed(2)}%`);
for (const [n, r] of bad) log(`FAILED: "${n}" — ${r.err}`);
if (bad.length) process.exitCode = 1;
