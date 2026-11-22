use std::f32::consts::{FRAC_1_SQRT_2, PI, TAU};

use serde_json::Value;
use tlink_protocol::Filters;

use crate::{CHANNELS, SAMPLE_RATE};

pub const BAND_FREQUENCIES: [f32; 15] = [
    25.0, 40.0, 63.0, 100.0, 160.0, 250.0, 400.0, 630.0, 1_000.0, 1_600.0, 2_500.0, 4_000.0, 6_300.0, 10_000.0, 16_000.0,
];

pub const FILTER_NAMES: [&str; 14] = [
    "volume", "equalizer", "karaoke", "timescale", "tremolo", "vibrato", "distortion", "rotation", "channelMix", "lowPass",
    "echo", "high-pass", "low-pass", "normalization",
];

const RATE: f32 = SAMPLE_RATE as f32;

#[derive(Clone, Copy, Default)]
struct BandPass {
    alpha: f32,
    beta:  f32,
    gamma: f32,
    x1:    [f32; CHANNELS],
    x2:    [f32; CHANNELS],
    y1:    [f32; CHANNELS],
    y2:    [f32; CHANNELS],
}

impl BandPass {
    fn third_octave(frequency: f32) -> Self {
        let ratio = 2.0f64.powf(1.0 / 3.0) - 2.0f64.powf(-1.0 / 3.0);
        let bw    = f64::from(frequency) * ratio;
        let t     = (std::f64::consts::PI * bw / f64::from(RATE)).tan();
        let beta  = (1.0 - t) / (1.0 + t);
        let alpha = (1.0 - beta) * 0.5;
        let gamma = (1.0 + beta) * (std::f64::consts::TAU * f64::from(frequency) / f64::from(RATE)).cos();

        Self {
            alpha: alpha as f32,
            beta:  beta as f32,
            gamma: gamma as f32,
            ..Self::default()
        }
    }

    #[inline]
    fn run(&mut self, channel: usize, input: f32) -> f32 {
        let output       = self.alpha * (input - self.x2[channel]) + self.gamma * self.y1[channel] - self.beta * self.y2[channel];
        self.x2[channel] = self.x1[channel];
        self.x1[channel] = input;
        self.y2[channel] = self.y1[channel];
        self.y1[channel] = output;
        output
    }
}

struct Equalizer {
    gains: [f32; 15],
    bands: [BandPass; 15],
}

impl Equalizer {
    fn process(&mut self, frame: &mut [f32]) {
        for pair in frame.as_chunks_mut::<CHANNELS>().0 {
            for (channel, sample) in pair.iter_mut().enumerate() {
                let input      = *sample;
                let mut result = input * 0.25;

                for (band, gain) in self.bands.iter_mut().zip(self.gains) {
                    let filtered = band.run(channel, input);
                    result      += filtered * gain;
                }

                *sample = (result * 4.0).clamp(-1.0, 1.0);
            }
        }
    }
}

struct Karaoke {
    level:      f32,
    mono_level: f32,
    a:          f32,
    b:          f32,
    c:          f32,
    y1:         f32,
    y2:         f32,
}

impl Karaoke {
    fn new(level: f32, mono_level: f32, filter_band: f32, filter_width: f32) -> Self {
        let c = (-std::f64::consts::TAU * f64::from(filter_width) / f64::from(RATE)).exp();
        let b = -4.0 * c / (1.0 + c) * (std::f64::consts::TAU * f64::from(filter_band) / f64::from(RATE)).cos();
        let a = (1.0 - b * b / (4.0 * c)).max(0.0).sqrt() * (1.0 - c);

        Self { level, mono_level, a: a as f32, b: b as f32, c: c as f32, y1: 0.0, y2: 0.0 }
    }

