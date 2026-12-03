// Fit-worker: the wasm fitter (wtefit.js) running in a Web Worker.
// fit_wav is SYNCHRONOUS (~15-50 s "fast", ~40-115 s "precise" native;
// ~2.5-2.7x in the browser — see the Import Wave hints) — running it off
// the main thread keeps the UI responsive while the CMAES search runs.
//
// Created by the Import Wave tab (see getWorker() there). The sim page is
// cross-origin isolated (COOP same-origin + COEP require-corp, needed for
// the audio wasm's SharedArrayBuffer), and in Chrome a module worker whose
// ENTRY is a network URL fails to load on such a page (empty onerror) — so
// the tab wraps this script in a one-line BLOB shim that imports it by
// absolute URL for its side effects:
//     new Worker(URL.createObjectURL(new Blob([
//         `import '<origin>/wtefit/worker.js';`
//     ])), { type: 'module' })
// This file itself is served VERBATIM from app/static (no Vite bundling), in
// both dev and build, and stays a plain ESM module — in a non-isolated
// context the plain form `new Worker('/wtefit/worker.js', { type: 'module' })`
// works equally well.
//
// Protocol (documented for ImportWave.svelte + headless smoke tests):
//   IN  (main -> worker): postMessage({ ping: true })                      // ready handshake
//                          postMessage({ bytes: Uint8Array, budget: 'fast' | 'precise' })
//   OUT (worker -> main): postMessage({ ok: true,  ping: true, ms: 0 })    // ready ack
//                          postMessage({ ok: true,  json: string, ms: number })
//                          postMessage({ ok: false, error: string, ms: number })
// The ping is queued until the top-level `await init()` below resolves, so
// its ack proves init finished AND the message path is alive. The tab uses
// it to detect a worker whose module graph stalled (observed once on
// headless Chrome 146 + COOP/COEP) and rebuilds it — instead of hanging the
// fit forever.
// One fit request at a time: the tab's runFit() guards against overlap, so
// the reply always belongs to the last (and only in-flight) request.
import { init, fit_wav } from './wtefit.js';
await init();

self.onmessage = (e) => {
	if (e.data?.ping) {
		self.postMessage({ ok: true, ping: true, ms: 0 });
		return;
	}
	const { bytes, budget } = e.data;
	const t0 = Date.now();
	try {
		const json = fit_wav(bytes, budget);
		self.postMessage({ ok: true, json, ms: Date.now() - t0 });
	} catch (err) {
		self.postMessage({ ok: false, error: String(err?.message ?? err), ms: Date.now() - t0 });
	}
};
