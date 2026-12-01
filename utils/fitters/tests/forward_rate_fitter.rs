use super::{expiry, REF_SEC};
use crate::black76::OptionContract;
use crate::fitters::forward_rate_fitter::{ForwardRateFit, ForwardRateFitCostConfig, ForwardRateFitter, QuoteKind};
use crate::fitters::step_rates::{StepRates, TailExtrapolation};
use crate::SEC_PER_YEAR;
use ndarray::Array1;

const SPOT: f64 = 100.0;
const FWD_GUESS: f64 = 0.05;
const DISC_GUESS: f64 = 0.039;
const STRIKES: [f64; 5] = [70.0, 85.0, 100.0, 115.0, 130.0];

fn tau(expiry: i64) -> f64 {
    (expiry - REF_SEC) as f64 / SEC_PER_YEAR
}

/// Quotes as the fitter takes them.
#[derive(Default, Clone)]
struct Quotes {
    bids: Vec<f64>,
    asks: Vec<f64>,
    strikes: Vec<f64>,
    expiries: Vec<i64>,
    fwd_expiries: Vec<i64>,
    kinds: Vec<QuoteKind>,
    mark_vols: Vec<f64>,
}

impl Quotes {
    fn push(&mut self, kind: QuoteKind, strike: f64, expiry: i64, fwd_expiry: i64, mid: f64, half_spread: f64) {
        self.bids.push(mid - half_spread);
        self.asks.push(mid + half_spread);
        self.strikes.push(strike);
        self.expiries.push(expiry);
        self.fwd_expiries.push(fwd_expiry);
        self.kinds.push(kind);
        self.mark_vols.push(0.0);
    }

    /// A call and a put whose parity forward is `half_spread_bp` of spot wide on each side.
    fn push_pair(&mut self, strike: f64, expiry: i64, fwd_expiry: i64, fwd: f64, disc: f64, half_spread_bp: f64) {
        let (time_value, half_spread) = (2.0, 0.5 * half_spread_bp * 1e-4 * SPOT);
        let call = disc * (fwd - strike).max(0.0) + time_value;
        let put = disc * (strike - fwd).max(0.0) + time_value;
        self.push(QuoteKind::Call, strike, expiry, fwd_expiry, call, half_spread);
        self.push(QuoteKind::Put, strike, expiry, fwd_expiry, put, half_spread);
    }

    fn fit_from(
        self,
        init_fwd: StepRates,
        init_disc: StepRates,
        cost_cfg: ForwardRateFitCostConfig,
    ) -> anyhow::Result<ForwardRateFit> {
        ForwardRateFitter::new(REF_SEC, SPOT, init_fwd, init_disc, cost_cfg)?
            .with_quotes(
                Array1::from(self.bids),
                Array1::from(self.asks),
                Array1::from(self.strikes),
                Array1::from(self.expiries),
                Array1::from(self.fwd_expiries),
                Array1::from(self.kinds),
                Array1::from(self.mark_vols),
            )?
            .fit()
    }

    /// From flat inits: the forward's guess, and `disc_guess`.
    fn fit(self, disc_guess: f64, cost_cfg: ForwardRateFitCostConfig) -> ForwardRateFit {
        self.fit_from(
            StepRates::new_flat(FWD_GUESS),
            StepRates::new_flat(disc_guess),
            cost_cfg,
        )
        .unwrap()
    }
}

/// The curves a test market is priced off.
struct Truth {
    fwd: StepRates,
    disc: StepRates,
    expiries: Vec<i64>,
}

impl Truth {
    fn new_flat(fwd_rate: f64, disc_rate: f64, expiries: Vec<i64>) -> Self {
        Self {
            fwd: StepRates::new_flat(fwd_rate),
            disc: StepRates::new_flat(disc_rate),
            expiries,
        }
    }

    /// A day at 30%, then -5%, 12%, 4%, a quarter backwardated at -20% as oil can be, and 6% to half a year;
    /// discounted at 4.5%.
    fn new_kinked() -> Self {
        let expiries: Vec<i64> = [1, 3, 7, 30, 90, 180].map(expiry).to_vec();
        let rates = vec![0.30, -0.05, 0.12, 0.04, -0.20, 0.06];
        let fwd = StepRates {
            ref_sec: REF_SEC,
            expiries: expiries.clone(),
            rates,
            tail: TailExtrapolation::FlatFwdRate,
        };
        Self {
            fwd,
            disc: StepRates::new_flat(0.045),
            expiries,
        }
    }

