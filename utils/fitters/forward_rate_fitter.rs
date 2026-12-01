//! Fits a forward rate curve and a discount curve, both `StepRates`, to futures and to the forwards that call and put
//! pairs quote by put-call parity, C - P = D (F - K). F is read at a quote's forward expiry (an option on a future reads
//! its future's), D at its own expiry.
//!
//! Both curves step at every forward expiry and are fitted one step at a time, shortest first: each step's forward rate
//! and discount rate against the quotes whose forward is read at its end, with the steps before it kept at their fitted
//! rates. So a longer expiry's quotes never move a shorter step, and every expiry can meet its quotes. An option
//! expiring inside a step reads the discount off that step.
//!
//! Each step starts from its init curves' average rates over it, so an expiry listed since the inits were made starts
//! where they have it. Cost: each quote's absolute miss, so a bad quote is outvoted rather than followed, plus a tiny
//! regularization of each step's rates towards their init, so wide quotes never move them: absolute on the forward, so
//! a steep carry costs no more per bp than a flat one, and squared on the discount. The discount's rates are fitted on
//! a sigmoid between 0 and a cap, so money is never worth more later; the forward's carry takes either sign. With no
//! quotes the fit is its init.
//!
//! An OTM option with a mark vol is first tightened to its Black prices around that vol on the init curves, so its pair
//! is about as tight as its ITM leg. Its delta is small, so the init's forward barely moves its band.
use crate::black76::OptionContract;
use crate::fitters::line_search::{CappedLineSearch, LINE_SEARCH_MAX_ITERS};
use crate::fitters::slice_fitter::buffered_bbo;
use crate::fitters::step_rates::{StepRates, TailExtrapolation};
use crate::SEC_PER_YEAR;
use anyhow::{anyhow, bail, Context, Result};
use argmin::core::observers::{Observe, ObserverMode};
use argmin::core::{CostFunction, Executor, Gradient, State, KV};
use argmin::solver::linesearch::MoreThuenteLineSearch;
use argmin::solver::quasinewton::BFGS;
use ndarray::{Array1, Array2, Axis};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const BP: f64 = 1e-4;
const FIT_MAX_ITERS: u64 = 500;
/// BFGS runs per step: one that errors out hands its best iterate to the next, which starts over from the initial
/// curvature.
const BFGS_ATTEMPTS: usize = 3;
/// A step's discount starts at least this share of the cap from either end, where its sigmoid still has a slope: an
/// init at an end, e.g. averaged from fits at 0, would start it where it cannot move.
const DISC_START_MARGIN: f64 = 0.01;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuoteKind {
    Future,
    Call,
    Put,
}

#[derive(Clone, Debug)]
pub struct ForwardRateFitCostConfig {
    /// Per bp of spot a quote misses by.
    pub bbo_cost: f64,
    /// bp of spot that the bid and ask are each tightened by, at most to the mid, before scoring a fit.
    pub buffer_bp: f64,
    /// Per bp a forward step carries spot off its init.
    pub fwd_reg_cost: f64,
    /// Per (bp of rate)² × year of a discount step off its init.
    pub disc_reg_cost: f64,
    /// The discount's step rates stay between 0 and this.
    pub disc_cap: f64,
    /// How each fitted curve carries on past its last expiry.
    pub fwd_tail: TailExtrapolation,
    pub disc_tail: TailExtrapolation,
    /// bp over which the misses and the forward regularization turn from quadratic to absolute.
    pub smoothing_bp: f64,
    /// An OTM option's bid is raised to its price at mark vol / this, its ask lowered to its price at mark vol × this;
    /// 1 prices it at its mark, under 1 leaves the books as quoted.
    pub mark_iv_factor: f64,
}

