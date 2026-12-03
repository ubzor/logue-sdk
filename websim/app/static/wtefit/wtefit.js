// wtefit.js — hand-written entry for the wte-fit wasm module.
//
// wasm-bindgen 0.2.130's `--target bundler` output starts with a static
//   import * as wasm from "./wtefit_bg.wasm";
// which only works behind a bundler (Vite/webpack) or in a runtime with
// native .wasm module imports. Neither applies to our RAW STATIC hosting
// (browser Web Worker, plain Node), so this wrapper loads the bytes
// itself: fetch (browser) or fs (node, file: URLs), instantiate with the
// glue module as the import namespace, and hand the exports to the glue
// via __wbg_set_wasm — exactly what a bundler would wire up.
//
// Regeneration (after any crate change):
//   cd websim/wte-fit
//   cargo build --target wasm32-unknown-unknown --release
//   wasm-bindgen --target bundler --no-typescript --out-name wtefit \
//     --out-dir /var/www/logue-sdk/websim/app/static/wtefit \
//     target/wasm32-unknown-unknown/release/wte_fit.wasm
//   # then overwrite wtefit.js with THIS file (bindgen's own is unusable
//   # here) and keep wtefit_bg.js + wtefit_bg.wasm as generated.
//
// Usage: `await init()` once before calling fit_wav()/version().

import * as bg from './wtefit_bg.js';

// The wasm module's import section names this namespace exactly (see
// WebAssembly.Module.imports): module "./wtefit_bg.js", 6 functions.
const WasmImports = { './wtefit_bg.js': bg };

let initPromise = null;

/** Load + instantiate the wasm (idempotent). Resolves when ready. */
export function init() {
	if (!initPromise) {
		initPromise = (async () => {
			const url = new URL('./wtefit_bg.wasm', import.meta.url);
			let bytes;
			if (url.protocol === 'file:' && typeof process !== 'undefined' && process.versions?.node) {
				// Node: fetch() does not handle file: URLs.
				const { readFileSync } = await import('node:fs');
				const { fileURLToPath } = await import('node:url');
				bytes = readFileSync(fileURLToPath(url));
			} else {
				const res = await fetch(url);
				if (!res.ok) throw new Error('wtefit_bg.wasm: HTTP ' + res.status);
				bytes = await res.arrayBuffer();
			}
			const { instance } = await WebAssembly.instantiate(bytes, WasmImports);
			bg.__wbg_set_wasm(instance.exports);
			instance.exports.__wbindgen_start();
		})();
	}
	return initPromise;
}

export { fit_wav, version } from './wtefit_bg.js';
