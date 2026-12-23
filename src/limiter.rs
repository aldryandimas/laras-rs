// Soft-knee limiter, ported from FineTune's SoftLimiter.swift.
// Below 0.95 audio passes through unchanged. Above it, samples are compressed
// toward 1.0 asymptotically, so boosted audio never clips harshly.

const THRESHOLD: f32 = 0.95;
const CEILING: f32 = 1.0;
const HEADROOM: f32 = CEILING - THRESHOLD;

/// Limits one sample. Never exceeds +-1.0 for any finite input.
pub fn soft_limit(sample: f32) -> f32 {
    let magnitude = sample.abs();
    if magnitude <= THRESHOLD {
        return sample;
    }
    let overshoot = magnitude - THRESHOLD;
    let compressed = THRESHOLD + HEADROOM * (overshoot / (overshoot + HEADROOM));
    if sample >= 0.0 {
        compressed
    } else {
        -compressed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_samples_pass_through_unchanged() {
        for sample in [0.0, 0.3, -0.3, 0.95, -0.95] {
            assert_eq!(soft_limit(sample), sample);
        }
    }

    #[test]
    fn loud_samples_never_exceed_the_ceiling() {
        for sample in [0.96, 1.0, 1.5, 4.0, 1000.0, -1.5, -4.0, -1000.0] {
            assert!(soft_limit(sample).abs() < 1.0, "{sample} escaped the limiter");
        }
    }

    #[test]
    fn limiting_keeps_order_so_louder_stays_louder() {
        let mut previous = 0.0;
        for step in 0..400 {
            let limited = soft_limit(step as f32 * 0.01);
            assert!(limited >= previous);
            previous = limited;
        }
    }
}
