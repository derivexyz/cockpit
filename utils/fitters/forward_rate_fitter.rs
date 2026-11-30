//! Fits a forward rate curve and a discount curve, both `StepRates`, to futures and to the forwards that call and put
//! pairs quote by put-call parity, C - P = D (F - K). F is read at a quote's forward expiry (an option on a future reads
//! its future's), D at its own expiry.
//!
//! Both curves step at every forward expiry and are fitted one step at a time, shortest first: each step's forward rate
//! and discount rate against the quotes whose forward is read at its end, with the steps before it held. So a longer
//! expiry's quotes never move a shorter step, and every expiry can meet its quotes. An option expiring inside a step
//! reads the discount off that step.
//!
//! Each step starts from its init curves' average rates over it, so an expiry listed since the inits were made starts
//! where they have it. Cost: each quote's absolute miss, so a bad quote is outvoted rather than followed, plus a tiny
//! regularization of each step's rates towards their init, so wide quotes never move them: absolute on the forward, so
//! a steep carry costs no more per bp than a flat one, and squared on the discount. The discount's rates are fitted on
//! a sigmoid between 0 and a cap, so money is never worth more later; the forward's carry takes either sign. With no
//! quotes the fit is its init.
use crate::fitters::line_search::{CappedLineSearch, LINE_SEARCH_MAX_ITERS};
use crate::fitters::step_rates::{StepRates, TailExtrapolation};
use crate::SEC_PER_YEAR;
use anyhow::{anyhow, bail, Result};
use argmin::core::{CostFunction, Executor, Gradient, State};
use argmin::solver::linesearch::MoreThuenteLineSearch;
use argmin::solver::quasinewton::BFGS;
use ndarray::{Array1, Array2};
use std::collections::BTreeMap;

const BP: f64 = 1e-4;
const FIT_MAX_ITERS: u64 = 500;
/// A step's discount starts at least this share of the cap from either end, where its sigmoid still has a slope: an
/// init at an end, e.g. averaged from fits held at 0, would start it where it cannot move.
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
}

impl Default for ForwardRateFitCostConfig {
    fn default() -> Self {
        Self {
            bbo_cost: 1e-3,
            buffer_bp: 1.0,
            // a hundredth of one quote's miss: never outvotes a quote
            fwd_reg_cost: 1e-5,
            // a discount 1% off its init for a year costs a tenth of one quote's 1 bp miss
            disc_reg_cost: 1e-8,
            disc_cap: 0.20,
            // one odd last expiry moves an average far less than the last step
            fwd_tail: TailExtrapolation::FlatZeroRate,
            disc_tail: TailExtrapolation::FlatZeroRate,
            smoothing_bp: 0.5,
        }
    }
}

impl ForwardRateFitCostConfig {
    /// A quote tightened by `buffer_bp` of spot on each side, at most to the mid. Missing sides stay missing.
    fn buffered_bbo(&self, (bid, ask): (f64, f64), spot: f64) -> (f64, f64) {
        let (has_bid, has_ask) = (bid != 0.0, ask != f64::MAX);
        let buffer = self.buffer_bp * BP * spot;
        let buffer = if has_bid && has_ask {
            buffer.min(0.5 * (ask - bid).max(0.0))
        } else {
            buffer
        };
        (
            if has_bid { bid + buffer } else { bid },
            if has_ask { ask - buffer } else { ask },
        )
    }
}

#[derive(Clone, Debug, Default)]
pub struct CostBreakdown {
    pub bbo: f64,
    pub fwd_reg: f64,
    pub disc_reg: f64,
    pub total: f64,
}

/// The quotes of one expiry (sec) and forward expiry (sec): a future's, or an option expiry's pairs.
#[derive(Clone, Debug)]
pub struct ExpiryFit {
    pub expiry: i64,
    pub fwd_expiry: i64,
    pub forward: f64,
    pub discount: f64,
    pub quotes: usize,
    pub outside: usize,
    /// Of the misses beyond the raw bids and asks, bp of spot.
    pub rms_miss_bp: f64,
}

