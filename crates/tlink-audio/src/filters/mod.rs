use std::f32::consts::{PI, TAU};

use tlink_protocol::Filters;

use crate::{CHANNELS, SAMPLE_RATE};

pub const BAND_FREQUENCIES: [f32; 15] = [
    25.0, 40.0, 63.0, 100.0, 160.0, 250.0, 400.0, 630.0, 1_000.0, 1_600.0, 2_500.0, 4_000.0, 6_300.0, 10_000.0, 16_000.0,
];

pub const FILTER_NAMES: [&str; 10] = [
    "volume", "equalizer", "karaoke", "timescale", "tremolo", "vibrato", "distortion", "rotation", "channelMix", "lowPass",
];

const RATE: f32 = SAMPLE_RATE as f32;

#[derive(Clone, Copy, Default)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: [f32; CHANNELS],
    z2: [f32; CHANNELS],
}

impl Biquad {
    fn band_pass(frequency: f32, q: f32) -> Self {
        let omega = TAU * frequency.min(RATE * 0.45) / RATE;
        let alpha = omega.sin() / (2.0 * q);
        let a0    = 1.0 + alpha;

        Self {
            b0: alpha / a0,
            b1: 0.0,
            b2: -alpha / a0,
            a1: -2.0 * omega.cos() / a0,
            a2: (1.0 - alpha) / a0,
            ..Self::default()
        }
    }

    #[inline]
    fn run(&mut self, channel: usize, input: f32) -> f32 {
        let output         = self.b0 * input + self.z1[channel];
        self.z1[channel]   = self.b1 * input - self.a1 * output + self.z2[channel];
        self.z2[channel]   = self.b2 * input - self.a2 * output;
        output
    }
}

struct Equalizer {
    gains: [f32; 15],
    bands: [Biquad; 15],
}

impl Equalizer {
    fn process(&mut self, frame: &mut [f32]) {
        for pair in frame.as_chunks_mut::<CHANNELS>().0 {
            for (channel, sample) in pair.iter_mut().enumerate() {
                let input      = *sample;
                let mut output = input;

                for (band, gain) in self.bands.iter_mut().zip(self.gains) {
                    if gain != 0.0 {
                        output += band.run(channel, input) * gain * 4.0;
                    }
                }

                *sample = output;
            }
        }
    }
}

struct Karaoke {
    level:      f32,
    mono_level: f32,
    band:       Biquad,
}

impl Karaoke {
    fn process(&mut self, frame: &mut [f32]) {
        for pair in frame.as_chunks_mut::<CHANNELS>().0 {
            let (left, right) = (pair[0], pair[1]);
            let center        = (left + right) * 0.5;
            let kept          = self.band.run(0, center) * self.mono_level;
            let removed       = (center - kept) * self.level;
            pair[0]           = left - removed;
            pair[1]           = right - removed;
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
    hz:    f32,
    phase: f32,
}

impl Rotation {
    fn process(&mut self, frame: &mut [f32]) {
        let increment = TAU * self.hz / RATE;

        for pair in frame.as_chunks_mut::<CHANNELS>().0 {
            let pan     = self.phase.sin();
            pair[0]    *= (1.0 - pan) * 0.5 + 0.25;
            pair[1]    *= (1.0 + pan) * 0.5 + 0.25;
            self.phase  = (self.phase + increment) % TAU;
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

enum Stage {
    Equalizer(Box<Equalizer>),
    Karaoke(Karaoke),
    Tremolo(Tremolo),
    Vibrato(Vibrato),
    Rotation(Rotation),
    Distortion(Distortion),
    ChannelMix(ChannelMix),
    LowPass(LowPass),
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
                let bands = BAND_FREQUENCIES.map(|frequency| Biquad::band_pass(frequency, 1.6));
                stages.push(Stage::Equalizer(Box::new(Equalizer { gains, bands })));
            }
        }

        if let Some(karaoke) = filters.karaoke {
            stages.push(Stage::Karaoke(Karaoke {
                level:      karaoke.level.unwrap_or(1.0),
                mono_level: karaoke.mono_level.unwrap_or(1.0),
                band:       Biquad::band_pass(karaoke.filter_band.unwrap_or(220.0), karaoke.filter_band.unwrap_or(220.0) / karaoke.filter_width.unwrap_or(100.0).max(1.0)),
            }));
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
            stages.push(Stage::Rotation(Rotation { hz: rotation.rotation_hz.unwrap_or(0.0) as f32, phase: 0.0 }));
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
    let percent = f32::from(percent.min(1_000));
    let unity   = (100.0f32 * 0.0079).tan();

    if percent <= 150.0 {
        return (percent * 0.0079).tan() / unity;
    }

    (150.0f32 * 0.0079).tan() / unity * percent / 150.0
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
    use tlink_protocol::{ChannelMix as ChannelMixModel, EqualizerBand};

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
}
