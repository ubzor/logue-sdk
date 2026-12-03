//! wtefit-cli — native command-line front-end.
//!
//! Usage:
//!   wtefit-cli <file.wav> [--fast] [--time] [--diag-sym] [--diag-swap]
//!       [--seed N] [--out FILE]
//!       Fit one wav to a WaveConfig recipe. The JSON result (the fixed
//!       contract: version/source/points/config/metrics/budget/ms) goes to
//!       stdout, or to FILE with --out. A one-line summary goes to stderr.
//!       --diag-sym / --diag-swap print diagnostics to stderr and exit
//!       (REPORT §13); --diag-swap's CMA polish is capped by WTEFIT_CMA_EVALS.
//!
//!   wtefit-cli --render <recipe.json> [--frame N]
//!       Render a WaveConfig (the "config" object of a fit result — the bare
//!       WaveConfig JSON with name/sources/combine/modifiers/perSourceWarp/
//!       outputWarp). Output JSON (documented format, one object):
//!         {
//!           "points": 256,
//!           "frame": <N, default 0 — only the Noise seed depends on it>,
//!           "unquantized": [ <256 f64 — renderWave(config) as given> ],
//!           "quantized":   [ <256 f64 — renderWave with all params snapped
//!                            to the wire grids> ]
//!         }
//!       (f64 full precision — for the Rust<->JS mirror test.)
//!
//!   wtefit-cli --version

use std::fs;
use std::io::Write;

use wte_fit::fit::{Budget, FitOutput, FitTiming};
use wte_fit::mech::{self, RenderCfg};
use wte_fit::types::WaveConfig;

