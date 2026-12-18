//! Forward variance on a piecewise-constant clock with scheduled events.
//! Times are UTC epoch seconds. Total variance is sigma squared times years.

use super::clock::VarClock;
use super::slice_fitter::CalibrationLog;
use crate::SEC_PER_YEAR;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A scheduled release of variance.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// UTC epoch second at which the release starts.
    pub start_sec: i64,
    /// Duration of the linear fade in seconds, or zero for a jump.
    #[serde(default)]
    pub length_sec: i64,
    /// Positive relative share of the excess variance in this interval.
    #[serde(default = "default_weight")]
    pub weight: f64,
}

fn default_weight() -> f64 {
    1.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FwdVarModel<C> {
    /// Supplies the variance time between expiries.
    pub clock: C,
    /// Scheduled events that can carry variance above the base rate.
    #[serde(default)]
    pub events: Vec<Event>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FittedEvent {
    /// UTC epoch second at which the release starts.
    pub start_sec: i64,
    /// Duration of the linear fade in seconds, or zero for a jump.
    pub length_sec: i64,
    /// Total variance released by this event.
    pub total_var: f64,
}

/// A self-contained fitted curve in wall time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForwardVarCurve {
    /// UTC epoch second from which the input variances were measured.
    pub ref_sec: i64,
    /// Last fitted expiry, in UTC epoch seconds.
    pub end_sec: i64,
    /// Base variance per second from each start until the next start or the last expiry.
    pub rates: Vec<(i64, f64)>,
    /// Events carrying positive variance in addition to the base rates.
    pub events: Vec<FittedEvent>,
}

/// Maps start-keyed steps (t1, v1), (t2, v2), ... and a final end to (t1, t2, v1), (t2, t3, v2), ..., (tn, end, vn).
fn spans(values: &[(i64, f64)], end_sec: i64) -> impl Iterator<Item = (i64, i64, f64)> + '_ {
    let ends = values.iter().skip(1).map(|p| p.0).chain([end_sec]);
    values.iter().zip(ends).map(|(&(start, value), end)| (start, end, value))
}

fn check_window(start_sec: i64, length_sec: i64) -> Result<()> {
    ensure!(
        length_sec >= 0 && start_sec.checked_add(length_sec).is_some(),
        "invalid event window at {start_sec}"
    );
    Ok(())
}

fn validate_steps(values: &[(i64, f64)], start: i64, end: i64) -> Result<()> {
    ensure!(
        values.first().map(|p| p.0) == Some(start),
        "missing initial step at {start}"
    );
    for (a, b, value) in spans(values, end) {
        ensure!(a < b && value.is_finite() && value >= 0., "invalid step at {a}");
    }
    Ok(())
}

/// The stretch from the previous expiry to this one.
struct VarianceInterval {
    expiry: i64,
    weights: Vec<(i64, f64)>,
    /// variance added over the interval, and its clock mass
    added: f64,
    mass: f64,
    events: Vec<Event>,
}

impl VarianceInterval {
    /// Base level per unit of clock mass and the variance left for all events.
    fn allocate(&self, i: usize, donors: &[(usize, f64)], calibration_log: Option<&CalibrationLog>) -> (f64, f64) {
        let own = self.added / self.mass;
        if self.events.is_empty() {
            return (own, 0.);
        }
        // the nearest interval without an event lends its level, the later one on a tie
        let Some(&(_, donor)) = donors.iter().min_by_key(|&&(j, _)| (i.abs_diff(j), std::cmp::Reverse(j))) else {
            if let Some(log) = calibration_log {
                log.for_expiry(self.expiry).push("no clean donor");
            }
            return (own, 0.);
        };
        let leftover = self.added - donor * self.mass;
        // equal levels leave only rounding noise, of either sign
        if leftover <= 1e-9 * self.added {
            if let Some(log) = calibration_log {
                log.for_expiry(self.expiry).push("donor base uses all the variance");
            }
            return (own, 0.);
        }
        (donor, leftover)
    }
}