    fn process(&mut self, frame: &mut [f32]) {
        for pair in frame.as_chunks_mut::<CHANNELS>().0 {
            let (left, right) = (pair[0], pair[1]);
            let y             = self.a * ((left + right) * 0.5) - self.b * self.y1 - self.c * self.y2;
            self.y2           = self.y1;
            self.y1           = y;
            let kept          = y * self.mono_level * self.level;
            pair[0]           = left - right * self.level + kept;
            pair[1]           = right - left * self.level + kept;
        }
    }
}

struct Tremolo {
    frequency: f32,
    depth:     f32,
    phase:     f32,
}

impl Tremolo {
    fn process(&mut self, frame: &mut [f32]) {
        let increment = TAU * self.frequency / RATE;

        for pair in frame.as_chunks_mut::<CHANNELS>().0 {
            let gain    = 1.0 - self.depth * 0.5 * (1.0 + self.phase.sin());
            pair[0]    *= gain;
            pair[1]    *= gain;
            self.phase  = (self.phase + increment) % TAU;
        }
    }
}

struct Vibrato {
    frequency: f32,
    depth:     f32,
    phase:     f32,
    line:      Vec<f32>,
    write:     usize,
}

const VIBRATO_MAX_DELAY: usize = 96;

impl Vibrato {
    fn new(frequency: f32, depth: f32) -> Self {
        Self { frequency, depth, phase: 0.0, line: vec![0.0; (VIBRATO_MAX_DELAY + 2) * CHANNELS], write: 0 }
    }

    fn process(&mut self, frame: &mut [f32]) {
        let increment = TAU * self.frequency / RATE;
        let length    = self.line.len() / CHANNELS;

        for pair in frame.as_chunks_mut::<CHANNELS>().0 {
            let delay    = 1.0 + self.depth * VIBRATO_MAX_DELAY as f32 * 0.5 * (1.0 + self.phase.sin());
            let whole    = delay as usize;
            let fraction = delay - whole as f32;

            for (channel, sample) in pair.iter_mut().enumerate() {
                self.line[self.write * CHANNELS + channel] = *sample;
                let a   = self.line[((self.write + length - whole) % length) * CHANNELS + channel];
                let b   = self.line[((self.write + length - whole - 1) % length) * CHANNELS + channel];
                *sample = a + (b - a) * fraction;
            }

            self.write = (self.write + 1) % length;
            self.phase = (self.phase + increment) % TAU;
        }
    }
}

struct Rotation {
    hz:    f64,
    phase: f64,
}

impl Rotation {
    fn process(&mut self, frame: &mut [f32]) {
        let increment = std::f64::consts::TAU * self.hz / f64::from(RATE);

        for pair in frame.as_chunks_mut::<CHANNELS>().0 {
            let sin     = self.phase.sin() as f32;
            pair[0]    *= (sin + 1.0) * 0.5;
            pair[1]    *= (-sin + 1.0) * 0.5;
            self.phase += increment;
        }
    }
}

struct Distortion {
    sin:    Option<(f32, f32)>,
    cos:    Option<(f32, f32)>,
    tan:    Option<(f32, f32)>,
    offset: f32,
    scale:  f32,
}

impl Distortion {
    fn process(&mut self, frame: &mut [f32]) {
        let shaping = self.sin.is_some() || self.cos.is_some() || self.tan.is_some();

        for sample in frame.iter_mut() {
            let input = *sample;

            let shaped = if shaping {
                let mut value = 0.0;

                if let Some((offset, scale)) = self.sin {
                    value += (input * scale + offset).sin();
                }

                if let Some((offset, scale)) = self.cos {
                    value += (input * scale + offset).cos();
                }

                if let Some((offset, scale)) = self.tan {
                    value += (input * scale + offset).tan().clamp(-1.0, 1.0);
                }

                value
            } else {
                input
            };

            *sample = shaped * self.scale + self.offset;
        }
    }
}

struct ChannelMix {
    left_to_left:   f32,
    left_to_right:  f32,
    right_to_left:  f32,
    right_to_right: f32,
}