    fn forward(&self, expiry: i64) -> f64 {
        SPOT * self.fwd.growth(REF_SEC, expiry)
    }

    /// A future and a call and put pair at each strike, per expiry.
    fn to_quotes(&self, future_bp: f64, pair_bp: f64) -> Quotes {
        let mut quotes = Quotes::default();
        for &expiry in &self.expiries {
            quotes.push(
                QuoteKind::Future,
                0.0,
                expiry,
                expiry,
                self.forward(expiry),
                future_bp * 1e-4 * SPOT,
            );
            for strike in STRIKES {
                quotes.push_pair(
                    strike,
                    expiry,
                    expiry,
                    self.forward(expiry),
                    self.disc.discount(REF_SEC, expiry),
                    pair_bp,
                );
            }
        }
        quotes
    }

    /// Futures alone, `half_spread_bp` wide on each side.
    fn to_futures(&self, half_spread_bp: f64) -> Quotes {
        let mut quotes = Quotes::default();
        for &expiry in &self.expiries {
            quotes.push(
                QuoteKind::Future,
                0.0,
                expiry,
                expiry,
                self.forward(expiry),
                half_spread_bp * 1e-4 * SPOT,
            );
        }
        quotes
    }

    /// Calls and puts at `expiry` priced at `vol`: ITM legs `itm_half_spread` wide on each side, OTM legs
    /// `otm_half_spread` (a bid under 0 is no bid), each marked at `mark_vol`.
    fn to_black_quotes(
        &self,
        expiry: i64,
        vol: f64,
        (itm_half_spread, otm_half_spread): (f64, f64),
        mark_vol: f64,
    ) -> Quotes {
        let (fwd, disc) = (self.forward(expiry), self.disc.discount(REF_SEC, expiry));
        let mut quotes = Quotes::default();
        for strike in STRIKES {
            for kind in [QuoteKind::Call, QuoteKind::Put] {
                let contract = OptionContract {
                    strike,
                    expiry_sec: (expiry - REF_SEC) as f64,
                    is_call: kind == QuoteKind::Call,
                };
                let is_otm = contract.is_call == (strike > fwd);
                let half_spread = if is_otm { otm_half_spread } else { itm_half_spread };
                quotes.push(
                    kind,
                    strike,
                    expiry,
                    expiry,
                    disc * contract.price(fwd, vol),
                    half_spread,
                );
                let last = quotes.bids.len() - 1;
                quotes.bids[last] = quotes.bids[last].max(0.0);
                quotes.mark_vols[last] = mark_vol;
            }
        }
        quotes
    }

    fn forward_bp_off(&self, fit: &ForwardRateFit, expiry: i64) -> f64 {
        (SPOT * fit.fwd.growth(REF_SEC, expiry) / self.forward(expiry) - 1.0) / 1e-4
    }
}

#[test]
fn with_no_quotes_the_fit_is_its_init() {
    // a hardcoded rate, e.g. 10.95% funding, is a flat init and no quotes; a curve init comes back as it is
    let init_fwd = StepRates {
        ref_sec: REF_SEC,
        expiries: vec![expiry(7), expiry(30)],
        rates: vec![0.1095, 0.08],
        tail: TailExtrapolation::FlatZeroRate,
    };
    let fit = Quotes::default()
        .fit_from(
            init_fwd.clone(),
            StepRates::new_flat(DISC_GUESS),
            ForwardRateFitCostConfig::default(),
        )
        .unwrap();
    assert_eq!(fit.fwd, init_fwd);
    assert_eq!(fit.disc, StepRates::new_flat(DISC_GUESS));
}

#[test]
fn wide_books_leave_every_rate_at_its_guess() {
    // books 3% wide around a 10% carry and a 6% discount have the 5% and 3.9% guesses inside them: nothing in them may
    // move a rate
    let truth = Truth::new_flat(0.10, 0.06, [7, 30, 90].map(expiry).to_vec());
    let fit = truth.to_quotes(300.0, 300.0).fit(DISC_GUESS, ForwardRateFitCostConfig::default());
    for (curve, guess) in [(&fit.fwd, FWD_GUESS), (&fit.disc, DISC_GUESS)] {
        let rates = curve.rates.iter().copied().chain([curve.tail_rate()]);
        assert!(rates.into_iter().all(|rate| (rate - guess).abs() < 1e-9), "{curve:?}");
    }
    assert_eq!(fit.cost.bbo, 0.0);
}