impl<C: VarClock> FwdVarModel<C> {
    /// `total_vars` is expiry (sec) -> ATM total variance from `ref_sec`.
    pub fn fit(
        &self,
        ref_sec: i64,
        total_vars: &BTreeMap<i64, f64>,
        calibration_log: Option<&CalibrationLog>,
    ) -> Result<ForwardVarCurve> {
        for e in &self.events {
            check_window(e.start_sec, e.length_sec)?;
            ensure!(
                e.weight.is_finite() && e.weight > 0.,
                "invalid event weight at {}",
                e.start_sec
            );
        }
        let (&end_sec, _) = total_vars.last_key_value().context("need at least one expiry")?;
        let (mut start, mut previous) = (ref_sec, 0.);
        let mut intervals = Vec::with_capacity(total_vars.len());
        for (&expiry, &total) in total_vars {
            ensure!(
                expiry > start && total.is_finite() && total > 0.,
                "need positive finite variance at future expiry {expiry}"
            );
            ensure!(total >= previous, "negative forward variance into expiry {expiry}");
            let weights = self.clock.weights(start, expiry)?;
            validate_steps(&weights, start, expiry)?;
            let mass: f64 = spans(&weights, expiry).map(|(a, b, weight)| b.abs_diff(a) as f64 * weight).sum();
            let added = total - previous;
            ensure!(
                (added / mass).is_finite(),
                "no clock mass or level into expiry {expiry}"
            );
            intervals.push(VarianceInterval {
                expiry,
                weights,
                added,
                mass,
                events: Vec::new(),
            });
            (start, previous) = (expiry, total);
        }

        for &e in &self.events {
            let end = e.start_sec + e.length_sec;
            if end <= ref_sec {
                continue;
            }
            let i = intervals.partition_point(|interval| interval.expiry < e.start_sec);
            if let Some(interval) = intervals.get_mut(i) {
                ensure!(
                    e.start_sec > ref_sec && end <= interval.expiry,
                    "event at {} straddles ref_sec or an expiry",
                    e.start_sec
                );
                interval.events.push(e);
            } else if let Some(log) = calibration_log {
                log.push(format!("dropped event at {} after the last expiry", e.start_sec));
            }
        }

        let donors: Vec<_> = intervals
            .iter()
            .enumerate()
            .filter(|(_, v)| v.events.is_empty())
            .map(|(i, v)| (i, v.added / v.mass))
            .collect();
        let mut curve = ForwardVarCurve {
            ref_sec,
            end_sec,
            rates: Vec::new(),
            events: Vec::new(),
        };
        let mut rebuilt = 0.;
        for ((i, interval), &total) in intervals.iter().enumerate().zip(total_vars.values()) {
            let (level, leftover) = interval.allocate(i, &donors, calibration_log);
            for (start, end, weight) in spans(&interval.weights, interval.expiry) {
                curve.rates.push((start, level * weight));
                rebuilt += end.abs_diff(start) as f64 * (level * weight);
            }
            if leftover > 0. {
                // Scaling prevents overflow and makes equal weights exactly one.
                let max = interval.events.iter().map(|e| e.weight).fold(0., f64::max);
                let units = |e: &Event| e.weight / max;
                let per_unit = leftover / interval.events.iter().map(units).sum::<f64>();
                for e in &interval.events {
                    let total_var = per_unit * units(e);
                    if total_var == 0. {
                        continue;
                    }
                    curve.events.push(FittedEvent {
                        start_sec: e.start_sec,
                        length_sec: e.length_sec,
                        total_var,
                    });
                    rebuilt += total_var;
                }
            }
            // rounding stays far inside this; a rate lost to underflow or overflow does not
            ensure!(
                (rebuilt - total).abs() <= 1e-9 * total,
                "the curve cannot give back the variance at {}",
                interval.expiry
            );
        }
        Ok(curve)
    }
}

impl ForwardVarCurve {
    fn validate(&self) -> Result<()> {
        validate_steps(&self.rates, self.ref_sec, self.end_sec)?;
        for e in &self.events {
            ensure!(e.total_var.is_finite() && e.total_var >= 0., "invalid event variance");
            check_window(e.start_sec, e.length_sec)?;
            ensure!(
                self.ref_sec < e.start_sec && e.start_sec + e.length_sec <= self.end_sec,
                "event at {} outside the curve",
                e.start_sec
            );
        }
        Ok(())
    }

    /// Total variance over (t_sec, expiry_sec], including a jump at the expiry.
    pub fn get_total_var(&self, t_sec: i64, expiry_sec: i64) -> Result<f64> {
        ensure!(
            self.ref_sec <= t_sec && t_sec <= expiry_sec && expiry_sec <= self.end_sec,
            "invalid query interval"
        );
        self.validate()?;
        let base = spans(&self.rates, self.end_sec).filter_map(|(start, end, rate)| {
            let (a, b) = (start.max(t_sec), end.min(expiry_sec));
            (a < b).then(|| b.abs_diff(a) as f64 * rate)
        });
        let releases = self.events.iter().map(|e| e.variance_between(t_sec, expiry_sec));
        let total = base.chain(releases).fold(0., |sum, v| sum + v);
        ensure!(total.is_finite(), "unrepresentable total variance");
        Ok(total.max(0.))
    }

    /// Right-continuous annualised variance rate at t_sec.
    pub fn get_forward_var(&self, t_sec: i64) -> Result<f64> {
        ensure!(
            (self.ref_sec..self.end_sec).contains(&t_sec),
            "{t_sec} is outside the fitted range"
        );
        self.validate()?;
        let i = self.rates.partition_point(|p| p.0 <= t_sec);
        let &(_, base) = self.rates[..i].last().context("missing base rate")?;
        // a fade releases at twice its average rate at the start, falling linearly to zero
        let fades = self.events.iter().filter_map(|e| {
            let (end, length) = (e.start_sec + e.length_sec, e.length_sec as f64);
            (e.start_sec..end)
                .contains(&t_sec)
                .then(|| 2. * e.total_var * ((end - t_sec) as f64 / length) / length)
        });
        let rate = (base + fades.sum::<f64>()) * SEC_PER_YEAR;
        ensure!(rate.is_finite(), "unrepresentable forward variance");
        Ok(rate)
    }
}

impl FittedEvent {
    fn variance_between(&self, from_sec: i64, to_sec: i64) -> f64 {
        if self.length_sec == 0 {
            return if from_sec < self.start_sec && self.start_sec <= to_sec {
                self.total_var
            } else {
                0.
            };
        }
        let end = self.start_sec + self.length_sec;
        let (a, b) = (from_sec.max(self.start_sec), to_sec.min(end));
        if a >= b {
            return 0.;
        }
        // trapezoid under the fading rate, even for a short query near the end
        let length = self.length_sec as f64;
        let share = (b - a) as f64 / length;
        let remaining = (end - a) as f64 / length + (end - b) as f64 / length;
        self.total_var * (share * remaining).min(1.)
    }
}