#[derive(Clone, Debug)]
pub struct ForwardRateFit {
    pub fwd: StepRates,
    pub disc: StepRates,
    pub cost: CostBreakdown,
    pub expiries: Vec<ExpiryFit>,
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
    expiries: Vec<i64>,         // sorted: every quote's forward expiry (sec), a step of both curves
    bids: Vec<f64>,             // futures and pairs' parity forwards; 0 is no bid
    asks: Vec<f64>,             // f64::MAX is no ask
    strikes: Vec<f64>,          // 0 for a future
    quote_expiries: Vec<i64>,   // each quote's own expiry (sec), where its discount is read
    fwd_expiry_idx: Vec<usize>, // each quote's forward expiry's index in expiries
    is_futures: Vec<bool>,
}

impl ForwardRateFitter {
    /// A fitter with no quotes yet. Each step starts from, and is regularized towards, its init curve's average rate
    /// over it: e.g. `StepRates::new_flat` of the 30-day mean funding rate, or each expiry's time-weighted average of
    /// its recent fits. The discount's init rates lie between 0 and its cap.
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
        if let Some(rate) = init_disc.rates.iter().find(|&&rate| !(rate > 0.0 && rate < cost_cfg.disc_cap)) {
            bail!(
                "discount init rates lie between 0 and the cap {}, got {rate}",
                cost_cfg.disc_cap
            );
        }
        Ok(Self {
            ref_sec,
            spot,
            init_fwd,
            init_disc,
            cost_cfg,
            expiries: vec![],
            bids: vec![],
            asks: vec![],
            strikes: vec![],
            quote_expiries: vec![],
            fwd_expiry_idx: vec![],
            is_futures: vec![],
        })
    }

    /// As the surface fitter takes quotes: a bid of 0 is no bid and an ask of f64::MAX no ask. `fwd_expiries` are
    /// where each quote's forward is read: its own expiry, or for an option on a future that future's. Calls and puts
    /// are paired by expiry, forward expiry and strike; a future's strike is ignored.
    pub fn with_quotes(
        mut self,
        bids: Array1<f64>,
        asks: Array1<f64>,
        strikes: Array1<f64>,
        expiries: Array1<i64>,
        fwd_expiries: Array1<i64>,
        kinds: Array1<QuoteKind>,
    ) -> Result<Self> {
        let n = bids.len();
        if [
            asks.len(),
            strikes.len(),
            expiries.len(),
            fwd_expiries.len(),
            kinds.len(),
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
                    pair[(kind == QuoteKind::Put) as usize] = (bids[i], asks[i]);
                }
            }
        }
        for (key, [(call_bid, call_ask), (put_bid, put_ask)]) in pairs {
            // the forward's bid sells the call and buys the put
            let bid = if call_bid != 0.0 && put_ask != f64::MAX {
                call_bid - put_ask
            } else {
                0.0
            };
            let ask = if call_ask != f64::MAX && put_bid != 0.0 {
                call_ask - put_bid
            } else {
                f64::MAX
            };
            quotes.insert(key, (bid, ask));
        }
        quotes.retain(|_, (bid, ask)| *bid != 0.0 || *ask != f64::MAX);

        self.expiries = quotes.keys().map(|&(_, fwd_expiry, _)| fwd_expiry).collect();
        self.expiries.sort_unstable();
        self.expiries.dedup();
        let step_of = |expiry: i64| self.expiries.partition_point(|&e| e < expiry);
        self.fwd_expiry_idx = quotes.keys().map(|&(_, fwd_expiry, _)| step_of(fwd_expiry)).collect();
        self.quote_expiries = quotes.keys().map(|&(expiry, _, _)| expiry).collect();
        self.is_futures = quotes.keys().map(|&(_, _, strike)| strike == 0).collect();
        self.bids = quotes.values().map(|&(bid, _)| bid).collect();
        self.asks = quotes.values().map(|&(_, ask)| ask).collect();
        self.strikes = quotes.keys().map(|&(_, _, strike)| f64::from_bits(strike)).collect();
        Ok(self)
    }

    /// Fits the steps shortest first, each with the ones before held, then carries both curves on past the last.
    pub fn fit(&self) -> Result<ForwardRateFit> {
        if self.expiries.is_empty() {
            return Ok(self.report(self.init_fwd.clone(), self.init_disc.clone(), CostBreakdown::default()));
        }
        let years = self.step_years();
        let (mut fwd_rates, mut disc_rates): (Vec<f64>, Vec<f64>) = (vec![], vec![]);
        let mut cost = CostBreakdown::default();
        for k in 0..self.expiries.len() {
            let ((fwd_rate, disc_rate), step_cost) = self.step_fitter(k, &fwd_rates, &disc_rates, &years).fit()?;
            fwd_rates.push(fwd_rate);
            disc_rates.push(disc_rate);
            cost.bbo += step_cost.bbo;
            cost.fwd_reg += step_cost.fwd_reg;
            cost.disc_reg += step_cost.disc_reg;
            cost.total += step_cost.total;
        }
        let curve = |rates: Vec<f64>, tail: TailExtrapolation| StepRates {
            start_sec: self.ref_sec,
            expiries: self.expiries.clone(),
            rates,
            tail,
        };
        let (fwd, disc) = (
            curve(fwd_rates, self.cost_cfg.fwd_tail),
            curve(disc_rates, self.cost_cfg.disc_tail),
        );
        Ok(self.report(fwd, disc, cost))
    }

    /// Each step's length, years.
    fn step_years(&self) -> Vec<f64> {
        let mut prev = self.ref_sec;
        self.expiries
            .iter()
            .map(|&expiry| (expiry - std::mem::replace(&mut prev, expiry)) as f64 / SEC_PER_YEAR)
            .collect()
    }

    /// Step `k`'s problem: the quotes whose forward is read at its end, with the fitted steps before it held.
    fn step_fitter(&self, k: usize, fwd_rates: &[f64], disc_rates: &[f64], years: &[f64]) -> StepFitter {
        let held = |rates: &[f64], steps: usize| -> f64 { rates[..steps].iter().zip(years).map(|(r, y)| r * y).sum() };
        let step_start = |d: usize| if d == 0 { self.ref_sec } else { self.expiries[d - 1] };
        let init_rate = |init: &StepRates| init.integral(step_start(k), self.expiries[k]) / years[k];
        let quotes: Vec<usize> = (0..self.bids.len()).filter(|&i| self.fwd_expiry_idx[i] == k).collect();
        // each pair's discount before this step's rate acts on it, and the share of the step it acts over: a pair
        // expiring in an earlier step reads held rates alone
        let (disc_starts, disc_shares): (Vec<f64>, Vec<f64>) = quotes
            .iter()
            .map(|&i| {
                let d = self.expiries.partition_point(|&e| e < self.quote_expiries[i]);
                let share = (self.quote_expiries[i] - step_start(d)) as f64 / SEC_PER_YEAR / years[d];
                match d == k {
                    true => ((-held(disc_rates, k)).exp(), share),
                    false => ((-(held(disc_rates, d) + disc_rates[d] * share * years[d])).exp(), 0.0),
                }
            })
            .unzip();
        StepFitter {
            cost_cfg: self.cost_cfg.clone(),
            spot: self.spot,
            years: years[k],
            fwd_start: self.spot * held(fwd_rates, k).exp(),
            fwd_init: init_rate(&self.init_fwd),
            disc_init: init_rate(&self.init_disc),
            bids: quotes.iter().map(|&i| self.bids[i]).collect(),
            asks: quotes.iter().map(|&i| self.asks[i]).collect(),
            strikes: quotes.iter().map(|&i| self.strikes[i]).collect(),
            is_futures: quotes.iter().map(|&i| self.is_futures[i]).collect(),
            disc_starts,
            disc_shares,
        }
    }

    /// bp of spot `px` lies above the ask (positive) or under the bid (negative); 0 inside.
    fn miss_bp((bid, ask): (f64, f64), px: f64, spot: f64) -> f64 {
        let under = if bid != 0.0 { (bid - px).max(0.0) } else { 0.0 };
        let over = (px - ask).max(0.0);
        (over - under) / (spot * BP)
    }

    /// The fit with each expiry's forward, discount factor and misses against the raw quotes.
    fn report(&self, fwd: StepRates, disc: StepRates, cost: CostBreakdown) -> ForwardRateFit {
        // (expiry, forward expiry) -> (quotes, outside, sum of squared misses)
        let mut expiries: BTreeMap<(i64, i64), (usize, usize, f64)> = BTreeMap::new();
        for i in 0..self.bids.len() {
            let (expiry, fwd_expiry) = (self.quote_expiries[i], self.expiries[self.fwd_expiry_idx[i]]);
            let forward = self.spot * fwd.growth(self.ref_sec, fwd_expiry);
            let px = if self.is_futures[i] {
                forward
            } else {
                disc.discount(self.ref_sec, expiry) * (forward - self.strikes[i])
            };
            let miss = Self::miss_bp((self.bids[i], self.asks[i]), px, self.spot);
            let (quotes, outside, sum_sq) = expiries.entry((expiry, fwd_expiry)).or_default();
            *quotes += 1;
            *outside += (miss != 0.0) as usize;
            *sum_sq += miss * miss;
        }
        let expiries = expiries
            .into_iter()
            .map(|((expiry, fwd_expiry), (quotes, outside, sum_sq))| ExpiryFit {
                expiry,
                fwd_expiry,
                forward: self.spot * fwd.growth(self.ref_sec, fwd_expiry),
                discount: disc.discount(self.ref_sec, expiry),
                quotes,
                outside,
                rms_miss_bp: (sum_sq / quotes as f64).sqrt(),
            })
            .collect();
        ForwardRateFit {
            fwd,
            disc,
            cost,
            expiries,
        }
    }
}

