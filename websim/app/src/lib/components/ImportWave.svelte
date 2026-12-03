<!-- ImportWave — "Import Wave" tab: .wav upload (click the drop zone OR
     drag-n-drop a file onto it). The file is sent IMMEDIATELY to the WASM
     backend: raw bytes -> HEAPU8 at a malloc'ed offset -> the raw wasm export
     parseWavFrameImpl(data, len, out, cap) (drone-chain/wavimport.cc) parses
     the RIFF/WAVE header, downmixes to mono and returns a SINGLE waveform
     frame as float samples in [-1,+1] (even sample count). The frame is
     copied back out of shared linear memory and drawn on the LEFT 2D canvas
     (theme-aware, like the scope canvases: colors come from --iw-bg/--iw-fg
     CSS vars, refreshed on <html> data-theme changes).
     FIT: the raw .wav bytes can also be fed to the Rust fitter (wtefit wasm,
     static/wtefit/worker.js in a module Web Worker — synchronous fit_wav off
     the main thread). The fitted recipe is drawn on the RIGHT canvas
     (renderWave preview, live) and edited in the SourceEdit panel below.
     A .fit.json (the fitter's JSON contract) can be dropped instead of a
     .wav: it is validated and installed as the local recipe directly.
     LISTEN: "▶ Original / ▶ Fit / ▶ A/B" play the uploaded wave and the
     fitted recipe as periodic oscillators at a chosen pitch (offline
     AudioContext buffers via $lib/importWave/listen.ts — both sides go
     through the same linear-resampled 256-pt table path, so the ear
     compares the shapes; A/B alternates every 0.75 s). The "original"
     side is the FitOutput.target 256-frame (what the fitter approximated)
     when available, else the raw uploaded frame. The engine is not
     involved.
     IMPORTANT — the fit recipe is TAB-LOCAL STATE ONLY (a LocalRecipeStore,
     a $state mirror of the editor API for ONE recipe). Neither the imported
     frame nor the fitted/edited recipe ever touches the engine's 16x256
     wavetable: the global `editor` and the compressWteDoc/setWteDocument
     path are never called from this tab. -->
<script module>
	// ======================================================================
	// Fit worker — MODULE SCOPE, created once per page load.
	// ======================================================================
	// static/wtefit/worker.js (served verbatim by SvelteKit, no Vite
	// bundling) hosts the wasm fitter.
	//
	// WHY A BLOB SHIM: this page is cross-origin isolated (COOP same-origin +
	// COEP require-corp — required for the audio wasm's SharedArrayBuffer).
	// In Chrome a module worker whose ENTRY is a network URL fails to load on
	// such a page (empty onerror; the identical file loads fine on a page
	// without COOP/COEP — verified headless 146). The same module graph loads
	// fine when the entry is a BLOB. So the worker is created from a one-line
	// blob shim that imports the real script by ABSOLUTE URL (side effects:
	// worker.js's top-level `await init()` + `self.onmessage` take over the
	// blob worker's global scope). Absolute URL matters: everything below it
	// (worker.js -> './wtefit.js' -> wasm) then resolves against real
	// same-origin URLs, never against the blob: entry. The shim itself
	// resolves against document.baseURI, so it works in dev, build, and any
	// subpath base.
	//
	// WHY DOCUMENT-START CREATION + MODULE-SCOPE LIFETIME (once per page):
	// 1. In this headless Chrome 146 build a module worker created AFTER the
	//    drone-chain audio worker (WASM_WORKERS=1 + SHARED_MEMORY=1) has
	//    started silently LOSES its main→worker messages (verified: a ping
	//    posted to such a worker never dispatches — not to its own
	//    onmessage, not to any other listener; a worker created BEFORE the
	//    audio worker works for its entire lifetime, even after the audio is
	//    up). The audio worker is created while the app bundle bootstraps
	//    (wasm fetch + instantiate — a few ms on localhost), so even this
	//    file's module evaluation (lazy route load) is too late — verified.
	//    The ONLY position that deterministically precedes it is the
	//    inline classic <script> in <svelte:head> below: SSR puts it in
	//    <head>, where it runs during document parse, before the deferred
	//    module bundle even downloads. (Verified via the CDP equivalent:
	//    document-start worker ping-acked 0 ms after the audio was up;
	//    module-scope creation ~200 ms later never did.) In browsers
	//    without this bug the document-start worker is just a warm
	//    singleton.
	// 2. The worker's state lives in this module scope and outlives any
	//    unmount/remount of the component: it is never re-created
	//    (re-creation would always happen after the audio worker and
	//    re-trigger the bug). A remounted component reuses the live worker;
	//    every fit re-verifies it with a ping.
	//
	// Readiness / liveness handshake: a ping is answered by the worker only
	// AFTER its top-level `await init()` finished, so an ack proves module
	// graph + wasm init + the message path. ensureFitWorker() pings before
	// EVERY fit (a few ms on a live worker) and rebuilds once on failure —
	// a dead worker is detected in seconds and becomes a fitError, never a
	// hang.
	/** @type {Worker | null} */
	let fitWorker = null;
	/** @type {boolean} — true after onerror / failed verification */
	let fitWorkerDead = false;
	/** @type {Array<(ok: boolean) => void>} — ping waiters, FIFO, ≤1 in flight */
	let pingWaiters = [];
	/** @type {((msg: any) => void) | null} — fit-reply sink, installed by the instance */
	let fitReplyHandler = null;
	/** @type {((msg: string) => void) | null} — worker-error sink, installed by the instance */
	let fitErrorHandler = null;
	const PING_VERIFY_TIMEOUT = 2000; // re-verification of a live worker
	const PING_INIT_TIMEOUT = 15000; // initial / post-rebuild verification

	/** Wire message routing onto a raw worker and store it as the live one. */
	function adoptWorker(w) {
		w.onmessage = (e) => {
			if (e.data?.ping) {
				pingWaiters.shift()?.(true);
				return;
			}
			fitReplyHandler?.(e.data);
		};
		w.onerror = (e) => {
			fitWorkerDead = true;
			for (const wait of pingWaiters.splice(0)) wait(false);
			fitErrorHandler?.(e.message || 'fit-worker error');
		};
		fitWorker = w;
	}

	/** Build the blob-shim worker with its message routing. */
	function createFitWorker() {
		const shim = `import '${new URL('wtefit/worker.js', document.baseURI).href}';`;
		const w = new Worker(
			URL.createObjectURL(new Blob([shim], { type: 'text/javascript' })),
			{ type: 'module' }
		);
		adoptWorker(w);
		return w;
	}

	/** Post a ping; resolves true on ack, false on timeout / worker error. */
	function pingWorker(w, timeoutMs) {
		return new Promise((resolve) => {
			let settled = false;
			const finish = (ok) => {
				if (settled) return;
				settled = true;
				resolve(ok);
			};
			const to = setTimeout(() => finish(false), timeoutMs);
			pingWaiters.push((ok) => {
				clearTimeout(to);
				finish(ok);
			});
			w.postMessage({ ping: true });
		});
	}

	/**
	 * Ensure a live, ping-verified worker. Reuses the current one when it
	 * answers (re-verified on every call — the ack is the proof that the
	 * main→worker message path is alive, which is exactly what this Chrome
	 * build silently broke for late-created workers). Rebuilds once on
	 * failure; if the rebuild also fails, returns false and the caller
	 * surfaces a fitError (in the affected build a post-audio rebuild can
	 * never pass verification — an error is preferable to a hang).
	 */
	async function ensureFitWorker() {
		if (fitWorker && !fitWorkerDead) {
			if (await pingWorker(fitWorker, PING_VERIFY_TIMEOUT)) return true;
		}
		fitWorker?.terminate();
		fitWorkerDead = false;
		fitWorker = createFitWorker();
		const ok = await pingWorker(fitWorker, PING_INIT_TIMEOUT);
		if (!ok) fitWorkerDead = true;
		return ok;
	}

	// Adoption: the worker is CREATED by the inline classic <script> in this
	// component's <svelte:head> (runs during HTML parse — see "WHY DOCUMENT
	// START" in that script's comment; the CDP-equivalent was verified: a
	// document-start worker answers pings 0 ms after the audio is fully up,
	// while a module-evaluation worker made ~200 ms later never does).
	// Module scope only wires the routing on and starts the background
	// verification ping; if the inline worker is missing it creates one
	// itself (the fallback is too late in the affected build, but keeps
	// sane behavior everywhere else). SSR never runs this (no `window`).
	if (typeof window !== 'undefined') {
		const early = /** @type {Worker | null} */ (window.__fitWorkerEarly ?? null);
		if (early) {
			adoptWorker(early);
		} else if (typeof Worker !== 'undefined') {
			createFitWorker();
		}
		if (fitWorker) {
			void pingWorker(fitWorker, PING_INIT_TIMEOUT).then((ok) => {
				if (!ok) fitWorkerDead = true;
			});
		}
	}
</script>
<script>
	import { onMount } from 'svelte';
	import { audioReady } from '$lib/audio/glue-bridge';
	import { LocalRecipeStore } from '$lib/editor/local-recipe.svelte';
	import { COMBINE_MODES, SOURCE_TYPES, WARP_TYPES } from '$lib/editor/types';
	import { renderWave, EDITOR_POINTS } from '$lib/wavetable/render';
	import { LISTEN, playSegment, renderFrame } from '$lib/importWave/listen';
	import { ceilingPct, spanFloorPct } from '$lib/importWave/ceiling';
	import { singleWaveSeed, waveRawBits } from '$lib/editor/wte_compress';
	import SourceEdit from '$lib/components/SourceEdit.svelte';

	// Parser output cap (parseWavFrameImpl returns WAV_ERR_RANGE=-5 for files
	// with more samples than this).
	const MAX_SAMPLES = 16384;

	// Negative return codes from parseWavFrameImpl (see wavimport.cc header).
	const ERR = {
		'-1': 'не RIFF/WAVE файл (плохой заголовок)',
		'-2': 'в файле нет чанка fmt',
		'-3': 'неподдерживаемый формат — нужен PCM 8/16-bit или float 32-bit',
		'-4': 'в файле нет чанка data',
		'-5': 'число семплов вне диапазона (нужно 2..16384, чётное)',
	};

	let fileInput;
	let canvas;
	let canvasCtx = null;

	let dragging = $state(false);
	let busy = $state(false);
	let error = $state(''); // file load / parse errors
	let fileName = $state('');
	let fileRate = $state(0);
	let fileChannels = $state(0);
	let samples = $state(null); // Float32Array | null — the imported frame

	// ---- Fit pipeline (ALL tab-local; never reaches the engine) -------------
	let fitBytes = $state(null); // Uint8Array | null — raw .wav bytes (kept so
	// the fit can be re-run; a .fit.json load clears it — no bytes inside)
	let fitResult = $state(null); // parsed fit JSON: {version,source,points,config,metrics,budget,ms}
	let localStore = $state(null); // LocalRecipeStore | null — SourceEdit binds to it
	let fitting = $state(false);

	let fitElapsed = $state(0); // seconds (float), ticked by a 100 ms interval
	let fitError = $state('');

	// ---- A/B listen (ALL tab-local; offline buffers — never the engine) ----
	// Plays the uploaded wave vs the fitted recipe as periodic oscillators
	// (see $lib/importWave/listen.ts): both sides go through the same
	// linear-resampled 256-pt table path, so the ear compares the SHAPES.
	// A dedicated per-instance AudioContext (closed on unmount) — the
	// drone-chain engine and its wavetable are not involved at all.
	/** @type {'none' | 'orig' | 'fit' | 'ab'} */
	let playing = $state('none');
	let listenFreq = $state(220); // Hz — playback pitch
	let listenError = $state('');
	/** @type {AudioContext | null} */
	let audioCtx = null;
	/** @type {AudioBufferSourceNode[]} */
	let activeSources = [];
	/** @type {ReturnType<typeof setTimeout> | null} */
	let playTimer = null;

	// The fit worker itself lives in the module context above (see the
	// long comment there: blob shim, created once per page BEFORE the audio
	// worker exists, re-verified by ping before every fit, survives this
	// component's unmount/remount). This instance only routes the worker's
	// messages into its own fit-state — re-installed on (re)mount, so a
	// remounted component receives replies from the SAME live worker.
	fitReplyHandler = (msg) => {
		if (fitDone) {
			const done = fitDone;
			fitDone = null;
			done(msg);
		}
	};
	fitErrorHandler = (msg) => {
		if (fitDone) {
			const done = fitDone;
			fitDone = null;
			done({ ok: false, error: msg, ms: 0 });
		}
	};

	// Fit bookkeeping. Deliberately NOT $state — the UI reacts to
	// fitting/fitResult/fitError.
	let fitTimer = null;
	let fitStart = 0;
	let fitDone = null; // resolver for the single in-flight fit
	let fitPromise = null; // in-flight Promise (shared by repeated fitNow calls)

	// --------------------------------------------------------------------------
	// Fit JSON contract validation (see FitOutput in websim/wte-fit/src/fit.rs).
	// Returns { ok: true } or { ok: false, error: string }.
	// --------------------------------------------------------------------------
	function isWarpItem(w) {
		return !!w && typeof w === 'object'
			&& typeof w.id === 'string'
			&& typeof w.type === 'string' && WARP_TYPES.includes(w.type)
			&& typeof w.enabled === 'boolean'
			&& !!w.params && typeof w.params === 'object' && !Array.isArray(w.params);
	}
	function validateFitJson(obj) {
		if (!obj || typeof obj !== 'object') return { ok: false, error: '.fit.json: пустой или не объект' };
		if (obj.version !== 1) return { ok: false, error: `.fit.json: version=${obj.version ?? '?'} (нужно 1)` };
		const c = obj.config;
		if (!c || typeof c !== 'object') return { ok: false, error: '.fit.json: нет config' };
		if (typeof c.name !== 'string') return { ok: false, error: '.fit.json: config.name не строка' };
		if (!Array.isArray(c.sources) || c.sources.length < 1 || c.sources.length > 8) {
			return { ok: false, error: '.fit.json: config.sources — массив из 1..8' };
		}
		const nSrc = c.sources.length;
		for (let i = 0; i < nSrc; i++) {
			const s = c.sources[i];
			if (!s || typeof s !== 'object') return { ok: false, error: `.fit.json: sources[${i}] не объект` };
			if (typeof s.enabled !== 'boolean') return { ok: false, error: `.fit.json: sources[${i}].enabled не boolean` };
			if (typeof s.type !== 'string' || !SOURCE_TYPES.includes(s.type)) {
				return { ok: false, error: `.fit.json: sources[${i}].type="${s.type}" (нет в каталоге форм)` };
			}
			for (const k of ['harmonic', 'phase', 'gain', 'bias']) {
				if (typeof s[k] !== 'number' || !Number.isFinite(s[k])) {
					return { ok: false, error: `.fit.json: sources[${i}].${k} не число` };
				}
			}
		}
		if (typeof c.combine !== 'string' || !COMBINE_MODES.includes(c.combine)) {
			return { ok: false, error: `.fit.json: config.combine="${c.combine}" (нужно Sum/Multiply/Min/Max/AM/Wrap)` };
		}
		const m = c.modifiers;
		if (!m || typeof m !== 'object' || typeof m.invert !== 'boolean' || typeof m.mirror !== 'boolean') {
			return { ok: false, error: '.fit.json: config.modifiers{invert,mirror} отсутствует' };
		}
		if (!Array.isArray(c.perSourceWarp) || c.perSourceWarp.length !== nSrc) {
			return { ok: false, error: `.fit.json: config.perSourceWarp — массив из ${nSrc}` };
		}
		for (let i = 0; i < nSrc; i++) {
			if (!Array.isArray(c.perSourceWarp[i]) || !c.perSourceWarp[i].every(isWarpItem)) {
				return { ok: false, error: `.fit.json: perSourceWarp[${i}] содержит не-WarpItem` };
			}
		}
		if (!Array.isArray(c.outputWarp) || !c.outputWarp.every(isWarpItem)) {
			return { ok: false, error: '.fit.json: config.outputWarp — массив WarpItem' };
		}
		const met = obj.metrics;
		if (!met || typeof met !== 'object') return { ok: false, error: '.fit.json: нет metrics' };
		for (const k of ['targetRms', 'fitRms', 'rmsErr', 'maxErr', 'corr']) {
			if (typeof met[k] !== 'number' || !Number.isFinite(met[k])) {
				return { ok: false, error: `.fit.json: metrics.${k} не число` };
			}
		}
		// `target` (the 256-pt frame the fitter approximated) is ADDITIVE:
		// old .fit.json files lack it — the listen "original" side then falls
		// back to the raw uploaded frame.
		if (obj.target !== undefined) {
			if (!Array.isArray(obj.target) || obj.target.length !== 256 || !obj.target.every((x) => typeof x === 'number' && Number.isFinite(x))) {
				return { ok: false, error: '.fit.json: target — массив из 256 чисел' };
			}
		}
		return { ok: true };
	}

	// Install a VALIDATED fit result as the tab-local recipe: a fresh
	// LocalRecipeStore becomes the SINGLE owner of the config — SourceEdit
	// mutates it, and the fit-canvas derived reads it back FROM the store
	// (fitRow below). There is deliberately no second reference to the
	// config: Svelte 5 $state DEEP-COPIES an object graph on assignment, so
	// a separate `localRecipe = $state(config)` variable would be a divergent
	// copy that edits through the store never reach (verified against
	// svelte 5.58's proxy: two proxy trees over one object do not share
	// writes). The global editor / engine wavetable is untouched.
	function applyFit(obj) {
		const st = new LocalRecipeStore();
		st.setWave(obj.config);
		localStore = st;
		fitResult = obj;
		fitError = '';
	}

	// runFit() -> Promise resolving to the applied fit JSON (or null on
	// error — the message lands in fitError). Guards: no raw .wav bytes -> no
	// fit; an in-flight fit -> the SAME promise (re-entrant calls are safe).
	// Before sending, ensureFitWorker() (module scope) re-verifies the worker
	// with a ping and rebuilds once if needed; a worker that can't be made
	// live becomes a normal fitError, never a hang.
	async function runFit() {
		if (fitting && fitPromise) return fitPromise;
		if (!fitBytes) {
			fitError = 'нет загруженного .wav — для фита нужны сырые байты файла';
			return null;
		}
		fitError = '';
		fitting = true;
		fitStart = Date.now();
		fitElapsed = 0;
		fitTimer = setInterval(() => {
			fitElapsed = (Date.now() - fitStart) / 1000;
		}, 100);
		const p = new Promise((resolve) => {
			fitDone = (msg) => {
				if (fitTimer) {
					clearInterval(fitTimer);
					fitTimer = null;
				}
				fitting = false;
				fitPromise = null;
				if (msg && msg.ok) {
					let obj = null;
					let v = null;
					try {
						obj = JSON.parse(msg.json);
						v = validateFitJson(obj);
						if (v.ok) {
							applyFit(obj);
						} else {
							fitError = v.error;
						}
					} catch (err) {
						fitError = 'фиттер вернул не-JSON: ' + (err?.message ?? err);
					}
					resolve(obj && v && v.ok ? obj : null);
				} else {
					fitError = (msg && msg.error) || 'fit failed';
					resolve(null);
				}
			};
		});
		fitPromise = p;
		// Ensure a live, ping-verified worker (module scope). On failure the
		// error goes through fitDone — the regular error path (timer
		// cleared, fitError set, promise resolves null).
		let workerOk = false;
		try {
			workerOk = await ensureFitWorker();
		} catch {
			workerOk = false;
		}
		if (!workerOk) {
			fitDone({ ok: false, error: 'fit-worker не запустился (нет ответа на ping)', ms: 0 });
		} else if (fitDone && fitWorker) {
			// Live worker: send the fit. No transfer list — the ~1 KB byte
			// copy is negligible.
			fitWorker.postMessage({ bytes: fitBytes, budget: 'fast' });
		}
		return p;
	}

	// Send the file to the WASM backend and draw the result. `file` is the
	// File object from the <input> or the drop event. Two kinds:
	//   .wav  — raw bytes straight to parseWavFrameImpl (as before) + the
	//          bytes are kept in fitBytes for the fitter; any previous fit is
	//          invalidated (it belongs to the previous file).
	//   .json — a .fit.json (the fitter's JSON contract): parsed, validated,
	//          installed as the local recipe (no wasm fit — recipe is done).
	async function loadFile(file) {
		if (!file || busy) return;
		fileName = file.name;
		error = '';
		fitError = '';
		busy = true;
		try {
			const isJson = /\.json$/i.test(file.name)
				|| file.type === 'application/json' || file.type === 'text/json';
			if (isJson) {
				const text = await file.text();
				let obj;
				try {
					obj = JSON.parse(text);
				} catch (e) {
					error = 'не JSON: ' + (e?.message ?? e);
					return;
				}
				const v = validateFitJson(obj);
				if (!v.ok) {
					fitError = v.error;
					return;
				}
				// No wav bytes ride along in a .fit.json -> can't re-fit.
				fitBytes = null;
				// The left canvas keeps the last loaded .wav (if any).
				applyFit(obj);
				return;
			}
			// WAV path.
			samples = null;
			fitBytes = new Uint8Array(await file.arrayBuffer());
			// Invalidate a previous fit — it belongs to the previous file.
			fitResult = null;
			localStore = null;
			const buf = fitBytes;
			// The raw-export route (NOT embind): the bytes must land in the
			// wasm linear memory, exactly like the WTE document packet in
			// store.svelte.ts. audioReady resolves once the glue has
			// published wasmExports + HEAPU8 (it does on load, no gesture
			// needed — same guarantee the morph poll in +page.svelte uses).
			const { wasmExports, HEAPU8 } = await audioReady;
			const fn = wasmExports?.parseWavFrameImpl;
			const malloc = wasmExports?.malloc;
			const free = wasmExports?.free;
			if (typeof fn !== 'function' || typeof malloc !== 'function' || !HEAPU8) {
				throw new Error('wasm-движок не готов (нет parseWavFrameImpl/malloc/HEAPU8)');
			}
			const inPtr = malloc(buf.byteLength);
			const outPtr = malloc(MAX_SAMPLES * 4);
			let n = 0;
			try {
				HEAPU8.set(buf, inPtr);
				n = fn(inPtr, buf.byteLength, outPtr, MAX_SAMPLES);
			} finally {
				if (typeof free === 'function') {
					free(inPtr);
					free(outPtr);
				}
			}
			if (n > 0) {
				// Copy the frame out of shared memory into a plain JS array
				// (HEAPU8.buffer IS the wasm memory ArrayBuffer).
				const out = new Float32Array(n);
				out.set(new Float32Array(HEAPU8.buffer, outPtr, n));
				samples = out;
				fileRate = wasmExports.getWavFrameRate ? wasmExports.getWavFrameRate() : 0;
				fileChannels = wasmExports.getWavFrameChannels
					? wasmExports.getWavFrameChannels()
					: 0;
			} else {
				error = ERR[String(n)] ?? `ошибка парсера (${n})`;
			}
		} catch (e) {
			error = e?.message ?? String(e);
		} finally {
			busy = false;
		}
	}

	// The ONE canvas (it doubles as the drop zone): background + center zero
	// line + up to two overlaid traces — the ORIGINAL uploaded frame in
	// --iw-fg (theme-aware, the color it always had) and the FIT (local
	// recipe, 256-pt renderWave) in --iw-fit (white). Colors come from the
	// CSS vars on the canvas element, read at draw time (theme-aware,
	// mirrors the scope pattern in core.ts). `text`/`text2` draw centered
	// placeholder lines instead of traces (empty / busy states).
	function drawMerged(el, ctx, orig, fit, w, h, text, text2) {
		if (!ctx || !el) return;
		const s = getComputedStyle(el);
		const bg = s.getPropertyValue('--iw-bg').trim() || '#fff';
		const fg = s.getPropertyValue('--iw-fg').trim() || '#000';
		const fitc = s.getPropertyValue('--iw-fit').trim() || '#fff';
		ctx.fillStyle = bg;
		ctx.fillRect(0, 0, w, h);
		// Center (zero) line.
		ctx.globalAlpha = 0.25;
		ctx.strokeStyle = fg;
		ctx.lineWidth = 1;
		ctx.beginPath();
		ctx.moveTo(0, h / 2 + 0.5);
		ctx.lineTo(w, h / 2 + 0.5);
		ctx.stroke();
		ctx.globalAlpha = 1;
		if (text) {
			ctx.fillStyle = fg;
			ctx.textAlign = 'center';
			ctx.textBaseline = 'middle';
			ctx.globalAlpha = 0.5;
			ctx.font = '12px sans-serif';
			ctx.fillText(text, w / 2, h / 2 - (text2 ? 8 : 0));
			if (text2) {
				ctx.globalAlpha = 0.35;
				ctx.font = '10px sans-serif';
				ctx.fillText(text2, w / 2, h / 2 + 10);
			}
			ctx.globalAlpha = 1;
			ctx.textAlign = 'start';
			ctx.textBaseline = 'alphabetic';
			return;
		}
		const trace = (row, color) => {
			const n = row.length;
			const pad = 4;
			const amp = h / 2 - pad;
			const dx = w / (n - 1);
			ctx.lineWidth = 1.5;
			ctx.strokeStyle = color;
			ctx.beginPath();
			for (let i = 0; i < n; i++) {
				const x = i * dx;
				let y = h / 2 - row[i] * amp;
				if (y < 0) y = 0;
				if (y > h) y = h;
				if (i === 0) ctx.moveTo(x, y);
				else ctx.lineTo(x, y);
			}
			ctx.stroke();
		};
		if (orig && orig.length > 1) trace(orig, fg); // original (below)
		if (fit && fit.length > 1) trace(fit, fitc); // fit (on top, white)
	}

	// The single merged canvas. Empty -> hint text (the canvas IS the drop
	// zone), busy -> «Анализ файла…», else the original trace and, when a
	// fit exists, the white fit trace over it.
	function draw() {
		const el = canvas;
		const w = el?.width ?? 640;
		const h = el?.height ?? 160;
		let text = null;
		let text2 = null;
		if (busy) {
			text = 'Анализ файла…';
		} else if (!samples) {
			text = 'Перетащите .wav сюда или нажмите для выбора';
			text2 = '.wav (один период волны) или .fit.json (рецепт фиттера)';
		}
		drawMerged(canvas, canvasCtx, samples, fitRow, w, h, text, text2);
	}

	// The fitted recipe rendered live (256 pt). Edits in SourceEdit mutate
	// localStore.waves in place and bump localStore.revision (every store
	// method ends with a bump), so this $derived re-runs and the canvas
	// repaints — the same pattern as wteTable in +page.svelte. The wave is
	// read FROM the store on every run (never from a separately captured
	// reference — see applyFit: $state deep-copies, so a second reference
	// would be a stale divergent copy). The global editor is never touched.
	const fitRow = $derived.by(() => {
		const r = localStore ? localStore.revision : -1;
		void r;
		const w = localStore ? localStore.waves[0] : null;
		return w ? renderWave(w, EDITOR_POINTS, 0) : null;
	});

	// «Механизм ограничен: N%» — the share of the residual (target − fit)
	// power in harmonics the WTE mechanism cannot produce at all (sine k≥32,
	// cosine k≥17 — see $lib/importWave/ceiling.ts). A HIGH value means the
	// remaining error is structurally unremovable (the optimizer did its
	// job; the mechanism's harmonic reach is the limit). Shown only once a
	// fit exists AND the live local recipe is rendered (fitRow).
	const ceiling = $derived.by(() => {
		const t = fitResult ? fitResult.target : null;
		const f = fitRow;
		return t && f && t.length === f.length ? ceilingPct(t, f) : null;
	});

	// «пол X%» — the mechanism's full-span floor (best rms any 32-partial
	// additive structure could reach, as % of the target rms — see
	// spanFloorPct). Compares against `rel`: rel ≈ floor → the mechanism is
	// the limit; rel ≫ floor → the optimizer hasn't found the recipe yet.
	// Depends only on fitResult.target — recomputed on fit apply, not on
	// local-recipe edits.
	const floor = $derived.by(() => {
		const t = fitResult ? fitResult.target : null;
		return t ? spanFloorPct(t) : null;
	});

	// «сид N B» — how much of the DEVICE packet ("сид" = the WTE wire v3
	// packet: 11-byte header + raw-deflate compact stream) this wave
	// occupies: the local recipe as wave 0 of a 16-wave document, the other
	// 15 waves empty (sc=0). LIVE: recomputed on every local-recipe mutation
	// (fit apply, .fit.json load, +Add/− voice, sliders, warps) via the
	// localStore revision — the same pattern as fitRow. The raw
	// (uncompressed) recipe size and the full packet hex ride along in the
	// badge's title.
	const seed = $derived.by(() => {
		const r = localStore ? localStore.revision : -1;
		void r;
		const w = localStore ? localStore.waves[0] : null;
		if (!w || !w.sources || w.sources.length === 0) return null;
		try {
			const pkt = singleWaveSeed(w);
			let hex = '';
			for (let i = 0; i < pkt.length; i++)
				hex += pkt[i].toString(16).padStart(2, '0');
			return {
				bytes: pkt.length,
				title:
					`Сколько волна займёт в пакете для устройства («сид», wire v3): 11-байтовый заголовок + deflate; волна — слот 0 из 16 (остальные пусты).\n` +
					`Сырой размер рецепта (без заголовка/deflate): ${waveRawBits(w)} бит.\n` +
					`Пакет (hex): ${hex}`,
			};
		} catch {
			return null; // the packed editor model can't produce an unencodable wave — stay quiet
		}
	});

	$effect(() => {
		void samples;
		void busy;
		void fitRow;
		draw();
	});

	// ---- A/B listen frames + transport -------------------------------------
	// ORIGINAL side: prefer the 256-pt target the fitter actually approximated
	// (FitOutput.target, natural space); fall back to the raw uploaded frame
	// (what the canvas shows) when no fit with a target is present.
	// FIT side: the live local recipe, 256 pts — the same frame that would be
	// stored in the engine wavetable. Both are read fresh on every run
	// (fitRow/fitResult are the single owners — see applyFit's deep-copy note).
	const origFrame = $derived.by(() => {
		const t = fitResult?.target;
		if (Array.isArray(t) && t.length === EDITOR_POINTS) return Float32Array.from(t);
		return samples;
	});
	const fitFrame = $derived.by(() => {
		const row = fitRow;
		return row ? Float32Array.from(row) : null;
	});

	/** Stop everything that is scheduled to play and reset the transport. */
	function stopListen() {
		for (const s of activeSources) {
			try {
				s.stop();
			} catch {
				// already stopped — fine
			}
		}
		activeSources = [];
		if (playTimer) {
			clearTimeout(playTimer);
			playTimer = null;
		}
		if (playing !== 'none') playing = 'none';
	}

	/**
	 * Play one side (or A/B) of the listen comparison. `kind==='orig'|'fit'`
	 * plays that side solo for LISTEN.soloSeconds; `'ab'` alternates the two
	 * sides every LISTEN.abCycleSeconds for LISTEN.abCycles cycles (~6 s).
	 * Re-clicking the active kind stops (toggle). All nodes are scheduled
	 * with explicit start/stop times — no timers drive the audio, the timer
	 * below only resets `playing` for the UI.
	 * @param {'orig' | 'fit' | 'ab'} kind
	 */
	async function playListen(kind) {
		if (playing === kind) {
			stopListen();
			return;
		}
		stopListen();
		listenError = '';
		const orig = origFrame;
		const fit = fitFrame;
		const missing = kind === 'orig' ? !orig : kind === 'fit' ? !fit : !orig || !fit;
		if (missing) {
			listenError = kind === 'ab' ? 'A/B: нужны и волна, и фит' : 'нет данных для прослушивания';
			return;
		}
		try {
			audioCtx ??= new AudioContext();
			if (audioCtx.state === 'suspended') await audioCtx.resume();
		} catch (e) {
			listenError = 'AudioContext: ' + (e?.message ?? e);
			return;
		}
		const ctx = audioCtx;
		const t0 = ctx.currentTime + 0.06;
		const seg = kind === 'ab' ? LISTEN.abCycleSeconds : LISTEN.soloSeconds;
		const nSeg = kind === 'ab' ? LISTEN.abCycles * 2 : 1;
		for (let i = 0; i < nSeg; i++) {
			const frame = kind === 'ab' ? (i % 2 === 0 ? orig : fit) : kind === 'orig' ? orig : fit;
			activeSources.push(playSegment(ctx, frame, listenFreq, seg, LISTEN.gain, t0 + i * seg));
		}
		playing = kind;
		playTimer = setTimeout(() => stopListen(), (t0 - ctx.currentTime) * 1000 + nSeg * seg * 1000 + 150);
	}

	// Metric badge formatting (fitResult.metrics are raw floats).
	function fmtMetric(x) {
		const v = Number(x);
		if (!Number.isFinite(v)) return String(x);
		return Math.abs(v) < 0.01 && v !== 0 ? v.toFixed(4) : v.toFixed(3);
	}
	function fmtMs(ms) {
		const v = Number(ms);
		return Number.isFinite(v) && v >= 1000 ? (v / 1000).toFixed(2) + 's' : v + 'ms';
	}

	onMount(() => {
		canvasCtx = canvas?.getContext('2d') ?? null;
		draw();
		// Re-paint on theme switch (same MutationObserver pattern as the
		// scope canvases in core.ts).
		const observer = new MutationObserver(() => {
			draw();
		});
		observer.observe(document.documentElement, {
			attributes: true,
			attributeFilter: ['data-theme'],
		});
		return () => {
			observer.disconnect();
			// Stop the A/B transport and release the per-instance AudioContext.
			stopListen();
			audioCtx?.close().catch(() => {});
			audioCtx = null;
		};
	});

	// Debug hook (like window.__wvt3d in WaveTableView3D): lets the console /
	// Playwright feed a byte array straight into the import pipeline, kick
	// the fitter, and drive the A/B listen. loadFile(file) -> Promise
	// (resolves once the file is processed); fitNow() -> Promise
	// resolving to the applied fit JSON (null on error — see fitError / the
	// ✕ badge in the DOM); listen('orig'|'fit'|'ab') -> Promise; renderFrame
	// is the PURE listen renderer (headless tests compare it sample-for-
	// sample against a reference implementation).
	if (typeof window !== 'undefined') {
		window.__importWave = {
			loadFile,
			fitNow: () => runFit(),
			listen: (kind = 'ab') => playListen(kind),
			/** Current transport state — 'none' | 'orig' | 'fit' | 'ab' (smoke tests). */
			playing: () => playing,
			renderFrame,
			LISTEN,
		};
	}

	function onDrop(e) {
		e.preventDefault();
		dragging = false;
		const f = e.dataTransfer?.files?.[0];
		if (f) void loadFile(f);
	}
	function onDragLeave(e) {
		// Ignore drags over child elements (only clear when leaving the zone).
		if (!e.currentTarget.contains(e.relatedTarget)) dragging = false;
	}
</script>

	<!-- Fit-worker bootstrap (see <script module> above for the full
	     rationale). This classic script runs DURING HTML parse — SSR places
	     it in <head> — i.e. before the deferred app bundle and therefore
	     before the drone-chain audio worker exists. It creates the worker
	     once and parks it on window; the component's module scope adopts it.
	     Idempotent + self-guarding: a failed creation yields null and the
	     module scope falls back to its own (late) creation. -->
	<svelte:head>
		<script>
			window.__fitWorkerEarly =
				window.__fitWorkerEarly ||
				(function () {
					try {
						var shim =
							"import '" +
							new URL('wtefit/worker.js', document.baseURI).href +
							"';";
						return new Worker(
							URL.createObjectURL(new Blob([shim], { type: 'text/javascript' })),
							{ type: 'module' }
						);
					} catch (err) {
						return null;
					}
				})();
		</script>
	</svelte:head>

<div class="flex flex-col gap-3 iw">
	<!-- Header -->
	<div class="flex items-center gap-3 flex-wrap">
		<span class="text-sm font-semibold tracking-wide">Import Wave</span>
		<span class="badge badge-soft badge-primary badge-sm font-mono text-xs">
			.wav → 1 frame
		</span>
		<span class="badge badge-soft badge-sm text-xs" title="The fitted recipe lives in this tab only (LocalRecipeStore); the engine wavetable is untouched.">
			fit → local recipe
		</span>
	</div>

	<div class="card p-3 flex flex-col gap-3 w-fit">
		<!-- The canvas IS the drop zone: click opens the file dialog,
		     drag-n-drop works straight onto the graph (highlight via
		     .iw-drop--drag). Accepts .wav (parse + keep bytes for
		     fitting) and .fit.json (validated fitter output, installed as
		     the local recipe). One canvas, two overlaid traces: the
		     ORIGINAL upload in --iw-fg (theme-aware, its old color) and
		     the FIT (live local recipe, redrawn on every localStore
		     revision) in --iw-fit (white, on top). The empty/busy hint
		     is drawn onto the canvas itself. -->
		<div
			class="iw-drop"
			class:iw-drop--drag={dragging}
			role="button"
			aria-label="Загрузить .wav или .fit.json файл"
			tabindex="0"
			onclick={() => fileInput?.click()}
			onkeydown={(e) => {
				if (e.key === 'Enter' || e.key === ' ') fileInput?.click();
			}}
			ondragover={(e) => {
				e.preventDefault();
				e.dataTransfer.dropEffect = 'copy';
				dragging = true;
			}}
			ondragleave={onDragLeave}
			ondrop={onDrop}
		>
			<span class="iw-canvas-lbl">
				Waveform (original <span style="color: var(--iw-fg); font-weight: 700;">—</span> / fit
				<span style="color: var(--iw-fit, #fff); font-weight: 700;">—</span>)
			</span>
			<canvas bind:this={canvas} class="iw-canvas" width="640" height="160"></canvas>
			<span class="iw-canvas-sub">
				один период волны · PCM 8/16-bit или float 32-bit · ≤ 16384 семпла · или .fit.json (рецепт фиттера)
			</span>
		</div>
		<input
			bind:this={fileInput}
			type="file"
			accept=".wav,.json,audio/wav,audio/x-wav,audio/wave,application/json"
			class="hidden"
			onchange={(e) => {
				const f = e.target.files?.[0];
				if (f) void loadFile(f);
				e.target.value = ''; // allow re-selecting the same file
			}}
		/>

		<!-- Fit control: single budget (the old fast/precise select was
		     removed — REPORT §12; ≈1.5–6 min in the browser — stage 2:
		     most frames now fit with 5-8 voices, which takes longer).
		     Disabled until a .wav is loaded (fitBytes) or while a fit is
		     in flight; the badge shows the elapsed seconds (100 ms
		     interval). -->
		<div class="flex items-center gap-2 flex-wrap text-xs">
			<button
				type="button"
				class="btn btn-primary btn-xs"
				disabled={!fitBytes || fitting}
				onclick={() => void runFit()}
				title="Fit the loaded .wav into a WaveConfig recipe (Rust fitter in a Web Worker, ≈1.5–6 min — most frames now use 5-8 voices; quiet frames are faster; result is tab-local only)"
			>
				Fit
			</button>
			{#if fitting}
				<span class="badge badge-soft badge-sm font-mono">…{fitElapsed.toFixed(1)}s</span>
			{/if}
		</div>

		<!-- Status / info row -->
		<div class="flex items-center gap-2 flex-wrap text-xs">
			{#if error}
				<span class="iw-error">✕ {error}</span>
			{/if}
			{#if fitError}
				<span class="iw-error">✕ {fitError}</span>
			{/if}
			{#if samples}
				{#if fileName}
					<span class="badge badge-soft badge-primary badge-sm font-mono">{fileName}</span>
				{/if}
				<span class="badge badge-soft badge-sm font-mono">{fileRate} Hz</span>
				<span class="badge badge-soft badge-sm font-mono">
					{fileChannels} ch{fileChannels > 1 ? ' → mono' : ''}
				</span>
				<span class="badge badge-soft badge-sm font-mono">{samples.length} samples</span>
			{/if}
			{#if fitResult}
				{#if fitResult.source}
					<span class="badge badge-soft badge-primary badge-sm font-mono">{fitResult.source}</span>
				{/if}
				<span class="badge badge-soft badge-sm font-mono" title="RMS error between target and fit">
					rmsErr {fmtMetric(fitResult.metrics.rmsErr)}
				</span>
				{#if fitResult.metrics.targetRms > 0}
					<span
						class="badge badge-soft badge-sm font-mono"
						title="RMS error relative to the target's RMS — 1% is an excellent fit, >5% is «примерно»"
					>
						rel {(fitResult.metrics.rmsErr / fitResult.metrics.targetRms * 100).toFixed(1)}%
					</span>
				{/if}
				<span class="badge badge-soft badge-sm font-mono" title="Max sample error">
					maxErr {fmtMetric(fitResult.metrics.maxErr)}
				</span>
				<span class="badge badge-soft badge-sm font-mono" title="Correlation">
					corr {fitResult.metrics.corr.toFixed(4)}
				</span>
				{#if ceiling != null && ceiling >= 5}
					<span
						class="badge badge-soft badge-warning badge-sm font-mono"
						title="Доля мощности остатка (target − fit) в гармониках, которые механизм WTE не воспроизводит в принципе (sin k≥32 + cos k≥17): эта часть ошибки не уйдёт даже при идеальной оптимизации — дальше помогает только расширение каталога (больше гармоник/форм)."
					>
						механизм ограничен: {ceiling.toFixed(0)}%
					</span>
				{/if}
				{#if (fitResult.metrics.targetClippedPct ?? 0) > 0}
					<span
						class="badge badge-soft badge-sm font-mono"
						title="Доля сэмплов ЦЕЛИ на/за порогом клипа (|x| ≥ 0.999): клипнутая цель не совпадает с фитом точно, это ограничение самого файла."
					>
						clip цель {fitResult.metrics.targetClippedPct.toFixed(1)}%
					</span>
				{/if}
				{#if (fitResult.metrics.fitClippedPct ?? 0) > 0}
					<span
						class="badge badge-soft badge-warning badge-sm font-mono"
						title="Доля сэмплов ФИТА на/за порогом клипа (|x| ≥ 0.999): рецепт упирается в выходной клип — громкость/драйв можно сжать."
					>
						clip фит {fitResult.metrics.fitClippedPct.toFixed(1)}%
					</span>
				{/if}
				{#if floor != null && fitResult.metrics.targetRms > 0}
					<span
						class="badge badge-soft badge-sm font-mono"
						title="Пол механизма: лучший rms (в % от rms цели), который могла бы дать идеальная структура «8 источников (топ-8 косинусов k≤16 по мощности) + аддитивные синусы 1..31 + DC». Сравните с rel: если rel ≈ полу — упёрлись в механизм, дальше помогает только расширение каталога; если rel заметно выше пола — рецепт ещё можно найти (поиск не дошёл, не механизм)."
					>
						пол {floor.toFixed(1)}%
					</span>
				{/if}
				<span class="badge badge-soft badge-sm font-mono" title="Fitter wall time">
					{fmtMs(fitResult.ms)}
				</span>
				<span class="badge badge-soft badge-warning badge-sm">
					локальный рецепт — wavetable не меняется
				</span>
			{/if}
			{#if !samples && !fitResult && !busy}
				<span class="opacity-50">Волна появится здесь</span>
			{/if}
		</div>

		<!-- Listen: A/B compare the uploaded wave vs the fitted recipe BY
		     EAR. Both sides play as periodic oscillators at the chosen
		     pitch — offline AudioBuffers only (see listen.ts), the engine
		     and its wavetable are not involved. Re-click the ACTIVE button
		     to stop early; otherwise playback auto-stops (~4 s solo /
		     ~6 s A/B). -->
		<div class="flex items-center gap-2 flex-wrap text-xs">
			<span class="iw-canvas-lbl">Слушать</span>
			<button
				type="button"
				class="btn btn-xs"
				class:btn-primary={playing === 'orig'}
				disabled={!origFrame}
				onclick={() => void playListen('orig')}
				title="Проиграть загруженную волну как циклический осциллятор (если фит есть — тот 256-фрейм, что он аппроксимировал)"
			>
				{playing === 'orig' ? '■' : '▶'} Original
			</button>
			<button
				type="button"
				class="btn btn-xs"
				class:btn-primary={playing === 'fit'}
				disabled={!fitFrame}
				onclick={() => void playListen('fit')}
				title="Проиграть фит/локальный рецепт как циклический осциллятор"
			>
				{playing === 'fit' ? '■' : '▶'} Fit
			</button>
			<button
				type="button"
				class="btn btn-xs"
				class:btn-primary={playing === 'ab'}
				disabled={!origFrame || !fitFrame}
				onclick={() => void playListen('ab')}
				title="Чередовать Original/Fit каждые 0.75 c — ухо слышит РАЗНИЦУ гораздо лучше, чем две статичные записи"
			>
				{playing === 'ab' ? '■' : '▶'} A/B
			</button>
			<select class="select select-xs" bind:value={listenFreq} title="Высота проигрывания (Гц)">
				<option value={55}>55 Hz</option>
				<option value={110}>110 Hz</option>
				<option value={220}>220 Hz</option>
				<option value={440}>440 Hz</option>
				<option value={880}>880 Hz</option>
			</select>
			{#if playing !== 'none'}
				<span class="badge badge-soft badge-primary badge-sm font-mono" title="Стоп — повторный клик по активной кнопке">
					▶ {playing === 'orig' ? 'original' : playing === 'fit' ? 'fit' : 'A/B'} · {listenFreq} Hz
				</span>
			{/if}
			{#if listenError}
				<span class="iw-error">✕ {listenError}</span>
			{/if}
		</div>

		<!-- Local recipe editor: the SAME SourceEdit as the Wavetable tab,
		     but bound to the tab-local LocalRecipeStore — mutations here
		     never reach the global editor or the engine. -->
		{#if localStore}
			<div class="iw-editor">
				{#if seed}
					<div class="iw-seed">
						<span
							class="badge badge-soft badge-sm font-mono"
							title={seed.title}
						>
							сид {seed.bytes} B
						</span>
					</div>
				{/if}
				<SourceEdit active={0} store={localStore} />
			</div>
		{:else}
			<p class="text-xs opacity-50">
				Загрузите .wav и нажмите Fit (или перетащите .fit.json) — рецепт будет
				отрисован справа и отредактируется здесь, без изменения wavetable движка.
			</p>
		{/if}
	</div>
</div>

<style>
	.iw-canvas {
		/* Theme-aware drawing colors (mirrors .scope-canvas in app.css): the
		 * JS reads these vars at draw time and repaints on data-theme change.
		 * --iw-fit: the FIT trace color (white on the original). */
		--iw-bg: var(--color-base-100);
		--iw-fg: var(--color-primary);
		--iw-fit: #fff;
		width: 640px;
		height: 160px;
		display: block;
		background: var(--iw-bg);
	}

	.iw-canvas-lbl {
		font-size: 10px;
		text-transform: uppercase;
		letter-spacing: 0.05em;
		opacity: 0.6;
	}

	.iw-canvas-sub {
		font-size: 10px;
		opacity: 0.5;
	}

	/* «сид» badge row — sits directly above the source cards (the user's
	   "перед sources"): how much of the device packet this wave occupies. */
	.iw-seed {
		margin-bottom: 0.375rem;
	}

	/* The SourceEdit panel wants a row of 5 columns — keep it usable even
	   when the canvases above have wrapped on a narrow viewport. */
	.iw-editor {
		min-width: min(1080px, 100vw);
	}

	.iw-drop {
		/* The canvas wrapper IS the drop zone: the dashed border hugs the
		   graph (label + canvas + subcaption), hover/drag highlight it. */
		border: 1px dashed color-mix(in srgb, var(--color-neutral) 55%, transparent);
		border-radius: var(--radius-field, 0.5rem);
		padding: 6px 8px;
		display: flex;
		flex-direction: column;
		gap: 4px;
		align-items: flex-start;
		cursor: pointer;
		transition:
			border-color 0.15s ease,
			background-color 0.15s ease;
	}
	.iw-drop:hover {
		border-color: var(--color-primary);
	}
	.iw-drop--drag {
		border-color: var(--color-primary);
		background: color-mix(in srgb, var(--color-primary) 10%, transparent);
	}
	.iw-error {
		color: var(--color-error, #d33);
	}
</style>