#[test]
fn each_step_starts_from_its_init_curves_rate_over_it() {
    // an init curve, e.g. recent fits averaged: 4% to a month, 8% to three, averaging 6.67% past them. Since it was
    // made, a two-month and a four-month expiry were listed: in wide books each step stays at the init curve's rate
    // over it, the four-month one at its tail
    let init_fwd = StepRates {
        ref_sec: REF_SEC,
        expiries: vec![expiry(30), expiry(90)],
        rates: vec![0.04, 0.08],
        tail: TailExtrapolation::FlatZeroRate,
    };
    let truth = Truth::new_flat(0.10, 0.045, [30, 60, 90, 120].map(expiry).to_vec());
    let rates = truth
        .to_quotes(300.0, 300.0)
        .fit_from(
            init_fwd,
            StepRates::new_flat(DISC_GUESS),
            ForwardRateFitCostConfig::default(),
        )
        .unwrap()
        .fwd
        .rates;
    let tail = (0.04 * 30.0 + 0.08 * 60.0) / 90.0;
    let want = [0.04, 0.08, 0.08, tail];
    assert!(
        rates.iter().zip(want).all(|(got, want)| (got - want).abs() < 1e-9),
        "{rates:?}"
    );
}

#[test]
fn every_expiry_of_a_kinked_curve_is_fitted_within_its_quotes() {
    // each expiry has its own step, so no expiry is traded off against another, as one curve shape across expiries
    // (Haruko's SR) had to be, and needed offsets for. Futures are quoted 1 bp each side: a forward within 1 bp of
    // them is inside their books
    let truth = Truth::new_kinked();
    let fit = truth.to_quotes(1.0, 5.0).fit(DISC_GUESS, ForwardRateFitCostConfig::default());
    for &expiry in &truth.expiries {
        let off = truth.forward_bp_off(&fit, expiry);
        assert!(off.abs() < 1.0, "forward {off:.2} bp off at {expiry}");
    }
}

#[test]
fn each_tail_carries_the_curve_past_its_last_expiry() {
    // the kinked curve's last step is 6%, and its average rate to half a year 2.1%
    let truth = Truth::new_kinked();
    let last = *truth.expiries.last().unwrap();
    let zero_rate = truth.fwd.integral(REF_SEC, last) / tau(last);
    for (tail, want) in [
        (TailExtrapolation::FlatFwdRate, 0.06),
        (TailExtrapolation::FlatZeroRate, zero_rate),
    ] {
        let cost_cfg = ForwardRateFitCostConfig {
            fwd_tail: tail,
            ..ForwardRateFitCostConfig::default()
        };
        let fit = truth.to_quotes(1.0, 5.0).fit(DISC_GUESS, cost_cfg);
        assert!(
            (fit.fwd.tail_rate() - want).abs() < 2e-4,
            "{tail:?}: tail {} vs {want}",
            fit.fwd.tail_rate()
        );
    }
}

#[test]
fn a_wide_expiry_stays_at_its_init_and_the_next_quoted_one_catches_up() {
    // 4% to a month then 8%; the two-month future is quoted 5% wide. Fitted shortest first, the two-month step stays at
    // the 5% guess and the three-month step takes the whole catch-up: 11% to meet its future
    let expiries: Vec<i64> = [30, 60, 90].map(expiry).to_vec();
    let fwd = StepRates {
        ref_sec: REF_SEC,
        expiries: expiries.clone(),
        rates: vec![0.04, 0.08, 0.08],
        tail: TailExtrapolation::FlatFwdRate,
    };
    let truth = Truth {
        fwd,
        disc: StepRates::new_flat(0.045),
        expiries,
    };
    let mut quotes = truth.to_futures(0.5);
    quotes.bids[1] -= 2.5;
    quotes.asks[1] += 2.5;
    let fit = quotes.fit(DISC_GUESS, ForwardRateFitCostConfig::default());
    let rates = &fit.fwd.rates;
    assert!(
        (rates[1] - FWD_GUESS).abs() < 1e-9 && (rates[2] - 0.11).abs() < 0.002,
        "{rates:?}"
    );
    assert!(truth.forward_bp_off(&fit, expiry(90)).abs() < 1.0);
}