/// One step's fit: its forward rate and discount rate against the quotes read at its end, the steps before it held.
/// The parameters are the bp of forward the step's forward rate carries spot over it, and the discount rate's logit
/// of the cap, so the rate stays between 0 and the cap.
#[derive(Clone)]
struct StepFitter {
    cost_cfg: ForwardRateFitCostConfig,
    spot: f64,
    years: f64,     // the step's length
    fwd_start: f64, // the forward where the step starts
    fwd_init: f64,  // the rates the step starts from and is regularized towards
    disc_init: f64,
    bids: Vec<f64>,    // the step's futures and pairs' parity forwards; 0 is no bid
    asks: Vec<f64>,    // f64::MAX is no ask
    strikes: Vec<f64>, // 0 for a future
    is_futures: Vec<bool>,
    disc_starts: Vec<f64>, // each pair's discount factor before the step's rate acts on it
    disc_shares: Vec<f64>, // the share of the step's length the step's rate acts on each pair over
}

impl StepFitter {
    /// The step's (forward rate, discount rate) and its cost.
    fn fit(self) -> Result<((f64, f64), CostBreakdown)> {
        let start = self.disc_start();
        let logit = (start / (self.cost_cfg.disc_cap - start)).ln();
        let initial_param = Array1::from(vec![self.fwd_init * self.years / BP, logit]);
        let param = self.run_bfgs(initial_param)?;
        Ok((
            (param[0] * BP / self.years, self.disc_rate(param[1])),
            self.cost_breakdown(&param),
        ))
    }