fn usage() -> ! {
    eprintln!(
        "usage: wtefit-cli <file.wav> [--fast] [--time] [--diag-sym] [--diag-swap]\n\
         \x20                             [--seed N] [--out FILE]\n\
         \x20      wtefit-cli --render <recipe.json> [--frame N] [--bench N]\n\
         \x20      wtefit-cli --version"
    );
    std::process::exit(1);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("wtefit-cli {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    // ---- --render mode ------------------------------------------------------
    if let Some(pos) = args.iter().position(|a| a == "--render") {
        let mut frame: u32 = 0;
        let mut bench: Option<u64> = None;
        let mut recipe: Option<String> = None;
        let mut i = pos + 1;
        while i < args.len() {
            match args[i].as_str() {
                "--frame" => {
                    i += 1;
                    frame = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(0);
                }
                "--bench" => {
                    // Render `iters` times (snapped cfg — the fitter's obj()
                    // cost) and print ns/render; calibrates render hot paths.
                    i += 1;
                    bench = args.get(i).and_then(|s| s.parse().ok());
                }
                s if s.starts_with('-') => {
                    eprintln!("unknown flag in --render mode: {s}");
                    usage();
                }
                s => {
                    if recipe.is_none() {
                        recipe = Some(s.to_string());
                    } else {
                        eprintln!("extra argument: {s}");
                        usage();
                    }
                }
            }
            i += 1;
        }
        let Some(path) = recipe else { usage() };
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("error: cannot read recipe '{path}': {e}");
                std::process::exit(2);
            }
        };
        let cfg: WaveConfig = match serde_json::from_str(&text) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("error: recipe JSON parse: {e}");
                std::process::exit(2);
            }
        };
        let rcfg: RenderCfg = match RenderCfg::from_wave(&cfg) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("error: bad config: {e}");
                std::process::exit(2);
            }
        };
        let points = wte_fit::types::EDITOR_POINTS;
        let mut unq = vec![0.0f64; points];
        let quantized_cfg = rcfg.snapped();
        let mut q = vec![0.0f64; points];
        if let Some(iters) = bench {
            // warm-up (table inits, branch predictor) then the timed loop
            for _ in 0..200 {
                mech::render(&quantized_cfg, points, frame, &mut q);
            }
            let t0 = std::time::Instant::now();
            let mut acc = 0.0f64;
            for _ in 0..iters {
                mech::render(&quantized_cfg, points, frame, &mut q);
                acc += q[0];
            }
            let ns = t0.elapsed().as_nanos() as f64 / iters as f64;
            eprintln!("[bench] {iters} renders of the snapped cfg: {ns:.0} ns/render (acc {acc})");
            return;
        }
        mech::render(&rcfg, points, frame, &mut unq);
        mech::render(&quantized_cfg, points, frame, &mut q);
        #[derive(serde::Serialize)]
        struct Out<'a> {
            points: usize,
            frame: u32,
            unquantized: &'a [f64],
            quantized: &'a [f64],
        }
        let json = serde_json::to_string_pretty(&Out {
            points,
            frame,
            unquantized: &unq,
            quantized: &q,
        })
        .unwrap();
        println!("{json}");
        return;
    }

    // ---- fit mode ------------------------------------------------------------
    let mut wav_path: Option<String> = None;
    let budget = Budget; // single budget ("precise" removed — REPORT §12)
    let mut seed: u64 = 12345;
    let mut out_path: Option<String> = None;
    let mut do_time = false;
    let mut diag_sym = false;
    let mut diag_swap = false;
    let mut diag_cos = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--fast" => {} // accepted no-op (single budget; old scripts)
            "--time" => do_time = true,
            "--diag-sym" => diag_sym = true,
            "--diag-swap" => diag_swap = true,
            "--diag-cos" => diag_cos = true,
            "--seed" => {
                i += 1;
                seed = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(seed);
            }
            "--out" => {
                i += 1;
                out_path = args.get(i).cloned();
            }
            s if s.starts_with('-') => {
                eprintln!("unknown flag: {s}");
                usage();
            }
            s => {
                if wav_path.is_none() {
                    wav_path = Some(s.to_string());
                }
            }
        }
        i += 1;
    }
    let Some(path) = wav_path else { usage() };
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("error: cannot read '{path}': {e}");
            std::process::exit(2);
        }
    };
    let source_name = path.rsplit('/').next().unwrap_or(&path).to_string();

    // ---- --diag-sym: skeleton vs full rms per symmetry combo -----------------
    if diag_sym {
        let rows = match wte_fit::fit::sym_diagnosis(&bytes, budget, seed) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(2);
            }
        };
        eprintln!(
            "[wtefit:diag-sym] {} ({}):",
            source_name, budget.name()
        );
        let mut line = String::new();
        for (inv, mir, s, f) in &rows {
            line.push_str(&format!("  i={inv} m={mir}: skel={s:.5} full={f:.5}   "));
        }
        eprintln!("{line}");
        return;
    }

    // ---- --diag-swap: nearest 1-swap skeleton recipes (E1 probe) ----------
    if diag_swap {
        let (cfg, rows) = match wte_fit::fit::swap_diagnosis(&bytes, budget, seed) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(2);
            }
        };
        // base rms (the target is re-resampled here — the diag returns the
        // config + rows only)
        let w = wte_fit::wav::parse(&bytes).unwrap();
        let target = wte_fit::resample::to_256(&w.samples);
        let rcfg = wte_fit::mech::RenderCfg::from_wave(&cfg).unwrap();
        let mut base = vec![0.0f64; wte_fit::types::EDITOR_POINTS];
        wte_fit::mech::render(&rcfg, wte_fit::types::EDITOR_POINTS, 0, &mut base);
        eprintln!(
            "[wtefit:diag-swap] {} ({}): base rms={:.5}",
            source_name,
            budget.name(),
            wte_fit::mech::rms_err(&target, &base)
        );
        for (s, ty, h, pre, post) in &rows {
            eprintln!(
                "  slot {s} <- {ty} h={h:.3}: pre={pre:.5} post={post:.5}"
            );
        }
        return;
    }

    // ---- --diag-cos: cosine-part skeleton rival (E2 probe) ----------------
    if diag_cos {
        let (skel_rms, ideal_rms, polish_rms) =
            match wte_fit::fit::cos_rival_diagnosis(&bytes, budget, seed) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("error: {e}");
                    std::process::exit(2);
                }
            };
        eprintln!(
            "[wtefit:diag-cos] {} ({}): skeleton-on-cos-part rms={:.5} | ideal additive (unclipped lower bound)={:.5} | CMA-polished skeleton={:.5}",
            source_name,
            budget.name(),
            skel_rms,
            ideal_rms,
            polish_rms
        );
        return;
    }

    let mut timing = if do_time {
        FitTiming::enabled()
    } else {
        FitTiming::disabled()
    };
    let result: Result<FitOutput, _> = wte_fit::fit::fit_bytes_timed(
        &bytes,
        Some(&source_name),
        budget,
        seed,
        &mut timing,
    );
    let out = match result {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };

    // one-line summary on stderr
    let c = &out.config;
    let srcs: Vec<String> = c
        .sources
        .iter()
        .filter(|s| s.enabled)
        .map(|s| {
            format!(
                "{} h={:.3} p={:.3} g={:.3} b={:.3}",
                s.type_name, s.harmonic, s.phase, s.gain, s.bias
            )
        })
        .collect();
    let ow: Vec<String> = c
        .output_warp
        .iter()
        .filter(|w| w.enabled)
        .map(|w| {
            let ps: Vec<String> = w
                .params
                .iter()
                .map(|(k, v)| {
                    let vs = match v {
                        wte_fit::types::ParamValue::Number(x) => format!("{x:.4}"),
                        wte_fit::types::ParamValue::Enum(s) => s.clone(),
                    };
                    format!("{k}={vs}")
                })
                .collect();
            format!("{}({})", w.type_name, ps.join(","))
        })
        .collect();
    let pw: Vec<String> = c
        .per_source_warp
        .iter()
        .enumerate()
        .flat_map(|(s, list)| {
            list.iter()
                .filter(|w| w.enabled)
                .map(move |w| {
                    let ps: Vec<String> = w
                        .params
                        .iter()
                        .map(|(k, v)| {
                            let vs = match v {
                                wte_fit::types::ParamValue::Number(x) => format!("{x:.4}"),
                                wte_fit::types::ParamValue::Enum(s) => s.clone(),
                            };
                            format!("{k}={vs}")
                        })
                        .collect();
                    format!("src{s}:{}({})", w.type_name, ps.join(","))
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let m = &out.metrics;
    eprintln!(
        "[wtefit] {} ({}): {} source(s) [{}] combine={} invert={} mirror={} out=[{}] psr=[{}] \
         rmsErr={:.4} maxErr={:.4} corr={:.4} targetRms={:.4} fitRms={:.4} ms={}",
        source_name,
        out.budget,
        srcs.len(),
        srcs.join(" | "),
        c.combine,
        c.modifiers.invert,
        c.modifiers.mirror,
        ow.join(" "),
        pw.join(" "),
        m.rms_err,
        m.max_err,
        m.corr,
        m.target_rms,
        m.fit_rms,
        out.ms
    );

    // --time: per-stage wall-clock breakdown (stderr; the JSON contract on
    // stdout/--out is unchanged).
    if do_time {
        let mut stages = serde_json::Map::new();
        for (name, ms) in &timing.stages {
            stages.insert((*name).to_string(), serde_json::json!(ms));
        }
        eprintln!(
            "[wtefit:time] {}",
            serde_json::json!({
                "ms": out.ms,
                "stages": stages,
                "cmaesEvals": timing.cmaes_evals,
            })
        );
    }

    let json = serde_json::to_string_pretty(&out).unwrap();
    match out_path {
        Some(p) => {
            let mut f = fs::File::create(&p).expect("create out file");
            f.write_all(json.as_bytes()).expect("write out file");
            eprintln!("[wtefit] wrote {p}");
        }
        None => println!("{json}"),
    }
}