#[test]
fn discount_rates_stay_positive() {
    // pairs priced on a -2% discount, tight enough to outvote the 3.9% guess: fitted on a sigmoid, the discount's rates
    // cannot go under 0, as money is not worth more later. No positive rate meets those pairs, so at half a year they
    // disagree by up to (F - K) x 1% between strikes, and the forward lands at their median, within 2 bp of the future
    let truth = Truth {
        disc: StepRates::new_flat(-0.02),
        ..Truth::new_flat(0.05, 0.0, [30, 90, 180].map(expiry).to_vec())
    };
    let fit = truth.to_quotes(0.5, 1.0).fit(DISC_GUESS, ForwardRateFitCostConfig::default());
    let rates = fit.disc.rates.iter().copied().chain([fit.disc.tail_rate()]);
    assert!(rates.into_iter().all(|rate| rate > 0.0), "{:?}", fit.disc);
    for &expiry in &truth.expiries {
        let off = truth.forward_bp_off(&fit, expiry);
        assert!(off.abs() < 2.0, "forward {off:.2} bp off at {expiry}");
    }
}

#[test]
fn inits_are_valid_curves_with_discount_rates_within_zero_and_the_cap() {
    let cost_cfg = ForwardRateFitCostConfig::default();
    let new = |init_fwd, init_disc| ForwardRateFitter::new(REF_SEC, SPOT, init_fwd, init_disc, cost_cfg.clone());
    let disc = |rate| StepRates {
        ref_sec: REF_SEC,
        expiries: vec![expiry(7), expiry(30)],
        rates: vec![DISC_GUESS, rate],
        tail: TailExtrapolation::FlatFwdRate,
    };
    for bad in [-0.01, 0.25] {
        assert!(new(StepRates::new_flat(FWD_GUESS), disc(bad)).is_err(), "{bad}");
    }
    // a fit may land on either end of the discount's range, and the next pass starts from it
    for end in [0.0, cost_cfg.disc_cap] {
        let quotes = Truth::new_flat(0.05, 0.04, vec![expiry(30)]).to_quotes(1.0, 5.0);
        let fit = quotes.fit_from(StepRates::new_flat(FWD_GUESS), disc(end), cost_cfg.clone());
        assert!(
            fit.is_ok_and(|fit| fit.disc.rates.iter().all(|rate| rate.is_finite())),
            "{end}"
        );
    }
    let unsorted = StepRates {
        expiries: vec![expiry(30), expiry(7)],
        ..disc(DISC_GUESS)
    };
    assert!(new(unsorted, StepRates::new_flat(DISC_GUESS)).is_err());
}

#[test]
fn a_bad_quote_is_outvoted_by_its_expiry() {
    // one pair at a month quoted 50 bp of spot above the market: four good pairs and the future, all tight, hold the
    // forward, where a squared loss would split the difference. Wide good pairs would only resist past their edges,
    // leaving the bad pair against the future alone
    let truth = Truth::new_kinked();
    let mut quotes = truth.to_quotes(1.0, 1.0);
    let month = expiry(30);
    for i in 0..quotes.bids.len() {
        if quotes.expiries[i] == month && quotes.strikes[i] == 115.0 && quotes.kinds[i] == QuoteKind::Call {
            quotes.bids[i] += 0.5;
            quotes.asks[i] += 0.5;
        }
    }
    let off = truth.forward_bp_off(&quotes.fit(DISC_GUESS, ForwardRateFitCostConfig::default()), month);
    assert!(off.abs() < 1.0, "forward {off:.2} bp off at a month");
}

