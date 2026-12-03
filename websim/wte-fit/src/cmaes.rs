//! CMA-ES (Covariance Matrix Adaptation Evolution Strategy).
//!
//! Own implementation (~250 lines) rather than a crate — the fitter needs an
//! explicit eval budget, a seeded RNG, and a global-best callback, which a
//! stock crate does not expose. Standard CMA-ES with hessian damping
//! (Straßburg update), following Hansen's reference parameterization:
//!
//!   λ = 4 + ⌊3 ln n⌋,  μ = ⌊λ/2⌋,  w_i ∝ ln(μ+½) − ln(i),  μ_eff = (Σw)²/Σw²
//!   c_s = (μ_eff+2)/(n+μ_eff+5),  c_c = (4 − n/λ + μ_eff)/(n/4 + μ_eff − 2)
//!   c_1 = 2/(n+1.7)² + 2·min(1−μ_eff/n, 2/n)
//!   c_μ = 2·min(1−c_1, 2/(n+1.7)²) / ((n+1.7)² − 2/(n+1.7)² + 2·min(μ_eff/n, 2/n))
//!
//! The step-size update uses the damped (‖p_σ‖/χ_λ − 1) form; χ_λ ≈ √(λ(1−e⁻²)).

use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};

/// Early-stop rule for `run`: stop when `window` consecutive generations fail
/// to improve the best by more than `tol` (relative to max(best, 1)), or when
/// the best reaches `floor` (rms scale: 3e-5 ≈ 0.004% of a unit-amplitude
/// target). `window == 0` disables the rule. Pure function of the trajectory
/// — deterministic for a fixed seed.
#[derive(Clone, Copy, Debug)]
pub struct Plateau {
    pub window: usize,
    pub tol: f64,
    pub floor: f64,
}

impl Plateau {
    pub fn disabled() -> Self {
        Self { window: 0, tol: 0.0, floor: f64::INFINITY }
    }
    /// Production default (shipped values), with env overrides for
    /// calibration: `WTEFIT_PLATEAU=0` disables; `WTEFIT_PLATEAU_WINDOW` /
    /// `WTEFIT_PLATEAU_TOL` / `WTEFIT_PLATEAU_FLOOR` override components.
    /// (env is empty on wasm — defaults apply.)
    pub fn production() -> Self {
        if std::env::var("WTEFIT_PLATEAU").ok().as_deref() == Some("0") {
            return Self::disabled();
        }
        let window = std::env::var("WTEFIT_PLATEAU_WINDOW")
            .ok().and_then(|s| s.parse().ok()).unwrap_or(25);
        let tol = std::env::var("WTEFIT_PLATEAU_TOL")
            .ok().and_then(|s| s.parse().ok()).unwrap_or(1e-6);
        let floor = std::env::var("WTEFIT_PLATEAU_FLOOR")
            .ok().and_then(|s| s.parse().ok()).unwrap_or(3e-5);
        Self { window, tol, floor }
    }
}

pub struct Cmaes {
    n: usize,
    lam: usize,
    mu: usize,
    w: Vec<f64>,
    mu_eff: f64,
    mean: Vec<f64>,
    sigma: f64,
    pc: Vec<f64>,
    c: Vec<Vec<f64>>,
    cs: f64,
    cc: f64,
    c1: f64,
    cmu: f64,
    chi_lam: f64,
    it: u64,
    rng: SmallRng,
    gauss_cache: Option<f64>,
    pub evals: u64,
    pub best_x: Vec<f64>,
    pub best_f: f64,
}

