//! A curve of stepwise (piecewise flat) instantaneous rates, as rates desks bootstrap them: each rate holds from the
//! previous expiry up to its own, and past the last the curve extrapolates its steps. Between expiries, log discount
//! factors and log forwards are linear in time.
//!
//! The steps are fixed in calendar time, so as time passes the front step rolls off: a curve read after its first
//! expiry carries at the second step's rate, without a refit.
use crate::SEC_PER_YEAR;
use serde::{Deserialize, Serialize};

/// How a curve carries on past its last expiry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TailExtrapolation {
    /// At the last step's rate.
    FlatFwdRate,
    /// At the average rate from the curve's start to its last expiry: one step's odd rate moves it far less.
    FlatZeroRate,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StepRates {
    /// When the first step starts, sec: `FlatZeroRate` averages from here.
    pub start_sec: i64,
    /// Sorted and unique, sec; at least one.
    pub expiries: Vec<i64>,
    /// `rates[i]` holds up to `expiries[i]`, from `expiries[i - 1]`; the first from any time before.
    pub rates: Vec<f64>,
    pub tail: TailExtrapolation,
}

impl StepRates {
    /// One rate for all time: a single step to the last representable second.
    pub fn new_flat(rate: f64) -> Self {
        Self {
            start_sec: 0,
            expiries: vec![i64::MAX],
            rates: vec![rate],
            tail: TailExtrapolation::FlatFwdRate,
        }
    }

    /// The rate past the last expiry.
    pub fn tail_rate(&self) -> f64 {
        let last = *self.expiries.last().expect("a curve has a step");
        match self.tail {
            TailExtrapolation::FlatFwdRate => *self.rates.last().expect("a rate per expiry"),
            TailExtrapolation::FlatZeroRate => {
                self.steps_integral(self.start_sec, last) / ((last - self.start_sec) as f64 / SEC_PER_YEAR)
            }
        }
    }

    /// The rate integrated from `from_sec` to `to_sec`, rate × years; 0 unless `to_sec` is later.
    pub fn integral(&self, from_sec: i64, to_sec: i64) -> f64 {
        let last = *self.expiries.last().expect("a curve has a step");
        let years_past_last = (to_sec - from_sec.max(last)).max(0) as f64 / SEC_PER_YEAR;
        let tail = if years_past_last > 0.0 {
            self.tail_rate() * years_past_last
        } else {
            0.0
        };
        self.steps_integral(from_sec, to_sec.min(last)) + tail
    }

    /// The steps' rates integrated from `from_sec` to `to_sec`, up to the last expiry.
    fn steps_integral(&self, from_sec: i64, to_sec: i64) -> f64 {
        let mut sum = 0.0;
        let mut start = from_sec;
        for (&expiry, &rate) in self.expiries.iter().zip(&self.rates) {
            if start >= to_sec {
                break;
            }
            if expiry > start {
                let end = expiry.min(to_sec);
                sum += rate * (end - start) as f64;
                start = end;
            }
        }
        sum / SEC_PER_YEAR
    }

    /// What a forward curve carries spot by: exp(∫ rate dt).
    pub fn growth(&self, from_sec: i64, to_sec: i64) -> f64 {
        self.integral(from_sec, to_sec).exp()
    }

    /// A discount curve's factor: exp(-∫ rate dt).
    pub fn discount(&self, from_sec: i64, to_sec: i64) -> f64 {
        (-self.integral(from_sec, to_sec)).exp()
    }
}
