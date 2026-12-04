//! Statistics for one arm of a timing comparison.

use serde::{Deserialize, Serialize};

/// The center and range of the successful durations, expressed in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    pub median: f64,
    pub min: f64,
    pub max: f64,
    pub spread: f64,
}

/// The median of a nonempty list of finite nonnegative durations.
pub fn median(samples: &[f64]) -> Option<f64> {
    if samples.is_empty() || samples.iter().any(|&n| !n.is_finite() || n < 0.0) {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        Some(f64::midpoint(sorted[middle - 1], sorted[middle]))
    } else {
        Some(sorted[middle])
    }
}

/// Compute the median, bounds and relative spread. A zero median has no spread ratio.
pub fn summarize(samples: &[f64]) -> Option<Stats> {
    let median = median(samples)?;
    if median == 0.0 {
        return None;
    }
    let min = samples.iter().copied().reduce(f64::min)?;
    let max = samples.iter().copied().reduce(f64::max)?;
    let spread = (max - min) / median;
    spread.is_finite().then_some(Stats {
        median,
        min,
        max,
        spread,
    })
}

/// The fractional change from the baseline median to the candidate median.
pub fn relative_difference(baseline: &Stats, candidate: &Stats) -> f64 {
    (candidate.median - baseline.median) / baseline.median
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calculates_median_and_spread_for_odd_even_and_single_counts() {
        for (samples, expected) in [
            (
                &[3.0, 1.0, 2.0][..],
                Stats {
                    median: 2.0,
                    min: 1.0,
                    max: 3.0,
                    spread: 1.0,
                },
            ),
            (
                &[8.0, 4.0, 6.0, 2.0],
                Stats {
                    median: 5.0,
                    min: 2.0,
                    max: 8.0,
                    spread: 1.2,
                },
            ),
            (
                &[9.0],
                Stats {
                    median: 9.0,
                    min: 9.0,
                    max: 9.0,
                    spread: 0.0,
                },
            ),
        ] {
            assert_eq!(median(samples), Some(expected.median));
            assert_eq!(summarize(samples), Some(expected));
        }
        assert_eq!(summarize(&[]), None);
        assert_eq!(summarize(&[0.0]), None);
        assert_eq!(median(&[f64::NAN]), None);
    }
}