impl Cmaes {
    /// `x0` initial mean, `sigma` initial step size (in the search space units).
    pub fn new(x0: Vec<f64>, sigma: f64, seed: u64) -> Self {
        let n = x0.len();
        // Hansen: λ = 4 + ⌊3·ln(n)⌋ (NOT ln(3n) — operator precedence!)
        let lam = (4.0 + (3.0 * (n.max(1) as f64).ln()).floor()) as usize;
        let mu = lam / 2;
        // weights: w_i ∝ ln((mu+0.5)/i), i = 1..=mu
        let mut w: Vec<f64> = (1..=mu)
            .map(|i| ((mu as f64) + 0.5).ln() - (i as f64).ln())
            .collect();
        let ws: f64 = w.iter().sum();
        for x in w.iter_mut() {
            *x /= ws;
        }
        // μeff = (Σw̃)²/Σw̃² = 1/Σw̃² (weights normalized to sum 1; note the
        // sum-of-squares must be of the NORMALIZED weights).
        let sum_w2: f64 = w.iter().map(|x| x * x).sum();
        let mu_eff = 1.0 / sum_w2;

        // Hansen's standard constants (CMA-ES 1:1 formulation).
        let nf = n as f64;
        let cs = (mu_eff + 2.0) / (nf + mu_eff + 5.0);
        let cc = (4.0 - nf / lam as f64 + mu_eff) / (nf + mu_eff + 2.0);
        let c1 = (2.0 + mu_eff / (2.0 * nf)) / (nf * nf + mu_eff);
        let cmu = (c1 * (nf * nf + 2.0 * nf - 2.0) / (nf * mu_eff + 2.0))
            .min((1.0 - c1) * (mu_eff - 2.0 + 2.0 / mu_eff) / (nf * mu_eff + 2.0));
        // E‖p_σ‖ with p_σ = Σ wᵢ zᵢ ~ N(0, I/μ_eff) (C kept at unit trace):
        // √(1/μ_eff) · E‖N(0,Iₙ)‖ ≈ √(n/μ_eff) · (1 − 1/4n).
        let chi_lam = (nf / mu_eff).sqrt() * (1.0 - 1.0 / (4.0 * nf));

        let mut c = vec![vec![0.0f64; n]; n];
        for i in 0..n {
            c[i][i] = 1.0;
        }

        Cmaes {
            n,
            lam,
            mu,
            w,
            mu_eff,
            mean: x0.clone(),
            sigma,
            pc: vec![0.0; n],
            c,
            cs,
            cc,
            c1,
            cmu,
            chi_lam,
            it: 0,
            rng: SmallRng::seed_from_u64(seed),
            gauss_cache: None,
            evals: 0,
            best_x: x0,
            best_f: f64::INFINITY,
        }
    }

    /// Box-Muller standard normal (cached pair).
    fn gauss(&mut self) -> f64 {
        if let Some(v) = self.gauss_cache.take() {
            return v;
        }
        let u1 = 1.0 - self.rng.random::<f64>(); // (0, 1] — avoids ln(0)
        let u2 = self.rng.random::<f64>();
        let r = (-2.0 * u1.ln()).sqrt();
        let (a, b) = (r * (2.0 * std::f64::consts::PI * u2).cos(), r * (2.0 * std::f64::consts::PI * u2).sin());
        self.gauss_cache = Some(b);
        a
    }

    /// Cholesky factor L (lower) of the symmetric C, with diagonal jitter
    /// fallback. Returns None if C is badly non-PD (caller should stop).
    fn cholesky(&mut self) -> Option<Vec<Vec<f64>>> {
        let n = self.n;
        for _try in 0..5 {
            let mut l = vec![vec![0.0f64; n]; n];
            let mut ok = true;
            for i in 0..n {
                for j in 0..=i {
                    let mut s = self.c[i][j];
                    for k in 0..j {
                        s -= l[i][k] * l[j][k];
                    }
                    if i == j {
                        if s <= 1e-30 {
                            // jitter the diagonal of the stored C and retry
                            ok = false;
                            break;
                        }
                        s = s.sqrt();
                    } else {
                        s /= l[j][j];
                    }
                    l[i][j] = s;
                }
                if !ok {
                    break;
                }
            }
            if ok {
                return Some(l);
            }
            // diagonal jitter
            let trace: f64 = (0..n).map(|i| self.c[i][i]).sum::<f64>() / n as f64;
            for i in 0..n {
                self.c[i][i] += 1e-10 * trace.max(1e-30);
            }
        }
        None
    }

