//! Experiment statistics: conversion rates, uplift and a two-proportion z-test.

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Counts {
    /// Total impression events.
    pub impressions: i64,
    /// Distinct units with at least one impression.
    pub exposed_units: i64,
    /// Total conversion events (for the selected goal).
    pub conversions: i64,
    /// Distinct units with at least one conversion.
    pub converted_units: i64,
    /// Sum of conversion values (e.g. revenue).
    pub value_sum: f64,
}

impl Counts {
    /// Share of exposed units that converted.
    pub fn conversion_rate(&self) -> Option<f64> {
        (self.exposed_units > 0).then(|| self.converted_units as f64 / self.exposed_units as f64)
    }

    pub fn value_per_unit(&self) -> Option<f64> {
        (self.exposed_units > 0).then(|| self.value_sum / self.exposed_units as f64)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Comparison {
    /// Relative change of the conversion rate versus control, e.g. 0.12 = +12 %.
    pub uplift: f64,
    /// Two-sided p-value of the difference in conversion rates.
    pub p_value: f64,
}

impl Comparison {
    pub fn significant(&self, alpha: f64) -> bool {
        self.p_value < alpha
    }
}

/// Compare a treatment against control with a pooled two-proportion z-test.
/// Returns `None` when there is not enough data to say anything.
pub fn compare(control: &Counts, treatment: &Counts) -> Option<Comparison> {
    let (n1, n2) = (control.exposed_units as f64, treatment.exposed_units as f64);
    if n1 < 1.0 || n2 < 1.0 {
        return None;
    }
    let (p1, p2) = (
        control.converted_units as f64 / n1,
        treatment.converted_units as f64 / n2,
    );
    if p1 == 0.0 {
        return None;
    }
    let uplift = (p2 - p1) / p1;
    let pooled = (control.converted_units + treatment.converted_units) as f64 / (n1 + n2);
    let se = (pooled * (1.0 - pooled) * (1.0 / n1 + 1.0 / n2)).sqrt();
    let p_value = if se == 0.0 {
        1.0
    } else {
        2.0 * (1.0 - normal_cdf(((p2 - p1) / se).abs()))
    };
    Some(Comparison {
        uplift,
        p_value: p_value.clamp(0.0, 1.0),
    })
}

/// Units needed per variant to detect the difference between conversion rates
/// `p1` (control) and `p2` with a two-sided test at α = 0.05 and 80 % power.
/// `None` when the rates are equal or out of range.
pub fn sample_size_per_variant(p1: f64, p2: f64) -> Option<u64> {
    const Z_ALPHA: f64 = 1.959_964; // two-sided 5 %
    const Z_POWER: f64 = 0.841_621; // 80 %
    if !(0.0..=1.0).contains(&p1) || !(0.0..=1.0).contains(&p2) || p1 == p2 {
        return None;
    }
    let mean = (p1 + p2) / 2.0;
    let a = Z_ALPHA * (2.0 * mean * (1.0 - mean)).sqrt();
    let b = Z_POWER * (p1 * (1.0 - p1) + p2 * (1.0 - p2)).sqrt();
    Some(((a + b).powi(2) / (p2 - p1).powi(2)).ceil() as u64)
}

/// Standard normal CDF via the Abramowitz–Stegun erf approximation (|ε| < 1.5e-7).
pub fn normal_cdf(x: f64) -> f64 {
    0.5 * (1.0 + erf(x / std::f64::consts::SQRT_2))
}

fn erf(x: f64) -> f64 {
    let sign = x.signum();
    let x = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * x);
    let poly = t
        * (0.254_829_592
            + t * (-0.284_496_736
                + t * (1.421_413_741 + t * (-1.453_152_027 + t * 1.061_405_429))));
    sign * (1.0 - poly * (-x * x).exp())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(exposed: i64, converted: i64) -> Counts {
        Counts {
            exposed_units: exposed,
            converted_units: converted,
            ..Default::default()
        }
    }

    #[test]
    fn normal_cdf_known_values() {
        assert!((normal_cdf(0.0) - 0.5).abs() < 1e-7);
        assert!((normal_cdf(1.96) - 0.975).abs() < 1e-4);
        assert!((normal_cdf(-1.0) - 0.158_655).abs() < 1e-5);
    }

    #[test]
    fn rate_and_uplift() {
        let c = counts(1000, 100);
        let t = counts(1000, 130);
        assert_eq!(c.conversion_rate(), Some(0.1));
        let cmp = compare(&c, &t).unwrap();
        assert!((cmp.uplift - 0.3).abs() < 1e-9);
        // 10% vs 13% at n=1000 each is significant at 5% (p ≈ 0.034).
        assert!(cmp.significant(0.05), "p = {}", cmp.p_value);
        assert!((cmp.p_value - 0.034).abs() < 0.005, "p = {}", cmp.p_value);
    }

    #[test]
    fn small_differences_are_not_significant() {
        let cmp = compare(&counts(100, 10), &counts(100, 11)).unwrap();
        assert!(!cmp.significant(0.05));
    }

    #[test]
    fn sample_size() {
        // 10 % vs 12 %: the textbook answer is about 3,840 per group.
        let n = sample_size_per_variant(0.10, 0.12).unwrap();
        assert!((3800..=3900).contains(&n), "n = {n}");
        assert_eq!(sample_size_per_variant(0.1, 0.1), None);
    }

    #[test]
    fn not_enough_data() {
        assert_eq!(compare(&counts(0, 0), &counts(10, 1)), None);
        assert_eq!(compare(&counts(10, 0), &counts(10, 1)), None);
        assert_eq!(counts(0, 0).conversion_rate(), None);
    }
}