    /// The discount rate the step starts at: its init, kept off the sigmoid's ends.
    fn disc_start(&self) -> f64 {
        let cap = self.cost_cfg.disc_cap;
        self.disc_init.clamp(DISC_START_MARGIN * cap, (1.0 - DISC_START_MARGIN) * cap)
    }

    fn disc_rate(&self, logit: f64) -> f64 {
        self.cost_cfg.disc_cap / (1.0 + (-logit).exp())
    }

    /// Each quote's price, and the forward at the step's end.
    fn prices(&self, param: &Array1<f64>) -> (Vec<f64>, f64) {
        let (forward, rate) = (self.fwd_start * (param[0] * BP).exp(), self.disc_rate(param[1]));
        let prices = (0..self.bids.len())
            .map(|i| match self.is_futures[i] {
                true => forward,
                false => {
                    self.disc_starts[i] * (-rate * self.disc_shares[i] * self.years).exp() * (forward - self.strikes[i])
                }
            })
            .collect();
        (prices, forward)
    }

    fn miss_bp(&self, i: usize, px: f64) -> f64 {
        let bbo = self.cost_cfg.buffered_bbo((self.bids[i], self.asks[i]), self.spot);
        ForwardRateFitter::miss_bp(bbo, px, self.spot)
    }

    fn cost_breakdown(&self, param: &Array1<f64>) -> CostBreakdown {
        let eps = self.cost_cfg.smoothing_bp;
        let (prices, _) = self.prices(param);
        let bbo = self.cost_cfg.bbo_cost
            * prices.iter().enumerate().map(|(i, &px)| smooth_abs(self.miss_bp(i, px), eps)).sum::<f64>();
        let fwd_reg = self.cost_cfg.fwd_reg_cost * smooth_abs(param[0] - self.fwd_init * self.years / BP, eps);
        let rate_off = (self.disc_rate(param[1]) - self.disc_init) / BP;
        let disc_reg = self.cost_cfg.disc_reg_cost * rate_off * rate_off * self.years;
        CostBreakdown {
            bbo,
            fwd_reg,
            disc_reg,
            total: bbo + fwd_reg + disc_reg,
        }
    }

