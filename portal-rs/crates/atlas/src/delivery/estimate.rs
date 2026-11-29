//! SOURCE: Oteryn/Oteryn-Atlas, farm-intelligence.mjs and numeric contract,
//! revision 0bbd188; deterministic algorithms ported without renderer dependencies.
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EstimateError {
    InvalidInput,
    Unavailable,
    Unreachable,
    NumericEnvelope,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Estimate {
    /// Generated drops, not guaranteed personal acquisition. All values are estimates.
    pub expected_kills: f64,
    pub p50_kills: u64,
    pub p80_kills: u64,
    pub p95_kills: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct Outcome {
    pub quantity: u32,
    pub probability_ppm: u32,
}

const MAX_KILLS: u64 = 1_000_000_000;

pub fn fixed(target: u32, quantity: u32, ppm: u32) -> Result<Estimate, EstimateError> {
    fixed_rational(target, quantity, u64::from(ppm), 1_000_000)
}

/// Exact rational input, within the original safe-integer publication envelope.
pub fn fixed_rational(
    target: u32,
    quantity: u32,
    numerator: u64,
    denominator: u64,
) -> Result<Estimate, EstimateError> {
    if target == 0
        || target > 100_000
        || quantity == 0
        || quantity > 100_000
        || denominator == 0
        || numerator > denominator
        || denominator > 9_007_199_254_740_991
    {
        return Err(EstimateError::InvalidInput);
    }
    if numerator == 0 {
        return Err(EstimateError::Unreachable);
    }
    let required = u64::from(target.div_ceil(quantity));
    let p = numerator as f64 / denominator as f64;
    let expected = required as f64 / p;
    if expected > MAX_KILLS as f64 {
        return Err(EstimateError::NumericEnvelope);
    }
    let threshold = |confidence| minimum(required, (numerator, denominator), p, confidence);
    Ok(Estimate {
        expected_kills: expected,
        p50_kills: threshold(50)?,
        p80_kills: threshold(80)?,
        p95_kills: threshold(95)?,
    })
}

fn tail(kills: u64, p: f64, required: u64) -> f64 {
    if kills < required {
        return 0.0;
    }
    if p == 1.0 {
        return 1.0;
    }
    if required == 1 {
        return -(kills as f64 * (-p).ln_1p()).exp_m1();
    }
    let log_p = p.ln();
    let log_q = (-p).ln_1p();
    let mut term = kills as f64 * log_q;
    let mut max = f64::NEG_INFINITY;
    let mut sum = 0.0;
    for s in 0..required {
        if s > 0 {
            term += ((kills - s + 1) as f64).ln() - (s as f64).ln() + log_p - log_q;
        }
        if term > max {
            sum = if max == f64::NEG_INFINITY {
                1.0
            } else {
                sum * (max - term).exp() + 1.0
            };
            max = term;
        } else {
            sum += (term - max).exp();
        }
    }
    let cdf = max + sum.ln();
    if cdf < -40.0 {
        1.0
    } else {
        (-cdf.min(0.0).exp_m1()).clamp(0.0, 1.0)
    }
}

fn meets_confidence(
    kills: u64,
    required: u64,
    (numerator, denominator): (u64, u64),
    p: f64,
    percent: u8,
) -> Result<bool, EstimateError> {
    // At 2r−1 trials the median boundary is exactly p=1/2 by binomial symmetry.
    if percent == 50 && kills == 2 * required - 1 {
        return Ok(2 * numerator >= denominator);
    }
    let difference = tail(kills, p, required) - f64::from(percent) / 100.0;
    // Log-space recurrence and summation round each term. Near the threshold,
    // compare integer masses before trusting the sign of the difference.
    let tolerance = 32.0 * f64::EPSILON * required as f64 * (1.0 + (kills as f64).ln());
    if difference.abs() > tolerance {
        return Ok(difference > 0.0);
    }
    let (mut a, mut b) = (numerator, denominator);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let successes = u128::from(numerator / a);
    let total = u128::from(denominator / a);
    let failures = total - successes;
    let total_mass = total
        .checked_pow(u32::try_from(kills).map_err(|_| EstimateError::NumericEnvelope)?)
        .ok_or(EstimateError::NumericEnvelope)?;
    // checked_pow bounds both the work and every intermediate mass below.
    let required = required as usize;
    let mut masses = vec![0_u128; required + 1];
    masses[0] = 1;
    for _ in 0..kills {
        masses[required] = masses[required] * total + masses[required - 1] * successes;
        for i in (1..required).rev() {
            masses[i] = masses[i] * failures + masses[i - 1] * successes;
        }
        masses[0] *= failures;
    }
    let percent = u128::from(percent);
    let threshold = (total_mass / 100) * percent + ((total_mass % 100) * percent).div_ceil(100);
    Ok(masses[required] >= threshold)
}

fn minimum(
    required: u64,
    probability: (u64, u64),
    p: f64,
    percent: u8,
) -> Result<u64, EstimateError> {
    if probability.0 == probability.1 {
        return Ok(required);
    }
    let mut low = required - 1;
    let mut high = ((required as f64 / p).ceil() as u64)
        .max(required)
        .min(MAX_KILLS);
    while !meets_confidence(high, required, probability, p, percent)? {
        if high == MAX_KILLS {
            return Err(EstimateError::NumericEnvelope);
        }
        low = high;
        high = (high * 2).min(MAX_KILLS);
    }
    while high - low > 1 {
        let mid = low + (high - low) / 2;
        if meets_confidence(mid, required, probability, p, percent)? {
            high = mid;
        } else {
            low = mid;
        }
    }
    Ok(high)
}

/// Exact ppm PMF; duplicates and non-unit total mass are invalid. No guessed distribution.
pub fn exact_pmf(target: u32, outcomes: &[Outcome]) -> Result<Estimate, EstimateError> {
    if target == 0 || target > 5_000 || outcomes.is_empty() || outcomes.len() > 128 {
        return Err(EstimateError::InvalidInput);
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut total = 0_u64;
    for o in outcomes {
        if !seen.insert(o.quantity) || o.probability_ppm > 1_000_000 {
            return Err(EstimateError::InvalidInput);
        }
        total += u64::from(o.probability_ppm);
    }
    if total != 1_000_000 {
        return Err(EstimateError::InvalidInput);
    }
    let p0 = outcomes
        .iter()
        .find(|o| o.quantity == 0)
        .map_or(0.0, |o| f64::from(o.probability_ppm) / 1_000_000.0);
    if p0 == 1.0 {
        return Err(EstimateError::Unreachable);
    }
    let target = target as usize;
    let mut expected = vec![0.0; target + 1];
    for remaining in 1..=target {
        let continuation: f64 = outcomes
            .iter()
            .filter(|o| o.quantity > 0)
            .map(|o| {
                f64::from(o.probability_ppm) / 1_000_000.0
                    * expected[remaining.saturating_sub(o.quantity as usize)]
            })
            .sum();
        expected[remaining] = (1.0 + continuation) / (1.0 - p0);
    }
    let mut distribution = vec![0.0; target + 1];
    distribution[0] = 1.0;
    let mut thresholds = [0_u64; 3];
    let mut work = 0;
    for kills in 1..=200_000 {
        let mut next = vec![0.0; target + 1];
        for (quantity, mass) in distribution.iter().enumerate().filter(|(_, m)| **m != 0.0) {
            for o in outcomes {
                work += 1;
                if work > 20_000_000 {
                    return Err(EstimateError::NumericEnvelope);
                }
                next[(quantity + o.quantity as usize).min(target)] +=
                    mass * f64::from(o.probability_ppm) / 1_000_000.0;
            }
        }
        distribution = next;
        for (i, c) in [0.5, 0.8, 0.95].iter().enumerate() {
            if thresholds[i] == 0 && distribution[target] + 1e-14 >= *c {
                thresholds[i] = kills;
            }
        }
        if thresholds.iter().all(|k| *k > 0) {
            return Ok(Estimate {
                expected_kills: expected[target],
                p50_kills: thresholds[0],
                p80_kills: thresholds[1],
                p95_kills: thresholds[2],
            });
        }
    }
    Err(EstimateError::NumericEnvelope)
}
