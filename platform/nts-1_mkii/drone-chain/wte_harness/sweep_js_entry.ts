// sweep_js_entry.ts — esbuild entry for the JS golden side of the sweep.
//
// Bundle (from websim/app so node_modules resolves):
//   node_modules/.bin/esbuild \
//     <repo>/platform/nts-1_mkii/drone-chain/wte_harness/sweep_js_entry.ts \
//     --bundle --platform=node --format=esm \
//     --outfile=<harness_dir>/sweep_js.bundle.mjs
//
// Run:  node sweep_js.bundle.mjs IN_DOCS.json OUT_TABLES.json
//   IN_DOCS.json   : array of N documents; each = array of 16 WaveConfig
//                    objects (the dequantized configs from make_packet.py
//                    --print-dequant) — exactly what render.ts consumes.
//   OUT_TABLES.json: array of N x 16 x 256 f64 rows (makeWavetable output).
//
// render.ts is the f64 golden standard (the task's JS reference) and is
// bundled UNMODIFIED.

import { readFileSync, writeFileSync } from 'node:fs';
import { makeWavetable } from '../../../../websim/app/src/lib/wavetable/render';

const [inPath, outPath] = process.argv.slice(2);
const docs = JSON.parse(readFileSync(inPath, 'utf8')) as unknown[][];
const tables = docs.map((waves) => makeWavetable(waves as any[], 256));
writeFileSync(outPath, JSON.stringify(tables));
console.error(`sweep_js: rendered ${docs.length} docs x 16 x 256`);