    /// BFGS from the inits. A gradient of one quote's miss first steps the forward by a bp, and the discount rate by
    /// what moves the step's discount a bp at its start.
    fn run_bfgs(&self, initial_param: Array1<f64>) -> Result<Array1<f64>> {
        let start = self.disc_start();
        let bp_per_logit = start * (1.0 - start / self.cost_cfg.disc_cap) * self.years / BP;
        let inv_hessian =
            Array2::from_diag(&Array1::from(vec![1.0, 1.0 / (bp_per_logit * bp_per_logit)])) / self.cost_cfg.bbo_cost;
        let more_thuente = MoreThuenteLineSearch::<Array1<f64>, Array1<f64>, f64>::new();
        let solver = BFGS::new(CappedLineSearch::new(more_thuente, LINE_SEARCH_MAX_ITERS));
        let result = Executor::new(self.clone(), solver)
            .configure(|state| state.param(initial_param).inv_hessian(inv_hessian).max_iters(FIT_MAX_ITERS))
            .run()?;
        result.state.get_best_param().cloned().ok_or_else(|| anyhow!("BFGS returned no parameters"))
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
            if self.is_futures[i] {
                d_fwd += cost_per_px * forward * BP;
            } else {
                let disc_factor = self.disc_starts[i] * (-rate * self.disc_shares[i] * self.years).exp();
                d_fwd += cost_per_px * disc_factor * forward * BP;
                d_logit -= cost_per_px * px * self.disc_shares[i] * self.years * rate_per_logit;
            }
        }
        d_fwd += self.cost_cfg.fwd_reg_cost * smooth_abs_slope(param[0] - self.fwd_init * self.years / BP, eps);
        d_logit += 2.0 * self.cost_cfg.disc_reg_cost * (rate - self.disc_init) / (BP * BP) * self.years * rate_per_logit;
        Ok(Array1::from(vec![d_fwd, d_logit]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_steps_gradient_is_its_cost_slope() {
        // BFGS steps along the analytic gradient: one that disagrees with the cost stops a step's fit short. A future
        // and two pairs, one expiring inside the step and one before it, at either side of their quotes
        let step = StepFitter {
            cost_cfg: ForwardRateFitCostConfig::default(),
            spot: 100.0,
            years: 30.0 / 365.0,
            fwd_start: 100.2,
            fwd_init: 0.05,
            disc_init: 0.04,
            bids: vec![100.9, 11.5, 0.4],
            asks: vec![101.0, 11.6, 0.5],
            strikes: vec![0.0, 90.0, 110.0],
            is_futures: vec![true, false, false],
            disc_starts: vec![1.0, 0.998, 0.995],
            disc_shares: vec![0.0, 0.6, 0.0],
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