#[test]
fn options_on_a_future_read_its_forward_and_their_own_discount() {
    // two option expiries on one future: the curves step only at the future, whose forward their parity pins, and
    // each option expiry reads the discount off that one step
    let (future, early, late) = (expiry(200), expiry(30), expiry(180));
    let truth = Truth::new_flat(0.08, 0.045, vec![future]);
    let mut quotes = Quotes::default();
    quotes.push(QuoteKind::Future, 0.0, future, future, truth.forward(future), 1.0);
    for option_expiry in [early, late] {
        let disc = truth.disc.discount(REF_SEC, option_expiry);
        for strike in STRIKES {
            quotes.push_pair(strike, option_expiry, future, truth.forward(future), disc, 1.0);
        }
    }
    let fit = quotes.fit(DISC_GUESS, ForwardRateFitCostConfig::default());
    assert_eq!(fit.fwd.expiries, vec![future], "one step per forward expiry");
    assert_eq!(fit.disc.expiries, fit.fwd.expiries);
    assert!(truth.forward_bp_off(&fit, future).abs() < 1.0);
    for option_expiry in [early, late] {
        let rate = -fit.disc.discount(REF_SEC, option_expiry).ln() / tau(option_expiry);
        assert!(
            (rate - 0.045).abs() < 0.001,
            "discount rate {rate:.4} to {option_expiry} vs 0.045 (guess {DISC_GUESS})"
        );
    }
}

#[test]
fn otm_legs_banded_by_their_mark_vol_pin_the_forward_their_books_cannot() {
    // a month at 10% carry and no future, options at a 60% vol: ITM legs 5 cents wide on each side, OTM legs 50 cents,
    // as on books whose wings are quoted wide. Their pairs allow any forward within 54 bp, so it stays at the 5% guess,
    // 41 bp low. Banded within a factor 1.1 of the 60% mark, the far OTM legs narrow to a few cents and their pairs
    // allow forwards from 20 bp under to 19 bp over, the discount moving with them
    let month = expiry(30);
    let truth = Truth::new_flat(0.10, DISC_GUESS, vec![month]);
    let off = |mark_vol| {
        let quotes = truth.to_black_quotes(month, 0.6, (0.05, 0.5), mark_vol);
        truth.forward_bp_off(&quotes.fit(DISC_GUESS, ForwardRateFitCostConfig::default()), month)
    };
    let (unmarked, marked) = (off(0.0), off(0.6));
    assert!(unmarked < -30.0, "unmarked forward {unmarked:.1} bp off");
    assert!(marked.abs() < 20.5, "marked forward {marked:.1} bp off");
}

#[test]
fn a_mark_whose_band_crosses_its_book_leaves_the_leg_as_quoted() {
    // one OTM put marked at three times the vol it trades at: its band sits above its ask, so its bid, ask or mark is
    // bad and the leg counts as if it had no mark
    let month = expiry(30);
    let truth = Truth::new_flat(0.10, DISC_GUESS, vec![month]);
    let fit = |put_85_mark| {
        let mut quotes = truth.to_black_quotes(month, 0.6, (0.05, 0.5), 0.6);
        let put_85 = (0..quotes.bids.len()).find(|&i| quotes.strikes[i] == 85.0 && quotes.kinds[i] == QuoteKind::Put);
        quotes.mark_vols[put_85.unwrap()] = put_85_mark;
        quotes.fit(DISC_GUESS, ForwardRateFitCostConfig::default())
    };
    let (crossed, unmarked) = (fit(1.8), fit(0.0));
    assert_eq!(crossed.fwd, unmarked.fwd);
    assert_eq!(crossed.disc, unmarked.disc);
}

#[test]
fn a_mark_iv_factor_of_one_prices_otm_legs_at_their_mark_and_under_one_turns_the_band_off() {
    // at 1 an OTM leg is priced at its mark on the init curves, which still moves the fit; under 1 the books are as
    // quoted
    let month = expiry(30);
    let truth = Truth::new_flat(0.10, DISC_GUESS, vec![month]);
    let fit = |mark_vol, mark_iv_factor| {
        let cost_cfg = ForwardRateFitCostConfig {
            mark_iv_factor,
            ..ForwardRateFitCostConfig::default()
        };
        truth.to_black_quotes(month, 0.6, (0.05, 0.5), mark_vol).fit(DISC_GUESS, cost_cfg)
    };
    let (at_mark, turned_off, unmarked) = (fit(0.6, 1.0), fit(0.6, 0.99), fit(0.0, 1.1));
    assert_ne!(at_mark.fwd, unmarked.fwd);
    assert_eq!(turned_off.fwd, unmarked.fwd);
    assert_eq!(turned_off.disc, unmarked.disc);
}