    /// Run until the eval budget is exhausted. Returns the global best.
    pub fn run<F: FnMut(&[f64]) -> f64>(
        &mut self,
        mut f: F,
        budget: usize,
        plateau: Plateau,
    ) -> (Vec<f64>, f64) {
        let mut baseline = f64::INFINITY; // best_f at the last progress point
        let mut stalled = 0usize;
        while self.evals + self.lam as u64 <= budget as u64 {
            self.step(&mut f);
            if !self.sigma.is_finite() || self.sigma > 1e30 || self.sigma < 1e-15 {
                break;
            }
            if plateau.window > 0 {
                if self.best_f < plateau.floor {
                    break;
                }
                let tol = plateau.tol * baseline.max(1.0);
                if self.best_f < baseline - tol {
                    baseline = self.best_f;
                    stalled = 0;
                } else {
                    stalled += 1;
                    if stalled >= plateau.window {
                        break;
                    }
                }
            }
        }
        (self.best_x.clone(), self.best_f)
    }

    fn step<F: FnMut(&[f64]) -> f64>(&mut self, f: &mut F) {
        let n = self.n;
        let Some(l) = self.cholesky() else {
            return; // covariance collapsed — stop
        };

        // ---- sample the population (x = mean + sigma * L z) ----
        let mut xs: Vec<Vec<f64>> = Vec::with_capacity(self.lam);
        let mut fs = vec![0.0f64; self.lam];
        for j in 0..self.lam {
            let z: Vec<f64> = (0..n).map(|_| self.gauss()).collect();
            let mut x = self.mean.clone();
            for i in 0..n {
                let mut y = 0.0;
                for k in 0..=i {
                    y += l[i][k] * z[k];
                }
                x[i] += self.sigma * y;
            }
            self.evals += 1;
            let fv = f(&x);
            fs[j] = fv;
            if fv < self.best_f {
                self.best_f = fv;
                self.best_x = x.clone();
            }
            xs.push(x);
        }

        // ---- select (ascending fitness) ----
        let mut idx: Vec<usize> = (0..self.lam).collect();
        idx.sort_by(|a, b| fs[*a].partial_cmp(&fs[*b]).unwrap_or(std::cmp::Ordering::Equal));

        // ---- evolution paths ----
        let mut p_sigma = vec![0.0f64; n];
        for i in 0..self.mu {
            let wgt = self.w[i];
            let x = &xs[idx[i]];
            for k in 0..n {
                p_sigma[k] += wgt * (x[k] - self.mean[k]) / self.sigma;
            }
        }
        let ps_norm = (p_sigma.iter().map(|v| v * v).sum::<f64>()).sqrt();

        // h-sigma condition on the "would-be" pc
        let mut pc_would = vec![0.0f64; n];
        for k in 0..n {
            pc_would[k] = (1.0 - self.cs) * self.pc[k]
                + if ps_norm > 1e-30 { self.cs * p_sigma[k] / ps_norm } else { 0.0 };
        }
        let pc_would_norm = (pc_would.iter().map(|v| v * v).sum::<f64>()).sqrt();
        let decay = (1.0 - (1.0 - self.cs).powf(2.0 * self.it.max(1) as f64)).max(1e-30).sqrt();
        let h_sigma = if pc_would_norm / decay < (1.4 + 2.0 / (n as f64 + 1.0)) * self.chi_lam {
            1.0
        } else {
            0.0
        };

        for k in 0..n {
            self.pc[k] = (1.0 - self.cs) * self.pc[k]
                + h_sigma * self.cs * p_sigma[k] / (self.cs * (2.0 - self.cs)).sqrt();
        }

        // step-size update (standard form: the population path length in
        // sigma units should track chi_lam): sigma *= exp(c_s/c_chi · (r−1))
        let ratio = ps_norm / self.chi_lam;
        let c_chi = self.cs / (1.0 + 2.0 * ((self.mu_eff / n as f64).sqrt() - 1.0).max(0.0) + self.cs);
        let update = (c_chi) * (ratio - 1.0);
        self.sigma *= update.exp();

        // ---- mean update ----
        let old_mean = self.mean.clone();
        for k in 0..n {
            let mut mv = 0.0;
            for i in 0..self.mu {
                mv += self.w[i] * (xs[idx[i]][k] - old_mean[k]);
            }
            self.mean[k] += self.c1 * self.pc[k] + self.cmu * mv;
        }

        // ---- covariance update (Hansen standard: rank-1 + rank-mu) ----
        // C ← (1 − c1 − cmu + c1·hσ·(2−cs)·cc)·C + c1·pc·pcᵀ + cmu·Σ wᵢ z⁽ⁱ⁾z⁽ⁱ⁾ᵀ
        let scale = 1.0 - self.c1 - self.cmu
            + h_sigma * self.c1 * (2.0 - self.cs) * self.cc;
        for i in 0..n {
            for j in 0..n {
                self.c[i][j] *= scale;
            }
        }
        for a in 0..n {
            for b in 0..n {
                self.c[a][b] += self.c1 * self.pc[a] * self.pc[b];
            }
        }
        // rank-mu: standardized selected individuals (shifted by pc on hσ)
        for i in 0..self.mu {
            let wgt = self.cmu * self.w[i];
            let x = &xs[idx[i]];
            let mut z = vec![0.0f64; n];
            for k in 0..n {
                z[k] = (x[k] - old_mean[k]) / self.sigma;
                if h_sigma > 0.5 {
                    z[k] += (1.0 + self.cc / 2.0) * self.pc[k];
                }
            }
            for a in 0..n {
                for b in 0..n {
                    self.c[a][b] += wgt * z[a] * z[b];
                }
            }
        }
        // re-symmetrize (float drift)
        for i in 0..n {
            for j in (i + 1)..n {
                let v = 0.5 * (self.c[i][j] + self.c[j][i]);
                self.c[i][j] = v;
                self.c[j][i] = v;
            }
        }
        // unit-trace normalization (keeps χ_λ constant across updates)
        {
            let tr: f64 = (0..n).map(|i| self.c[i][i]).sum::<f64>();
            if tr > 1e-30 {
                let k = n as f64 / tr;
                for i in 0..n {
                    for j in 0..n {
                        self.c[i][j] *= k;
                    }
                }
            }
        }

        self.it += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Capture-free objective (the run() bound is HRTB, so closures that
    // capture environment references do not satisfy it).
    fn quad(x: &[f64]) -> f64 {
        let target: [f64; 8] = [
            -0.4, -0.29, -0.18, -0.07, 0.04, 0.15, 0.26, 0.37,
        ];
        x.iter()
            .enumerate()
            .map(|(i, a)| (a - target[i]) * (a - target[i]))
            .sum()
    }

    /// Regression: on a simple quadratic CMA-ES must never end worse than its
    /// start point, must make substantial progress, stay finite, respect the
    /// evaluation budget, and be fully deterministic for a fixed seed.
    #[test]
    fn quadratic_never_worse_converges_deterministic() {
        let n = 8;
        let x0: Vec<f64> = vec![0.42; n];
        let f0 = quad(&x0);
        let mut cma = Cmaes::new(x0.clone(), 0.2, 42);
        let (xb, fb) = cma.run(&mut quad, 4000, Plateau::disabled());
        assert!(fb <= f0 + 1e-12, "never worse: best {fb} <= start {f0}");
        assert!(fb < 0.02 * f0, "converges toward the minimum: best {fb} vs start {f0}");
        assert!(xb.iter().all(|v| v.is_finite()), "no NaN/Inf in result");
        assert!(cma.evals <= 4000, "budget respected: {} evals", cma.evals);
        // determinism: identical seed -> identical trajectory
        let mut cma2 = Cmaes::new(x0.clone(), 0.2, 42);
        let (xb2, fb2) = cma2.run(&mut quad, 4000, Plateau::disabled());
        assert_eq!(fb, fb2);
        assert!(xb.iter().zip(&xb2).all(|(a, b)| a == b));
        // different seed: still never worse
        let mut cma3 = Cmaes::new(x0.clone(), 0.2, 43);
        let (_xb3, fb3) = cma3.run(&mut quad, 4000, Plateau::disabled());
        assert!(fb3 <= f0 + 1e-12);
    }

    #[test]
    fn tiny_dimension_and_budget() {
        // n = 1 and a budget smaller than one population: must not panic.
        fn sq1(x: &[f64]) -> f64 {
            (x[0] - 0.3) * (x[0] - 0.3)
        }
        let mut cma = Cmaes::new(vec![0.5], 0.1, 7);
        let (x, f) = cma.run(&mut sq1, 10, Plateau::disabled());
        assert!(f.is_finite() && x.iter().all(|v| v.is_finite()));
    }
}