impl Default for ForwardRateFitCostConfig {
    fn default() -> Self {
        Self {
            bbo_cost: 1e-3,
            buffer_bp: 1.0,
            fwd_reg_cost: 1e-5,
            disc_reg_cost: 1e-6,
            disc_cap: 0.20,
            fwd_tail: TailExtrapolation::FlatZeroRate,
            disc_tail: TailExtrapolation::FlatZeroRate,
            smoothing_bp: 0.5,
            mark_iv_factor: 1.1,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CostBreakdown {
    pub bbo: f64,
    pub fwd_reg: f64,
    pub disc_reg: f64,
    pub total: f64,
}

#[derive(Clone, Debug)]
pub struct ForwardRateFit {
    pub fwd: StepRates,
    pub disc: StepRates,
    pub cost: CostBreakdown,
}

fn smooth_abs(x: f64, eps: f64) -> f64 {
    (x * x + eps * eps).sqrt() - eps
}

fn smooth_abs_slope(x: f64, eps: f64) -> f64 {
    x / (x * x + eps * eps).sqrt()
}

#[derive(Clone)]
pub struct ForwardRateFitter {
    ref_sec: i64,
    spot: f64,
    init_fwd: StepRates,
    init_disc: StepRates,
    cost_cfg: ForwardRateFitCostConfig,
    fwd_expiries: Vec<i64>,     // sorted: every quote's forward expiry (sec), a step of both curves
    bids: Array1<f64>,          // futures, and pairs' C - P + K; 0 is no bid
    asks: Array1<f64>,          // f64::MAX is no ask
    strikes: Array1<f64>,       // 0 for a future
    disc_expiries: Array1<i64>, // each quote's own expiry (sec), where its discount is read
    fwd_expiry_idx: Array1<usize>, // groups the quotes by step: indices into fwd_expiries
}

impl ForwardRateFitter {
    pub fn new(
        ref_sec: i64,
        spot: f64,
        init_fwd: StepRates,
        init_disc: StepRates,
        cost_cfg: ForwardRateFitCostConfig,
    ) -> Result<Self> {
        if !(spot.is_finite() && spot > 0.0) {
            bail!("spot must be positive, got {spot}");
        }
        init_fwd.validate().context("forward init")?;
        init_disc.validate().context("discount init")?;
        // a fit may land on either end, and the next pass starts from it
        if let Some(rate) = init_disc.rates.iter().find(|&&rate| !(0.0..=cost_cfg.disc_cap).contains(&rate)) {
            bail!(
                "discount init rates lie within 0 and the cap {}, got {rate}",
                cost_cfg.disc_cap
            );
        }
        Ok(Self {
            ref_sec,
            spot,
            init_fwd,
            init_disc,
            cost_cfg,
            fwd_expiries: vec![],
            bids: Array1::zeros(0),
            asks: Array1::zeros(0),
            strikes: Array1::zeros(0),
            disc_expiries: Array1::zeros(0),
            fwd_expiry_idx: Array1::zeros(0),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_quotes(
        mut self,
        bids: Array1<f64>,
        asks: Array1<f64>,
        strikes: Array1<f64>,
        expiries: Array1<i64>,
        fwd_expiries: Array1<i64>,
        kinds: Array1<QuoteKind>,
        mark_vols: Array1<f64>, // bands wide OTM options for better pcp range. Not used if 0.
    ) -> Result<Self> {
        let n = bids.len();
        if [
            asks.len(),
            strikes.len(),
            expiries.len(),
            fwd_expiries.len(),
            kinds.len(),
            mark_vols.len(),
        ]
        .iter()
        .any(|&len| len != n)
        {
            bail!("quote arrays must be the same length");
        }
        // (expiry, forward expiry, strike) -> (bid, ask); futures have strike 0
        let mut quotes: BTreeMap<(i64, i64, u64), (f64, f64)> = BTreeMap::new();
        // (expiry, forward expiry, strike) -> [(call bid, call ask), (put bid, put ask)]
        let mut pairs: BTreeMap<(i64, i64, u64), [(f64, f64); 2]> = BTreeMap::new();
        for i in 0..n {
            if expiries[i] <= self.ref_sec || fwd_expiries[i] < expiries[i] {
                continue;
            }
            match kinds[i] {
                QuoteKind::Future => {
                    quotes.insert((fwd_expiries[i], fwd_expiries[i], 0), (bids[i], asks[i]));
                }
                kind => {
                    let key = (expiries[i], fwd_expiries[i], strikes[i].to_bits());
                    let pair = pairs.entry(key).or_insert([(0.0, f64::MAX); 2]);
                    pair[(kind == QuoteKind::Put) as usize] = self.mark_banded(
                        kind,
                        strikes[i],
                        (expiries[i], fwd_expiries[i]),
                        (bids[i], asks[i]),
                        mark_vols[i],
                    );
                }
            }
        }
        for (key, [(call_bid, call_ask), (put_bid, put_ask)]) in pairs {
            // syn fwds are offset by K: C - P + K = D (F - K) + K, to avoid neg bids.
            let strike = f64::from_bits(key.2);
            let bid = if call_bid != 0.0 && put_ask != f64::MAX {
                call_bid - put_ask + strike
            } else {
                0.0
            };
            let ask = if call_ask != f64::MAX && put_bid != 0.0 {
                call_ask - put_bid + strike
            } else {
                f64::MAX
            };
            quotes.insert(key, (bid, ask));
        }
        quotes.retain(|_, (bid, ask)| *bid != 0.0 || *ask != f64::MAX);

        self.fwd_expiries = quotes.keys().map(|&(_, fwd_expiry, _)| fwd_expiry).collect();
        self.fwd_expiries.sort_unstable();
        self.fwd_expiries.dedup();
        let step_of = |expiry: i64| self.fwd_expiries.partition_point(|&e| e < expiry);
        self.fwd_expiry_idx = quotes.keys().map(|&(_, fwd_expiry, _)| step_of(fwd_expiry)).collect();
        self.disc_expiries = quotes.keys().map(|&(expiry, _, _)| expiry).collect();
        self.bids = quotes.values().map(|&(bid, _)| bid).collect();
        self.asks = quotes.values().map(|&(_, ask)| ask).collect();
        self.strikes = quotes.keys().map(|&(_, _, strike)| f64::from_bits(strike)).collect();
        Ok(self)
    }

    fn mark_banded(
        &self,
        kind: QuoteKind,
        strike: f64,
        (expiry, fwd_expiry): (i64, i64),
        (bid, ask): (f64, f64),
        mark_vol: f64,
    ) -> (f64, f64) {
        let fwd = self.spot * self.init_fwd.growth(self.ref_sec, fwd_expiry);
        let contract = OptionContract {
            strike,
            expiry_sec: (expiry - self.ref_sec) as f64,
            is_call: kind == QuoteKind::Call,
        };
        let factor = self.cost_cfg.mark_iv_factor;
        let is_otm = contract.is_call == (strike > fwd);
        if !is_otm || mark_vol <= 0.0 || factor < 1.0 {
            return (bid, ask);
        }
        let disc = self.init_disc.discount(self.ref_sec, expiry);
        let banded_bid = bid.max(disc * contract.price(fwd, mark_vol / factor));
        let banded_ask = ask.min(disc * contract.price(fwd, mark_vol * factor));
        // a band that crosses the book means a bad bid, ask or mark: the leg stays as quoted, its pair plain parity
        if banded_bid > banded_ask {
            (bid, ask)
        } else {
            (banded_bid, banded_ask)
        }
    }

    pub fn fit(&self) -> Result<ForwardRateFit> {
        if self.fwd_expiries.is_empty() {
            return Ok(ForwardRateFit {
                fwd: self.init_fwd.clone(),
                disc: self.init_disc.clone(),
                cost: CostBreakdown::default(),
            });
        }
        let taus = self.step_taus();
        let (mut fwd_rates, mut disc_rates): (Vec<f64>, Vec<f64>) = (vec![], vec![]);
        let mut cost = CostBreakdown::default();
        for k in 0..self.fwd_expiries.len() {
            let ((fwd_rate, disc_rate), step_cost) = self.step_fitter(k, &fwd_rates, &disc_rates, &taus).fit()?;
            fwd_rates.push(fwd_rate);
            disc_rates.push(disc_rate);
            cost.bbo += step_cost.bbo;
            cost.fwd_reg += step_cost.fwd_reg;
            cost.disc_reg += step_cost.disc_reg;
            cost.total += step_cost.total;
        }
        Ok(ForwardRateFit {
            fwd: StepRates::new(
                self.ref_sec,
                self.fwd_expiries.clone(),
                fwd_rates,
                self.cost_cfg.fwd_tail,
            ),
            disc: StepRates::new(
                self.ref_sec,
                self.fwd_expiries.clone(),
                disc_rates,
                self.cost_cfg.disc_tail,
            ),
            cost,
        })
    }

    /// Each step's length in years: τₖ = (tₖ − tₖ₋₁) / year, where tₖ is step k's forward expiry and t₋₁ = ref_sec.
    fn step_taus(&self) -> Vec<f64> {
        let mut prev = self.ref_sec;
        self.fwd_expiries
            .iter()
            .map(|&expiry| (expiry - std::mem::replace(&mut prev, expiry)) as f64 / SEC_PER_YEAR)
            .collect()
    }

    fn step_fitter(&self, k: usize, fwd_rates: &[f64], disc_rates: &[f64], taus: &[f64]) -> StepFitter {
        let quotes: Vec<usize> = (0..self.bids.len()).filter(|&i| self.fwd_expiry_idx[i] == k).collect();
        // each quote's discount to its expiry T, split at step k's start so that the step's rate rₖ can still move it:
        // D(T) = pre_step · exp(−rₖ · share · τₖ), pre_step being the discount accrued before step k at the earlier
        // steps' fitted rates and share = (T − tₖ₋₁) / year / τₖ the part of step k before T. A T in an earlier step j,
        // as for an option on a later future, has all of D(T) in pre_step, rⱼ over (T − tⱼ₋₁) included, and share 0
        let (pre_step_discounts, step_shares): (Vec<f64>, Vec<f64>) = quotes
            .iter()
            .map(|&i| {
                let expiry = self.disc_expiries[i];
                let j = self.fwd_expiries.partition_point(|&e| e < expiry);
                let share = (expiry - self.step_start(j)) as f64 / SEC_PER_YEAR / taus[j];
                let before = Self::integral_to_step(disc_rates, taus, j);
                match j == k {
                    true => ((-before).exp(), share),
                    false => ((-(before + disc_rates[j] * share * taus[j])).exp(), 0.0),
                }
            })
            .unzip();
        StepFitter {
            cost_cfg: self.cost_cfg.clone(),
            spot: self.spot,
            tau: taus[k],
            fwd_start: self.spot * Self::integral_to_step(fwd_rates, taus, k).exp(),
            fwd_init: self.init_rate(&self.init_fwd, k, taus[k]),
            disc_init: self.init_rate(&self.init_disc, k, taus[k]),
            bids: self.bids.select(Axis(0), &quotes),
            asks: self.asks.select(Axis(0), &quotes),
            strikes: self.strikes.select(Axis(0), &quotes),
            pre_step_discounts: Array1::from(pre_step_discounts),
            step_shares: Array1::from(step_shares),
        }
    }

    /// tₖ₋₁: when step k starts, sec.
    fn step_start(&self, step: usize) -> i64 {
        if step == 0 {
            self.ref_sec
        } else {
            self.fwd_expiries[step - 1]
        }
    }

    /// ∫ r(t) dt from ref_sec to tₖ₋₁ = Σ rᵢ τᵢ over i < k: what the steps already fitted before step k carry.
    fn integral_to_step(rates: &[f64], taus: &[f64], step: usize) -> f64 {
        rates[..step].iter().zip(taus).map(|(rate, tau)| rate * tau).sum()
    }

    /// The init curve's average rate over step k: (1 / τₖ) ∫ r_init(t) dt from tₖ₋₁ to tₖ.
    fn init_rate(&self, init: &StepRates, step: usize, tau: f64) -> f64 {
        init.integral(self.step_start(step), self.fwd_expiries[step]) / tau
    }
}

/// One step's fit: its forward rate and discount rate against the quotes read at its end, the steps before it kept at
/// their fitted rates. The parameters are the bp of forward the step's forward rate carries spot over it, and the
/// discount rate's logit of the cap, so the rate stays between 0 and the cap.
#[derive(Clone)]
struct StepFitter {
    cost_cfg: ForwardRateFitCostConfig,
    spot: f64,
    tau: f64,       // the step's length, years
    fwd_start: f64, // the forward where the step starts
    fwd_init: f64,  // the rates the step starts from and is regularized towards
    disc_init: f64,
    bids: Array1<f64>,               // the step's futures, and pairs' C - P + K; 0 is no bid
    asks: Array1<f64>,               // f64::MAX is no ask
    strikes: Array1<f64>,            // 0 for a future
    pre_step_discounts: Array1<f64>, // each pair's discount accrued before the step, at the earlier steps' rates
    step_shares: Array1<f64>,        // the share of the step the step's rate acts over, to each pair's expiry
}

impl StepFitter {
    fn fit(self) -> Result<((f64, f64), CostBreakdown)> {
        let start = self.disc_start();
        let logit = (start / (self.cost_cfg.disc_cap - start)).ln();
        let initial_param = Array1::from(vec![self.fwd_init * self.tau / BP, logit]);
        let param = self.run_bfgs(initial_param)?;
        Ok((
            (param[0] * BP / self.tau, self.disc_rate(param[1])),
            self.cost_breakdown(&param),
        ))
    }

    fn disc_start(&self) -> f64 {
        let cap = self.cost_cfg.disc_cap;
        self.disc_init.clamp(DISC_START_MARGIN * cap, (1.0 - DISC_START_MARGIN) * cap)
    }

    fn disc_rate(&self, logit: f64) -> f64 {
        self.cost_cfg.disc_cap / (1.0 + (-logit).exp())
    }

    fn prices(&self, param: &Array1<f64>) -> (Array1<f64>, f64) {
        let (forward, rate) = (self.fwd_start * (param[0] * BP).exp(), self.disc_rate(param[1]));
        let prices = (0..self.bids.len())
            .map(|i| match self.strikes[i] == 0.0 {
                true => forward,
                false => {
                    let disc_factor = self.pre_step_discounts[i] * (-rate * self.step_shares[i] * self.tau).exp();
                    disc_factor * (forward - self.strikes[i]) + self.strikes[i]
                }
            })
            .collect();
        (prices, forward)
    }

    fn miss_bp(&self, i: usize, px: f64) -> f64 {
        let buffer = self.cost_cfg.buffer_bp * BP * self.spot;
        let (bid, ask) = buffered_bbo(self.bids[i], self.asks[i], buffer);
        let under = if bid > 0.0 { (bid - px).max(0.0) } else { 0.0 };
        let over = (px - ask).max(0.0);
        (over - under) / (self.spot * BP)
    }

    fn cost_breakdown(&self, param: &Array1<f64>) -> CostBreakdown {
        let eps = self.cost_cfg.smoothing_bp;
        let (prices, _) = self.prices(param);
        let bbo = self.cost_cfg.bbo_cost
            * prices.iter().enumerate().map(|(i, &px)| smooth_abs(self.miss_bp(i, px), eps)).sum::<f64>();
        let fwd_reg = self.cost_cfg.fwd_reg_cost * smooth_abs(param[0] - self.fwd_init * self.tau / BP, eps);
        let rate_off = (self.disc_rate(param[1]) - self.disc_init) / BP;
        let disc_reg = self.cost_cfg.disc_reg_cost * rate_off * rate_off * self.tau;
        CostBreakdown {
            bbo,
            fwd_reg,
            disc_reg,
            total: bbo + fwd_reg + disc_reg,
        }
    }

    fn run_bfgs(&self, initial_param: Array1<f64>) -> Result<Array1<f64>> {
        let start = self.disc_start();
        let bp_per_logit = start * (1.0 - start / self.cost_cfg.disc_cap) * self.tau / BP;
        let inv_hessian =
            Array2::from_diag(&Array1::from(vec![1.0, 1.0 / (bp_per_logit * bp_per_logit)])) / self.cost_cfg.bbo_cost;
        let (mut start, mut progressed) = (initial_param, false);
        let mut last_error = None;
        for _ in 0..BFGS_ATTEMPTS {
            let best_iterate = BestIterate::default();
            let more_thuente = MoreThuenteLineSearch::<Array1<f64>, Array1<f64>, f64>::new();
            let solver = BFGS::new(CappedLineSearch::new(more_thuente, LINE_SEARCH_MAX_ITERS));
            let run = Executor::new(self.clone(), solver)
                .configure(|state| state.param(start.clone()).inv_hessian(inv_hessian.clone()).max_iters(FIT_MAX_ITERS))
                .add_observer(best_iterate.clone(), ObserverMode::Always)
                .run();
            match run {
                Ok(result) => {
                    return result.state.get_best_param().cloned().ok_or_else(|| anyhow!("BFGS returned no parameters"))
                }
                Err(error) => {
                    if let Some(param) = best_iterate.take() {
                        (start, progressed) = (param, true);
                    }
                    last_error = Some(error);
                }
            }
        }
        match (progressed, last_error) {
            (false, Some(error)) => Err(error),
            _ => Ok(start),
        }
    }
}

/// The solver's best iterate, kept so a run that errors out hands its progress to the next.
#[derive(Clone, Default)]
struct BestIterate(Arc<Mutex<Option<Array1<f64>>>>);

impl BestIterate {
    fn take(&self) -> Option<Array1<f64>> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take()
    }
}

impl<I: State<Param = Array1<f64>, Float = f64>> Observe<I> for BestIterate {
    fn observe_iter(&mut self, state: &I, _kv: &KV) -> Result<()> {
        if let Some(param) = state.get_best_param() {
            *self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(param.clone());
        }
        Ok(())
    }
}

impl CostFunction for StepFitter {
    type Param = Array1<f64>;
    type Output = f64;

    fn cost(&self, param: &Array1<f64>) -> Result<f64> {
        Ok(self.cost_breakdown(param).total)
    }
}

impl Gradient for StepFitter {
    type Param = Array1<f64>;
    type Gradient = Array1<f64>;

    fn gradient(&self, param: &Array1<f64>) -> Result<Array1<f64>> {
        let eps = self.cost_cfg.smoothing_bp;
        let (prices, forward) = self.prices(param);
        let rate = self.disc_rate(param[1]);
        let rate_per_logit = rate * (1.0 - rate / self.cost_cfg.disc_cap);
        let (mut d_fwd, mut d_logit) = (0.0, 0.0);
        for (i, &px) in prices.iter().enumerate() {
            let miss = self.miss_bp(i, px);
            if miss == 0.0 {
                continue;
            }
            let cost_per_px = self.cost_cfg.bbo_cost * smooth_abs_slope(miss, eps) / (self.spot * BP);
            if self.strikes[i] == 0.0 {
                d_fwd += cost_per_px * forward * BP;
            } else {
                let disc_factor = self.pre_step_discounts[i] * (-rate * self.step_shares[i] * self.tau).exp();
                let discounted = disc_factor * (forward - self.strikes[i]);
                d_fwd += cost_per_px * disc_factor * forward * BP;
                d_logit -= cost_per_px * discounted * self.step_shares[i] * self.tau * rate_per_logit;
            }
        }
        d_fwd += self.cost_cfg.fwd_reg_cost * smooth_abs_slope(param[0] - self.fwd_init * self.tau / BP, eps);
        d_logit += 2.0 * self.cost_cfg.disc_reg_cost * (rate - self.disc_init) / (BP * BP) * self.tau * rate_per_logit;
        Ok(Array1::from(vec![d_fwd, d_logit]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ndarray::array;

    #[test]
    fn a_steps_gradient_is_its_cost_slope() {
        // BFGS steps along the analytic gradient: one that disagrees with the cost stops a step's fit short. A future
        // and two pairs, one expiring inside the step and one before it, at either side of their quotes
        let step = StepFitter {
            cost_cfg: ForwardRateFitCostConfig::default(),
            spot: 100.0,
            tau: 30.0 / 365.0,
            fwd_start: 100.2,
            fwd_init: 0.05,
            disc_init: 0.04,
            bids: array![100.9, 101.5, 110.4],
            asks: array![101.0, 101.6, 110.5],
            strikes: array![0.0, 90.0, 110.0],
            pre_step_discounts: array![1.0, 0.998, 0.995],
            step_shares: array![0.0, 0.6, 0.0],
        };
        let logit = |rate: f64| (rate / (0.20 - rate)).ln();
        for param in [
            Array1::from(vec![30.0, logit(0.02)]),
            Array1::from(vec![-12.0, logit(0.12)]),
        ] {
            let grad = step.gradient(&param).unwrap();
            for i in 0..2 {
                let h = 1e-5;
                let (mut up, mut down) = (param.clone(), param.clone());
                up[i] += h;
                down[i] -= h;
                let slope = (step.cost(&up).unwrap() - step.cost(&down).unwrap()) / (2.0 * h);
                assert!(
                    (grad[i] - slope).abs() < 1e-6 * slope.abs().max(1e-3),
                    "param {i}: {} vs {slope}",
                    grad[i]
                );
            }
        }
    }
}
