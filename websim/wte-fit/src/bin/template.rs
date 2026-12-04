// wtefit-template — the shared-mechanism (template) fit probe (REPORT §27).
//
// Fits every frame to the ANCHOR's FIXED layout (source types + warp
// stacks, the anchor's combine/modifiers), initializing the continuous
// params from the frame's own free fit where the source types match.
// Measures the quality cost of forcing one common mechanism across a
// 16-wave table — the premise wire-v5's inter-wave delta coding exploits.
//
// Usage:
//   wtefit-template <anchor.fit.json> [--opt <dir>] -- <frame.wav>...
//
//   <anchor.fit.json>   a FitOutput (any frame's free fit) — its config
//                       provides the shared layout.
//   --opt <dir>         optional dir of free fits <NN>.json (NN = the
//                       source index from the wav name, Roikat_5685_51.wav
//                       -> 51.json) — used to initialize each frame's
//                       params. Missing files: the anchor's own values.
//
// Writes <frame>.template.json (FitOutput-shaped: config + metrics) next to
// each input wav's --opt lookup? No: into --out <dir> (default .).
// Summary table (per-frame rms free vs template, rel deltas) on stderr.
use std::path::{Path, PathBuf};

use wte_fit::fit::template_fit;
use wte_fit::mech::{compute_metrics, render, rms_err, RenderCfg};
use wte_fit::resample::to_256;
use wte_fit::types::{WaveConfig, EDITOR_POINTS};
use wte_fit::wav::parse as wav_parse;

/// Minimal FitOutput-shaped reader: we only need `.config` (+ `.metrics`
/// for the free-fit comparison).
#[derive(serde::Deserialize)]
struct FitOutLite {
    #[serde(default)]
    config: Option<WaveConfig>,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut anchor_path: Option<&str> = None;
    let mut opt_dir: Option<PathBuf> = None;
    let mut out_dir = PathBuf::from(".");
    let mut frames: Vec<String> = vec![];
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--opt" => {
                i += 1;
                opt_dir = Some(PathBuf::from(&args[i]));
            }
            "--out" => {
                i += 1;
                out_dir = PathBuf::from(&args[i]);
            }
            "--" => {
                i += 1;
                frames = args[i..].iter().map(|s| s.clone()).collect();
                break;
            }
            other if other.ends_with(".json") && anchor_path.is_none() => {
                anchor_path = Some(other);
            }
            other if other.ends_with(".wav") => frames.push(other.to_string()),
            other => eprintln!("unknown arg: {other}"),
        }
        i += 1;
    }
    let anchor_path = match anchor_path {
        Some(p) => p.to_string(),
        None => {
            eprintln!("usage: wtefit-template <anchor.fit.json> [--opt <dir>] [--out <dir>] -- <frame.wav>...");
            std::process::exit(2);
        }
    };

    let anchor_json: std::fs::File = std::fs::File::open(&anchor_path).unwrap();
    let anchor: FitOutLite = serde_json::from_reader(anchor_json).unwrap();
    let anchor_cfg = anchor.config.expect("anchor has no config");
    let anchor_render = RenderCfg::from_wave(&anchor_cfg)
        .unwrap_or_else(|e| panic!("anchor config: {e}"));

    std::fs::create_dir_all(&out_dir).ok();
    let mut rows: Vec<(String, f64, f64, f64, Option<f64>)> = vec![]; // (name, tmpl_rms, tmpl_rel, tgt_rms, opt_rms)

    for f in &frames {
        let p = Path::new(f);
        let stem = p
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let idx = stem
            .rsplit('_')
            .next()
            .and_then(|s| s.strip_suffix(".wav"))
            .unwrap_or("");
        let bytes = std::fs::read(f).unwrap_or_else(|e| panic!("{f}: {e}"));
        let wav = wav_parse(&bytes).unwrap_or_else(|e| panic!("{f}: {e}"));
        let target = to_256(&wav.samples);

        // Optional free fit for this frame (param init + comparison).
        let opt_json = opt_dir
            .as_ref()
            .map(|d| d.join(format!("{idx}.json")));
        let opt_cfg = opt_json.and_then(|p| {
            let f = std::fs::File::open(p).ok()?;
            let j: FitOutLite = serde_json::from_reader(f).ok()?;
            j.config.and_then(|w| RenderCfg::from_wave(&w).ok())
        });

        let seed: u64 = 12345;
        let fitted = template_fit(&target, &anchor_render, opt_cfg.as_ref(), seed);

        let mut row = vec![0.0f64; EDITOR_POINTS];
        render(&fitted, EDITOR_POINTS, 0, &mut row);
        let m = compute_metrics(&target, &row);
        let rel = 100.0 * m.rms_err / m.target_rms.max(1e-12);

        let opt_rms = opt_cfg.as_ref().map(|c| {
            let mut r = vec![0.0f64; EDITOR_POINTS];
            render(c, EDITOR_POINTS, 0, &mut r);
            rms_err(&target, &r)
        });

        let out_cfg = wte_fit::fit::wave_config_from_render(&fitted, &format!("Template {stem}"));
        let out = serde_json::json!({
            "version": 1,
            "points": EDITOR_POINTS,
            "target": target.to_vec(),
            "config": out_cfg,
            "metrics": {
                "targetRms": m.target_rms,
                "fitRms": m.fit_rms,
                "rmsErr": m.rms_err,
                "maxErr": m.max_err,
                "corr": m.corr,
            },
        });
        std::fs::write(
            out_dir.join(format!("{idx}.template.json")),
            serde_json::to_string_pretty(&out).unwrap(),
        )
        .ok();

        let drel = opt_rms.map(|o| {
            let or = 100.0 * o / m.target_rms.max(1e-12);
            rel - or
        });
        let drel_s = drel
            .map(|d| format!("{d:+.2}"))
            .unwrap_or_else(|| "n/a".to_string());
        eprintln!("{stem}: tmpl rms {:.5} rel {rel:.2}% | free-fit delta {drel_s} pp", m.rms_err);
        rows.push((stem, m.rms_err, rel, m.target_rms, drel));
    }

    // Summary.
    let n = rows.len() as f64;
    let mean_rel: f64 = rows.iter().map(|r| r.2).sum::<f64>() / n.max(1.0);
    let deltas: Vec<f64> = rows.iter().filter_map(|r| r.4).collect();
    if !deltas.is_empty() {
        let md = deltas.iter().sum::<f64>() / deltas.len() as f64;
        let mx = deltas.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        eprintln!(
            "\nsummary: {} frames | mean template rel {mean_rel:.2}% | vs free fit: mean {md:+.2} pp, worst {mx:+.2} pp",
            rows.len()
        );
    }
}
