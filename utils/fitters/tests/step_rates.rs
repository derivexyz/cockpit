use crate::fitters::step_rates::{StepRates, TailExtrapolation, FLAT_CURVE_EXPIRY_SEC};
use crate::SEC_PER_YEAR;

const NOW: i64 = 1_800_000_000;
const DAY: i64 = 86_400;
const DAY_YEARS: f64 = DAY as f64 / SEC_PER_YEAR;

/// 30% to a day out, then 2% to a week.
fn curve(tail: TailExtrapolation) -> StepRates {
    StepRates {
        ref_sec: NOW,
        expiries: vec![NOW + DAY, NOW + 7 * DAY],
        rates: vec![0.30, 0.02],
        tail,
    }
}

#[test]
fn a_flat_curve_carries_at_its_rate() {
    let curve = StepRates::new_flat(0.1095);
    assert!((curve.growth(NOW, NOW + 30 * DAY) - (0.1095 * 30.0 * DAY_YEARS).exp()).abs() < 1e-15);
    assert_eq!(curve.integral(NOW, NOW), 0.0);
    assert_eq!(curve.integral(NOW + DAY, NOW), 0.0, "an expired expiry carries nothing");
    let (far, years) = (FLAT_CURVE_EXPIRY_SEC + 100 * DAY, 200.0 * SEC_PER_YEAR);
    let past_expiry = curve.integral(far, far + years as i64) / 200.0;
    assert!((past_expiry - 0.1095).abs() < 1e-12, "the tail carries on at the rate past its one expiry");
}

#[test]
fn each_step_carries_at_its_own_rate_and_the_tail_extrapolates_them() {
    // to a month: a day at 30%, six at 2%, then 23 at the tail: the last step's 2%, or the week's average 6%
    for (tail, tail_rate) in [
        (TailExtrapolation::FlatFwdRate, 0.02),
        (TailExtrapolation::FlatZeroRate, 0.06),
    ] {
        let curve = curve(tail);
        assert!((curve.tail_rate() - tail_rate).abs() < 1e-12, "{tail:?}");
        let want = (0.30 + 0.02 * 6.0 + tail_rate * 23.0) * DAY_YEARS;
        assert!((curve.integral(NOW, NOW + 30 * DAY) - want).abs() < 1e-15, "{tail:?}");
    }
    let inside = curve(TailExtrapolation::FlatFwdRate).integral(NOW + 3 * DAY, NOW + 5 * DAY);
    assert!((inside - 0.02 * 2.0 * DAY_YEARS).abs() < 1e-15, "inside one step");
}

#[test]
fn the_tail_is_fixed_in_calendar_time() {
    // the average rate is taken from the curve's start, whenever the curve is read: discounting a month in one go or
    // via day ten gives the same factor
    let curve = curve(TailExtrapolation::FlatZeroRate);
    let (to, via) = (NOW + 30 * DAY, NOW + 10 * DAY);
    let (direct, chained) = (
        curve.discount(NOW + 2 * DAY, to),
        curve.discount(NOW + 2 * DAY, via) * curve.discount(via, to),
    );
    assert!((direct - chained).abs() < 1e-15, "{direct} vs {chained}");
}

#[test]
fn the_front_step_rolls_off_as_time_passes() {
    // a curve fitted today and read in two days: the day-one expiry has passed, so the week expiry carries at the
    // second step's 2% alone. A curve in tenor (Haruko's SR) would still carry its first day at 30%
    let curve = curve(TailExtrapolation::FlatFwdRate);
    assert!((curve.integral(NOW + 2 * DAY, NOW + 7 * DAY) - 0.02 * 5.0 * DAY_YEARS).abs() < 1e-15);
    let before = curve.integral(NOW - DAY, NOW + DAY);
    assert!(
        (before - 0.30 * 2.0 * DAY_YEARS).abs() < 1e-15,
        "the first rate holds before the first expiry too"
    );
}

#[test]
fn validate_rejects_curves_that_cannot_be_read() {
    // as stored curves are read back: no step panics, mismatched or unsorted steps misprice silently, and a flat-zero
    // tail averages over nothing when the first expiry is not after ref_sec
    let ok = curve(TailExtrapolation::FlatZeroRate);
    assert!(ok.validate().is_ok());
    assert!(StepRates::new_flat(0.05).validate().is_ok());
    let bad = [
        StepRates {
            expiries: vec![],
            rates: vec![],
            ..ok.clone()
        },
        StepRates {
            rates: vec![0.30],
            ..ok.clone()
        },
        StepRates {
            expiries: vec![NOW + 7 * DAY, NOW + DAY],
            ..ok.clone()
        },
        StepRates {
            expiries: vec![NOW + DAY, NOW + DAY],
            ..ok.clone()
        },
        StepRates {
            ref_sec: NOW + DAY,
            ..ok.clone()
        },
        StepRates {
            rates: vec![0.30, f64::NAN],
            ..ok.clone()
        },
    ];
    for curve in bad {
        assert!(curve.validate().is_err(), "{curve:?}");
    }
}
