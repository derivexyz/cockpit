//! A curve of stepwise (piecewise flat) instantaneous rates, as rates desks bootstrap them: each rate holds from the
//! previous expiry up to its own, and past the last the curve extrapolates its steps. Between expiries, log discount
//! factors and log forwards are linear in time.
//!
//! The steps are fixed in calendar time, so as time passes the front step rolls off: a curve read after its first
//! expiry carries at the second step's rate, without a refit.
use crate::SEC_PER_YEAR;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

/// How a curve carries on past its last expiry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TailExtrapolation {
    /// At the last step's rate.
    FlatFwdRate,
    /// At the average rate from the curve's start to its last expiry: one step's odd rate moves it far less.
    FlatZeroRate,
}

/// 2100-01-01T00:00:00Z, sec: the one expiry of a flat curve. Far enough out to never be reached, yet it fits stores
/// that overflow on `i64::MAX`: u32 seconds (to 2106) and i64 nanoseconds (to 2262).
pub const FLAT_CURVE_EXPIRY_SEC: i64 = 4_102_444_800;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StepRates {
    /// The time the curve is measured from, sec: its first step starts here and `FlatZeroRate` averages from here.
    pub ref_sec: i64,
    /// Sorted and unique, sec; at least one.
    pub expiries: Vec<i64>,
    /// `rates[i]` holds up to `expiries[i]`, from `expiries[i - 1]`; the first from any time before.
    pub rates: Vec<f64>,
    pub tail: TailExtrapolation,
}

impl StepRates {
    pub fn new(ref_sec: i64, expiries: Vec<i64>, rates: Vec<f64>, tail: TailExtrapolation) -> Self {
        Self {
            ref_sec,
            expiries,
            rates,
            tail,
        }
    }

    pub fn new_flat(rate: f64) -> Self {
        Self {
            ref_sec: 0,
            expiries: vec![FLAT_CURVE_EXPIRY_SEC],
            rates: vec![rate],
            tail: TailExtrapolation::FlatFwdRate,
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(!self.expiries.is_empty(), "a curve has at least one step");
        ensure!(
            self.rates.len() == self.expiries.len(),
            "{} rates for {} expiries",
            self.rates.len(),
            self.expiries.len()
        );
        ensure!(
            self.expiries.windows(2).all(|pair| pair[0] < pair[1]),
            "expiries are sorted and unique"
        );
        ensure!(
            self.expiries[0] > self.ref_sec,
            "the first expiry {} is after ref_sec {}",
            self.expiries[0],
            self.ref_sec
        );
        ensure!(self.rates.iter().all(|rate| rate.is_finite()), "rates are finite");
        Ok(())
    }

    pub fn tail_rate(&self) -> f64 {
        let last = *self.expiries.last().expect("a curve has a step");
        match self.tail {
            TailExtrapolation::FlatFwdRate => *self.rates.last().expect("a rate per expiry"),
            TailExtrapolation::FlatZeroRate => {
                self.steps_integral(self.ref_sec, last) / ((last - self.ref_sec) as f64 / SEC_PER_YEAR)
            }
        }
    }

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

    pub fn growth(&self, from_sec: i64, to_sec: i64) -> f64 {
        self.integral(from_sec, to_sec).exp()
    }

    pub fn discount(&self, from_sec: i64, to_sec: i64) -> f64 {
        (-self.integral(from_sec, to_sec)).exp()
    }
}