impl ChannelMix {
    fn process(&mut self, frame: &mut [f32]) {
        for pair in frame.as_chunks_mut::<CHANNELS>().0 {
            let (left, right) = (pair[0], pair[1]);
            pair[0]           = left * self.left_to_left + right * self.right_to_left;
            pair[1]           = left * self.left_to_right + right * self.right_to_right;
        }
    }
}

struct LowPass {
    factor: f32,
    state:  [f32; CHANNELS],
}

impl LowPass {
    fn process(&mut self, frame: &mut [f32]) {
        for pair in frame.as_chunks_mut::<CHANNELS>().0 {
            for (channel, sample) in pair.iter_mut().enumerate() {
                self.state[channel] += (*sample - self.state[channel]) * self.factor;
                *sample              = self.state[channel];
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Biquad {
    b0:    f32,
    b1:    f32,
    b2:    f32,
    a1:    f32,
    a2:    f32,
    boost: f32,
    z1:    [f32; CHANNELS],
    z2:    [f32; CHANNELS],
}

impl Biquad {
    fn high_pass(cutoff_hz: f32, boost: f32) -> Self {
        let omega = TAU * cutoff_hz.clamp(1.0, RATE * 0.45) / RATE;
        let cos   = omega.cos();
        let alpha = omega.sin() / (2.0 * FRAC_1_SQRT_2);
        let a0    = 1.0 + alpha;

        Self {
            b0:    ((1.0 + cos) * 0.5) / a0,
            b1:    -(1.0 + cos) / a0,
            b2:    ((1.0 + cos) * 0.5) / a0,
            a1:    (-2.0 * cos) / a0,
            a2:    (1.0 - alpha) / a0,
            boost,
            ..Self::default()
        }
    }

    fn low_pass(cutoff_hz: f32, boost: f32) -> Self {
        let omega = TAU * cutoff_hz.clamp(1.0, RATE * 0.45) / RATE;
        let cos   = omega.cos();
        let alpha = omega.sin() / (2.0 * FRAC_1_SQRT_2);
        let a0    = 1.0 + alpha;

        Self {
            b0:    ((1.0 - cos) * 0.5) / a0,
            b1:    (1.0 - cos) / a0,
            b2:    ((1.0 - cos) * 0.5) / a0,
            a1:    (-2.0 * cos) / a0,
            a2:    (1.0 - alpha) / a0,
            boost,
            ..Self::default()
        }
    }

    fn process(&mut self, frame: &mut [f32]) {
        for pair in frame.as_chunks_mut::<CHANNELS>().0 {
            for (channel, sample) in pair.iter_mut().enumerate() {
                let input        = *sample;
                let output       = self.b0 * input + self.z1[channel];
                self.z1[channel] = self.b1 * input - self.a1 * output + self.z2[channel];
                self.z2[channel] = self.b2 * input - self.a2 * output;
                *sample          = output * self.boost;
            }
        }
    }
}

struct Echo {
    decay: f32,
    line:  Vec<f32>,
    write: usize,
}

impl Echo {
    fn new(echo_length_secs: f32, decay: f32) -> Self {
        let frames = (echo_length_secs * RATE).round().clamp(1.0, RATE * 10.0) as usize;
        Self { decay: decay.clamp(0.0, 1.0), line: vec![0.0; frames * CHANNELS], write: 0 }
    }

    fn process(&mut self, frame: &mut [f32]) {
        let length = self.line.len() / CHANNELS;

        for pair in frame.as_chunks_mut::<CHANNELS>().0 {
            for (channel, sample) in pair.iter_mut().enumerate() {
                let index        = self.write * CHANNELS + channel;
                let delayed      = self.line[index];
                let output       = *sample + delayed * self.decay;
                self.line[index] = output;
                *sample          = output;
            }

            self.write = (self.write + 1) % length;
        }
    }
}

struct Normalization {
    max_amplitude: f32,
    adaptive:      bool,
    peak:          f32,
}

impl Normalization {
    fn new(max_amplitude: f32, adaptive: bool) -> Self {
        Self { max_amplitude: max_amplitude.clamp(0.0, 1.0), adaptive, peak: 0.0 }
    }

    fn process(&mut self, frame: &mut [f32]) {
        if self.max_amplitude == 0.0 {
            frame.fill(0.0);
            return;
        }

        let frame_peak = frame.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()));

        let active_peak = if self.adaptive {
            self.peak = self.peak.max(frame_peak);
            self.peak
        } else {
            frame_peak
        };

        if active_peak > self.max_amplitude {
            let scale = self.max_amplitude / active_peak;

            for sample in frame.iter_mut() {
                *sample *= scale;
            }
        }
    }
}

enum Stage {
    Equalizer(Box<Equalizer>),
    Karaoke(Karaoke),
    Tremolo(Tremolo),
    Vibrato(Vibrato),
    Rotation(Rotation),
    Distortion(Distortion),
    ChannelMix(ChannelMix),
    LowPass(LowPass),
    HighPass(Biquad),
    DspxLowPass(Biquad),
    Echo(Echo),
    Normalization(Normalization),
}

pub struct FilterChain {
    stages:        Vec<Stage>,
    filter_volume: f32,
    gain:          f32,
}

impl FilterChain {
    pub fn new(filters: &Filters, volume_percent: u16) -> Self {
        let mut stages = Vec::new();

        if let Some(bands) = &filters.equalizer {
            let mut gains = [0.0f32; 15];

            for band in bands {
                if let Some(slot) = gains.get_mut(band.band as usize) {
                    *slot = band.gain.clamp(-0.25, 1.0);
                }
            }

            if gains.iter().any(|gain| *gain != 0.0) {
                let bands = BAND_FREQUENCIES.map(BandPass::third_octave);
                stages.push(Stage::Equalizer(Box::new(Equalizer { gains, bands })));
            }
        }

        if let Some(karaoke) = filters.karaoke {
            stages.push(Stage::Karaoke(Karaoke::new(
                karaoke.level.unwrap_or(1.0),
                karaoke.mono_level.unwrap_or(1.0),
                karaoke.filter_band.unwrap_or(220.0),
                karaoke.filter_width.unwrap_or(100.0).max(1.0),
            )));
        }

        if let Some(tremolo) = filters.tremolo {
            stages.push(Stage::Tremolo(Tremolo {
                frequency: tremolo.frequency.unwrap_or(2.0).max(0.0),
                depth:     tremolo.depth.unwrap_or(0.5).clamp(0.0, 1.0),
                phase:     0.0,
            }));
        }

        if let Some(vibrato) = filters.vibrato {
            stages.push(Stage::Vibrato(Vibrato::new(
                vibrato.frequency.unwrap_or(2.0).clamp(0.0, 14.0),
                vibrato.depth.unwrap_or(0.5).clamp(0.0, 1.0),
            )));
        }

        if let Some(rotation) = filters.rotation {
            stages.push(Stage::Rotation(Rotation { hz: rotation.rotation_hz.unwrap_or(0.0), phase: 0.0 }));
        }

        if let Some(distortion) = filters.distortion {
            let pair = |offset: Option<f32>, scale: Option<f32>| match (offset, scale) {
                (None, None) => None,
                (offset, scale) => Some((offset.unwrap_or(0.0), scale.unwrap_or(1.0))),
            };

            stages.push(Stage::Distortion(Distortion {
                sin:    pair(distortion.sin_offset, distortion.sin_scale),
                cos:    pair(distortion.cos_offset, distortion.cos_scale),
                tan:    pair(distortion.tan_offset, distortion.tan_scale),
                offset: distortion.offset.unwrap_or(0.0),
                scale:  distortion.scale.unwrap_or(1.0),
            }));
        }

        if let Some(mix) = filters.channel_mix {
            stages.push(Stage::ChannelMix(ChannelMix {
                left_to_left:   mix.left_to_left.unwrap_or(1.0),
                left_to_right:  mix.left_to_right.unwrap_or(0.0),
                right_to_left:  mix.right_to_left.unwrap_or(0.0),
                right_to_right: mix.right_to_right.unwrap_or(1.0),
            }));
        }

        if let Some(low_pass) = filters.low_pass {
            let smoothing = low_pass.smoothing.unwrap_or(20.0);

            if smoothing > 1.0 {
                stages.push(Stage::LowPass(LowPass { factor: 1.0 / smoothing, state: [0.0; CHANNELS] }));
            }
        }

        if let Some(high_pass) = filters.plugin_filters.get("high-pass") {
            let cutoff = high_pass.get("cutoffFrequency").and_then(Value::as_f64).unwrap_or(0.0) as f32;
            let boost  = high_pass.get("boostFactor").and_then(Value::as_f64).unwrap_or(1.0) as f32;

            if cutoff > 0.0 && boost > 0.0 {
                stages.push(Stage::HighPass(Biquad::high_pass(cutoff, boost)));
            }
        }

        if let Some(low_pass) = filters.plugin_filters.get("low-pass") {
            let cutoff = low_pass.get("cutoffFrequency").and_then(Value::as_f64).unwrap_or(0.0) as f32;
            let boost  = low_pass.get("boostFactor").and_then(Value::as_f64).unwrap_or(1.0) as f32;

            if cutoff > 0.0 && boost > 0.0 {
                stages.push(Stage::DspxLowPass(Biquad::low_pass(cutoff, boost)));
            }
        }

        if let Some(echo) = filters.plugin_filters.get("echo") {
            let length = echo.get("echoLength").and_then(Value::as_f64).unwrap_or(0.0) as f32;
            let decay  = echo.get("decay").and_then(Value::as_f64).unwrap_or(0.0) as f32;

            if length > 0.0 && decay > 0.0 {
                stages.push(Stage::Echo(Echo::new(length, decay)));
            }
        }

        if let Some(normalization) = filters.plugin_filters.get("normalization") {
            let max_amplitude = normalization.get("maxAmplitude").and_then(Value::as_f64).unwrap_or(1.0) as f32;
            let adaptive      = normalization.get("adaptive").and_then(Value::as_bool).unwrap_or(true);
            stages.push(Stage::Normalization(Normalization::new(max_amplitude, adaptive)));
        }

        let filter_volume = filters.volume.unwrap_or(1.0).clamp(0.0, 5.0);
        let gain          = filter_volume * volume_curve(volume_percent);

        Self { stages, filter_volume, gain }
    }

    pub fn set_volume(&mut self, volume_percent: u16) {
        self.gain = self.filter_volume * volume_curve(volume_percent);
    }

    pub fn is_transparent(&self) -> bool {
        self.stages.is_empty() && self.gain == 1.0
    }

    pub fn process(&mut self, frame: &mut [f32]) {
        for stage in &mut self.stages {
            match stage {
                Stage::Equalizer(stage) => stage.process(frame),
                Stage::Karaoke(stage) => stage.process(frame),
                Stage::Tremolo(stage) => stage.process(frame),
                Stage::Vibrato(stage) => stage.process(frame),
                Stage::Rotation(stage) => stage.process(frame),
                Stage::Distortion(stage) => stage.process(frame),
                Stage::ChannelMix(stage) => stage.process(frame),
                Stage::LowPass(stage) => stage.process(frame),
                Stage::HighPass(stage) => stage.process(frame),
                Stage::DspxLowPass(stage) => stage.process(frame),
                Stage::Echo(stage) => stage.process(frame),
                Stage::Normalization(stage) => stage.process(frame),
            }
        }

        if self.gain != 1.0 {
            for sample in frame.iter_mut() {
                *sample *= self.gain;
            }
        }

        for sample in frame.iter_mut() {
            *sample = soft_clip(*sample);
        }
    }
}

fn volume_curve(percent: u16) -> f32 {
    if percent == 100 {
        return 1.0;
    }

    let clamped = f32::from(percent.min(1_000));

    if clamped <= 150.0 {
        return ((clamped * 0.0079).tan() * 10_000.0).trunc() / 10_000.0;
    }

    (24_621.0 * clamped / 150.0).trunc() / 10_000.0
}

#[inline]
fn soft_clip(sample: f32) -> f32 {
    if sample.abs() <= 0.95 {
        return sample;
    }

    sample.signum() * (0.95 + 0.05 * ((sample.abs() - 0.95) / 0.05 * PI / 2.0).tanh())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tlink_protocol::{ChannelMix as ChannelMixModel, EqualizerBand, Karaoke as KaraokeModel, Rotation as RotationModel};

    fn sine_1khz(frames: usize, amplitude: f32) -> Vec<f32> {
        let mut samples = Vec::with_capacity(frames * CHANNELS);

        for index in 0..frames {
            let value = amplitude * (TAU * 1_000.0 * index as f32 / RATE).sin();
            samples.push(value);
            samples.push(value);
        }

        samples
    }

    fn channel_rms(samples: &[f32], channel: usize) -> f32 {
        let mut sum   = 0.0f64;
        let mut count = 0usize;

        for pair in samples.as_chunks::<CHANNELS>().0 {
            let value = f64::from(pair[channel]);
            sum      += value * value;
            count    += 1;
        }

        (sum / count as f64).sqrt() as f32
    }

    fn assert_within_one_percent(actual: f32, expected: f32) {
        let relative = (actual - expected).abs() / expected.abs().max(1e-6);
        assert!(relative < 0.01, "expected {expected}, got {actual} (diff {:.3}%)", relative * 100.0);
    }

    #[test]
    fn default_filters_at_full_volume_are_transparent() {
        assert!(FilterChain::new(&Filters::default(), 100).is_transparent());
        assert!(!FilterChain::new(&Filters::default(), 50).is_transparent());
    }

    #[test]
    fn zero_gain_equalizer_is_skipped() {
        let filters = Filters { equalizer: Some(vec![EqualizerBand { band: 0, gain: 0.0 }]), ..Filters::default() };
        assert!(FilterChain::new(&filters, 100).is_transparent());
    }

    #[test]
    fn channel_mix_swaps_channels() {
        let filters = Filters {
            channel_mix: Some(ChannelMixModel {
                left_to_left:   Some(0.0),
                left_to_right:  Some(1.0),
                right_to_left:  Some(1.0),
                right_to_right: Some(0.0),
            }),
            ..Filters::default()
        };
        let mut chain = FilterChain::new(&filters, 100);
        let mut frame = [0.5f32, -0.25];
        chain.process(&mut frame);
        assert_eq!(frame, [-0.25, 0.5]);
    }

    #[test]
    fn equalizer_1khz_matches_lavaplayer_gain() {
        let input     = sine_1khz(4_800, 0.25);
        let input_rms = channel_rms(&input[4_800..], 0);

        let boost = Filters { equalizer: Some(vec![EqualizerBand { band: 8, gain: 0.25 }]), ..Filters::default() };
        let mut boosted = input.clone();
        FilterChain::new(&boost, 100).process(&mut boosted);
        assert_within_one_percent(channel_rms(&boosted[4_800..], 0) / input_rms, 2.0);

        let cut = Filters { equalizer: Some(vec![EqualizerBand { band: 8, gain: -0.25 }]), ..Filters::default() };
        let mut muted = input;
        FilterChain::new(&cut, 100).process(&mut muted);
        assert!(channel_rms(&muted[4_800..], 0) / input_rms < 0.01);
    }

    #[test]
    fn karaoke_1khz_matches_lavadsp_resonator() {
        let input     = sine_1khz(9_600, 0.25);
        let input_rms = channel_rms(&input[9_600..], 0);

        let filters = Filters {
            karaoke: Some(KaraokeModel {
                level:        Some(1.0),
                mono_level:   Some(1.0),
                filter_band:  Some(1_000.0),
                filter_width: Some(100.0),
            }),
            ..Filters::default()
        };

        let mut output = input;
        FilterChain::new(&filters, 100).process(&mut output);

        let c     = (-std::f64::consts::TAU * 100.0 / f64::from(RATE)).exp();
        let b     = -4.0 * c / (1.0 + c) * (std::f64::consts::TAU * 1_000.0 / f64::from(RATE)).cos();
        let a     = (1.0 - b * b / (4.0 * c)).sqrt() * (1.0 - c);
        let omega = std::f64::consts::TAU * 1_000.0 / f64::from(RATE);
        let re    = 1.0 + b * omega.cos() + c * (2.0 * omega).cos();
        let im    = -b * omega.sin() - c * (2.0 * omega).sin();
        let gain  = (a / (re * re + im * im).sqrt()) as f32;

        assert_within_one_percent(channel_rms(&output[9_600..], 0) / input_rms, gain);
    }

    #[test]
    fn rotation_1khz_matches_lavadsp_panning() {
        let input     = sine_1khz(48_000, 0.25);
        let input_rms = channel_rms(&input, 0);

        let filters = Filters { rotation: Some(RotationModel { rotation_hz: Some(1.0) }), ..Filters::default() };
        let mut output = input;
        FilterChain::new(&filters, 100).process(&mut output);

        let expected = (3.0f32 / 8.0).sqrt();
        assert_within_one_percent(channel_rms(&output, 0) / input_rms, expected);
        assert_within_one_percent(channel_rms(&output, 1) / input_rms, expected);
    }

    #[test]
    fn volume_curve_1khz_matches_lavaplayer_formula() {
        let input     = sine_1khz(4_800, 0.2);
        let input_rms = channel_rms(&input, 0);

        for (percent, expected) in [(50u16, 0.4169f32), (100, 1.0), (150, 2.4621), (200, 3.2828)] {
            let mut output = input.clone();
            FilterChain::new(&Filters::default(), percent).process(&mut output);
            assert_within_one_percent(channel_rms(&output, 0) / input_rms, expected);
        }
    }

    #[test]
    fn lavadspx_high_pass_echo_and_normalization_work() {
        let mut high_pass_filters = Filters::default();
        high_pass_filters.plugin_filters.insert("high-pass".into(), serde_json::json!({ "cutoffFrequency": 5_000, "boostFactor": 1.0 }));
        let mut hp = sine_1khz(4_800, 0.25);
        FilterChain::new(&high_pass_filters, 100).process(&mut hp);
        assert!(channel_rms(&hp[4_800..], 0) < 0.02);

        let mut echo_filters = Filters::default();
        echo_filters.plugin_filters.insert("echo".into(), serde_json::json!({ "echoLength": 0.01, "decay": 0.5 }));
        let mut echo_buf = vec![0.0f32; 960 * CHANNELS];
        echo_buf[0]      = 0.5;
        echo_buf[1]      = 0.5;
        FilterChain::new(&echo_filters, 100).process(&mut echo_buf);
        assert_within_one_percent(echo_buf[480 * CHANNELS], 0.25);

        let mut norm_filters = Filters::default();
        norm_filters.plugin_filters.insert("normalization".into(), serde_json::json!({ "maxAmplitude": 0.25, "adaptive": true }));
        let mut norm_buf = sine_1khz(960, 0.5);
        FilterChain::new(&norm_filters, 100).process(&mut norm_buf);
        let peak = norm_buf.iter().fold(0.0f32, |max, sample| max.max(sample.abs()));
        assert!(peak <= 0.251, "peak was {peak}");
    }
}
