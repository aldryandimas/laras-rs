// 10-band graphic EQ: one peaking biquad per band (RBJ Audio EQ Cookbook), same bands and Q as FineTune.
// Runs on the audio thread: no allocation, no locks, fixed-size arrays only.

use std::sync::atomic::{AtomicU32, Ordering};

pub const BAND_COUNT: usize = 10;
pub const MAX_GAIN_DB: f32 = 12.0;
const FREQUENCIES: [f64; BAND_COUNT] = [31.25, 62.5, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0];
const Q: f64 = 1.4;
/// Interleaved stereo needs 2. The rest is room for non-interleaved buffers.
const CHANNEL_SLOTS: usize = 8;
/// Per audio buffer, how much of the gap to the target band gain is closed. Stops zipper noise when a slider moves.
const GAIN_EASE: f32 = 0.3;
/// Below this many dB of difference a band counts as arrived.
const GAIN_ARRIVED: f32 = 0.01;

type Preset = (&'static str, [f32; BAND_COUNT]);

/// Same names, groups and curves as FineTune's presets. Bands: 31, 62, 125, 250, 500, 1k, 2k, 4k, 8k, 16k.
pub const PRESET_GROUPS: [(&str, &[Preset]); 5] = [
    (
        "Utility",
        &[
            ("Flat", [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
            ("Bass Boost", [6.0, 6.0, 5.0, -1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
            ("Bass Cut", [-6.0, -5.0, -4.0, -2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
            ("Treble Boost", [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 2.0, 4.0, 5.0, 6.0]),
        ],
    ),
    (
        "Speech",
        &[
            ("Vocal Clarity", [-4.0, -2.0, -1.0, -3.0, 0.0, 2.0, 4.0, 4.0, 1.0, 0.0]),
            ("Podcast", [-6.0, -4.0, -2.0, -1.0, 0.0, 2.0, 4.0, 3.0, 1.0, 0.0]),
            ("Spoken Word", [-8.0, -6.0, -3.0, -2.0, 0.0, 2.0, 4.0, 4.0, 2.0, 0.0]),
        ],
    ),
    (
        "Listening",
        &[
            ("Loudness", [5.0, 4.0, 2.0, 0.0, -2.0, -2.0, 0.0, 2.0, 4.0, 5.0]),
            ("Late Night", [-6.0, -4.0, -2.0, 0.0, 0.0, 1.0, 2.0, 2.0, 1.0, 0.0]),
            ("Small Speakers", [3.0, 4.0, 5.0, 2.0, 0.0, 1.0, 2.0, 2.0, 1.0, 0.0]),
        ],
    ),
    (
        "Music",
        &[
            ("Rock", [4.0, 3.0, 2.0, 0.0, -1.0, 0.0, 2.0, 3.0, 2.0, 1.0]),
            ("Pop", [3.0, 3.0, 2.0, 0.0, -1.0, 1.0, 2.0, 3.0, 3.0, 4.0]),
            ("Electronic", [7.0, 6.0, 4.0, 0.0, -2.0, -2.0, 1.0, 3.0, 4.0, 3.0]),
            ("Jazz", [3.0, 2.0, 1.0, 0.0, 0.0, 0.0, 1.0, 2.0, 2.0, 1.0]),
            ("Classical", [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 2.0, 2.0, 2.0]),
            ("Hip-Hop", [6.0, 5.0, 4.0, 0.0, -1.0, 0.0, 2.0, 3.0, 4.0, 3.0]),
            ("R&B", [4.0, 4.0, 3.0, 1.0, -1.0, 0.0, 2.0, 3.0, 3.0, 2.0]),
            ("Deep", [5.0, 6.0, 4.0, 1.0, -2.0, -2.0, 0.0, 1.0, 2.0, 1.0]),
            ("Acoustic", [0.0, 1.0, 2.0, 2.0, 1.0, 0.0, 1.0, 2.0, 2.0, 1.0]),
        ],
    ),
    ("Media", &[("Movie", [4.0, 4.0, 3.0, -1.0, -1.0, 1.0, 3.0, 3.0, 2.0, 1.0])]),
];

/// The preset behind a menu item. Items are numbered in order across all groups.
pub fn preset_by_index(index: usize) -> Option<Preset> {
    PRESET_GROUPS.iter().flat_map(|(_, presets)| presets.iter()).nth(index).copied()
}

/// The preset these gains are exactly, if any. Moving a slider by hand makes it None.
pub fn preset_name_for(gains_db: &[f32; BAND_COUNT]) -> Option<&'static str> {
    PRESET_GROUPS.iter().flat_map(|(_, presets)| presets.iter()).find(|(_, preset_gains)| preset_gains == gains_db).map(|(name, _)| *name)
}

/// Labels under the sliders.
pub const BAND_LABELS: [&str; BAND_COUNT] = ["31", "62", "125", "250", "500", "1k", "2k", "4k", "8k", "16k"];

/// Band gains shared between the engine thread (writes) and the audio thread (reads).
pub type SharedBandGains = [AtomicU32; BAND_COUNT];

pub fn shared_band_gains(gains_db: &[f32; BAND_COUNT]) -> SharedBandGains {
    gains_db.map(|gain| AtomicU32::new(gain.to_bits()))
}

pub fn store_band_gains(shared: &SharedBandGains, gains_db: &[f32; BAND_COUNT]) {
    for (slot, gain) in shared.iter().zip(gains_db) {
        slot.store(gain.to_bits(), Ordering::Relaxed);
    }
}

pub fn is_flat(gains_db: &[f32; BAND_COUNT]) -> bool {
    gains_db.iter().all(|gain| *gain == 0.0)
}

/// Keeps a gain from a settings file inside what the EQ supports. NaN and infinity become 0.
pub fn clamp_gain(gain_db: f32) -> f32 {
    if gain_db.is_finite() {
        gain_db.clamp(-MAX_GAIN_DB, MAX_GAIN_DB)
    } else {
        0.0
    }
}

#[derive(Clone, Copy, Default)]
struct Coefficients {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

fn peaking_coefficients(frequency: f64, gain_db: f32, sample_rate: f64) -> Coefficients {
    // A band above half the sample rate cannot exist, and its filter would be unstable. Pass the sound through.
    if frequency >= sample_rate / 2.0 {
        return Coefficients { b0: 1.0, ..Coefficients::default() };
    }
    let amplitude = 10f64.powf(gain_db as f64 / 40.0);
    let omega = 2.0 * std::f64::consts::PI * frequency / sample_rate;
    let alpha = omega.sin() / (2.0 * Q);
    let cos_omega = omega.cos();

    let a0 = 1.0 + alpha / amplitude;
    Coefficients {
        b0: (1.0 + alpha * amplitude) / a0,
        b1: (-2.0 * cos_omega) / a0,
        b2: (1.0 - alpha * amplitude) / a0,
        a1: (-2.0 * cos_omega) / a0,
        a2: (1.0 - alpha / amplitude) / a0,
    }
}

pub struct Equalizer {
    sample_rate: f64,
    /// The gains the filters are set to right now. They ease toward the shared target.
    current_db: [f32; BAND_COUNT],
    coefficients: [Coefficients; BAND_COUNT],
    /// Direct form II transposed state, per band and channel.
    state: [[[f64; 2]; CHANNEL_SLOTS]; BAND_COUNT],
    bypassed: bool,
}

impl Equalizer {
    pub fn new(sample_rate: f64, gains_db: &[f32; BAND_COUNT]) -> Equalizer {
        let mut equalizer = Equalizer {
            sample_rate,
            current_db: gains_db.map(clamp_gain),
            coefficients: [Coefficients::default(); BAND_COUNT],
            state: [[[0.0; 2]; CHANNEL_SLOTS]; BAND_COUNT],
            bypassed: is_flat(&gains_db.map(clamp_gain)),
        };
        equalizer.recalculate();
        equalizer
    }

    fn recalculate(&mut self) {
        for band in 0..BAND_COUNT {
            self.coefficients[band] = peaking_coefficients(FREQUENCIES[band], self.current_db[band], self.sample_rate);
        }
    }

    /// Call once per audio buffer: moves the filters a step toward the target gains.
    pub fn follow(&mut self, target: &SharedBandGains) {
        let mut moved = false;
        for band in 0..BAND_COUNT {
            let goal = clamp_gain(f32::from_bits(target[band].load(Ordering::Relaxed)));
            let gap = goal - self.current_db[band];
            if gap == 0.0 {
                continue;
            }
            self.current_db[band] = if gap.abs() < GAIN_ARRIVED { goal } else { self.current_db[band] + gap * GAIN_EASE };
            moved = true;
        }
        if moved {
            self.recalculate();
            self.bypassed = is_flat(&self.current_db);
        }
    }

    /// One sample. `slot` is the channel this sample belongs to.
    pub fn process(&mut self, sample: f32, slot: usize) -> f32 {
        if self.bypassed {
            return sample;
        }
        let slot = slot % CHANNEL_SLOTS;
        let mut value = sample as f64;
        for band in 0..BAND_COUNT {
            let c = self.coefficients[band];
            let state = &mut self.state[band][slot];
            let output = c.b0 * value + state[0];
            state[0] = c.b1 * value - c.a1 * output + state[1];
            state[1] = c.b2 * value - c.a2 * output;
            value = output;
        }
        value as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_band_above_half_the_sample_rate_does_not_blow_up() {
        let mut gains = [0.0; BAND_COUNT];
        gains[9] = 12.0; // 16 kHz, on a headset running at 24 kHz
        let mut equalizer = Equalizer::new(24000.0, &gains);
        let loudest = (0..2400).map(|n| equalizer.process(if n == 0 { 1.0 } else { 0.0 }, 0).abs()).fold(0.0f32, f32::max);
        assert!(loudest <= 1.0, "one click must not grow, got {loudest}");
    }

    const RATE: f64 = 48000.0;

    fn gains_with(band: usize, gain_db: f32) -> [f32; BAND_COUNT] {
        let mut gains = [0.0; BAND_COUNT];
        gains[band] = gain_db;
        gains
    }

    /// Peak level of a sine after the EQ has settled, relative to the input level of 1.0.
    fn level_of_sine(equalizer: &mut Equalizer, frequency: f64) -> f32 {
        let mut peak = 0.0f32;
        for n in 0..(RATE as usize) {
            let sample = (2.0 * std::f64::consts::PI * frequency * n as f64 / RATE).sin() as f32;
            let out = equalizer.process(sample, 0);
            if n > RATE as usize / 2 {
                peak = peak.max(out.abs());
            }
        }
        peak
    }

    #[test]
    fn flat_eq_passes_samples_through_unchanged() {
        let mut equalizer = Equalizer::new(RATE, &[0.0; BAND_COUNT]);
        assert_eq!(equalizer.process(0.37, 0), 0.37);
        assert_eq!(equalizer.process(-0.8, 1), -0.8);
    }

    #[test]
    fn boosting_the_1k_band_makes_a_1k_tone_louder_by_that_amount() {
        let mut equalizer = Equalizer::new(RATE, &gains_with(5, 12.0));
        let level = level_of_sine(&mut equalizer, 1000.0);
        assert!((level - 3.98).abs() < 0.1, "+12 dB should be about 4x, got {level}");
    }

    #[test]
    fn cutting_the_1k_band_makes_a_1k_tone_quieter() {
        let mut equalizer = Equalizer::new(RATE, &gains_with(5, -12.0));
        let level = level_of_sine(&mut equalizer, 1000.0);
        assert!((level - 0.25).abs() < 0.02, "-12 dB should be about 0.25x, got {level}");
    }

    #[test]
    fn a_band_leaves_far_away_frequencies_alone() {
        let mut equalizer = Equalizer::new(RATE, &gains_with(5, 12.0));
        let level = level_of_sine(&mut equalizer, 62.5);
        assert!((level - 1.0).abs() < 0.05, "62 Hz should stay near 1.0, got {level}");
    }

    #[test]
    fn channels_do_not_share_filter_state() {
        let mut equalizer = Equalizer::new(RATE, &gains_with(5, 12.0));
        for n in 0..1000 {
            equalizer.process((n as f32 * 0.1).sin(), 0);
        }
        // Channel 1 has seen nothing yet: silence in, silence out.
        assert_eq!(equalizer.process(0.0, 1), 0.0);
    }

    #[test]
    fn gains_ease_toward_the_target_instead_of_jumping() {
        let mut equalizer = Equalizer::new(RATE, &[0.0; BAND_COUNT]);
        let target = shared_band_gains(&gains_with(5, 12.0));
        equalizer.follow(&target);
        assert!(equalizer.current_db[5] > 0.0 && equalizer.current_db[5] < 12.0);
        for _ in 0..60 {
            equalizer.follow(&target);
        }
        assert_eq!(equalizer.current_db[5], 12.0);
        assert!(!equalizer.bypassed);
    }

    #[test]
    fn returning_to_flat_bypasses_the_filters_again() {
        let mut equalizer = Equalizer::new(RATE, &gains_with(3, 6.0));
        let flat = shared_band_gains(&[0.0; BAND_COUNT]);
        for _ in 0..60 {
            equalizer.follow(&flat);
        }
        assert!(equalizer.bypassed);
    }

    #[test]
    fn presets_stay_inside_the_supported_range() {
        for (_, presets) in PRESET_GROUPS {
            for (name, gains) in presets.iter() {
                assert!(gains.iter().all(|gain| gain.abs() <= MAX_GAIN_DB), "{name} is out of range");
            }
        }
        assert!(is_flat(&PRESET_GROUPS[0].1[0].1));
    }

    #[test]
    fn gains_are_recognised_as_a_preset_only_when_they_match_exactly() {
        assert_eq!(preset_name_for(&[0.0; BAND_COUNT]), Some("Flat"));
        assert_eq!(preset_name_for(&PRESET_GROUPS[3].1[3].1), Some("Jazz"));
        let mut nudged = PRESET_GROUPS[3].1[3].1;
        nudged[0] += 0.5;
        assert_eq!(preset_name_for(&nudged), None);
    }

    #[test]
    fn presets_are_numbered_across_groups() {
        assert_eq!(preset_by_index(0).map(|preset| preset.0), Some("Flat"));
        assert_eq!(preset_by_index(10).map(|preset| preset.0), Some("Rock"));
        assert_eq!(preset_by_index(12).map(|preset| preset.0), Some("Electronic"));
        assert_eq!(preset_by_index(19).map(|preset| preset.0), Some("Movie"));
        assert_eq!(preset_by_index(20), None);
    }

    #[test]
    fn bad_gains_are_clamped() {
        assert_eq!(clamp_gain(40.0), 12.0);
        assert_eq!(clamp_gain(-40.0), -12.0);
        assert_eq!(clamp_gain(f32::NAN), 0.0);
        assert_eq!(clamp_gain(f32::INFINITY), 0.0);
    }
}
