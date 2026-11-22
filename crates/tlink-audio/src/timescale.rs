use tlink_protocol::Timescale;

use crate::resample::{Resampler, ResamplingQuality};
use crate::{CHANNELS, SAMPLE_RATE};

const OVERLAP: usize     = 384;
const SEEK: usize        = 720;
const COARSE_STEP: usize = 8;

fn sequence_frames(tempo: f64) -> usize {
    let ms     = (82.0 - 42.0 * (tempo - 0.5) / 1.5).clamp(40.0, 82.0);
    let frames = (ms * f64::from(SAMPLE_RATE) / 1_000.0).round() as usize;
    frames.max(OVERLAP * 2 + 1)
}

pub struct TimescaleStage {
    resampler:   Resampler,
    input_rate:  u32,
    speed:       f64,
    pitch:       f64,
    rate:        f64,
    tempo:       f64,
    stretcher:   Option<Stretcher>,
    scratch:     Vec<f32>,
}

impl TimescaleStage {
    pub fn new(quality: ResamplingQuality) -> Self {
        Self {
            resampler:  Resampler::new(quality),
            input_rate: SAMPLE_RATE,
            speed:      1.0,
            pitch:      1.0,
            rate:       1.0,
            tempo:      1.0,
            stretcher:  None,
            scratch:    Vec::new(),
        }
    }

    pub fn configure(&mut self, input_rate: u32, timescale: Option<&Timescale>) {
        let (speed, pitch, rate) = match timescale {
            Some(timescale) => (
                positive(timescale.speed),
                positive(timescale.pitch),
                positive(timescale.rate),
            ),
            None => (1.0, 1.0, 1.0),
        };

        self.input_rate = input_rate;
        self.speed      = speed;
        self.pitch      = pitch;
        self.rate       = rate;
        self.tempo      = speed / pitch;
        self.resampler.set_step(f64::from(input_rate) / f64::from(SAMPLE_RATE) * pitch * rate);

        if (self.tempo - 1.0).abs() < 1e-6 {
            self.stretcher = None;
            self.scratch   = Vec::new();
        } else {
            self.stretcher.get_or_insert_with(Stretcher::new).tempo = self.tempo;
        }
    }

    pub fn speed_factor(&self) -> f64 {
        self.speed * self.rate
    }

    pub fn reset(&mut self) {
        self.resampler.reset();

        if let Some(stretcher) = self.stretcher.as_mut() {
            stretcher.reset();
        }

        self.scratch.clear();
    }

    pub fn process(&mut self, input: &[f32], output: &mut Vec<f32>) {
        let Some(stretcher) = self.stretcher.as_mut() else {
            self.resampler.process(input, output);
            return;
        };

        self.scratch.clear();
        self.resampler.process(input, &mut self.scratch);
        stretcher.process(&self.scratch, output);
    }
}

fn positive(value: Option<f64>) -> f64 {
    match value {
        Some(value) if value > 0.0 => value,
        _ => 1.0,
    }
}

struct Stretcher {
    tempo:    f64,
    input:    Vec<f32>,
    tail:     Vec<f32>,
    skip_acc: f64,
    primed:   bool,
}

impl Stretcher {
    fn new() -> Self {
        Self {
            tempo:    1.0,
            input:    Vec::with_capacity((sequence_frames(0.5) + SEEK) * CHANNELS * 2),
            tail:     vec![0.0; OVERLAP * CHANNELS],
            skip_acc: 0.0,
            primed:   false,
        }
    }

    fn reset(&mut self) {
        self.input.clear();
        self.tail.iter_mut().for_each(|sample| *sample = 0.0);
        self.skip_acc = 0.0;
        self.primed   = false;
    }

    fn process(&mut self, samples: &[f32], output: &mut Vec<f32>) {
        self.input.extend_from_slice(samples);
        let sequence     = sequence_frames(self.tempo);
        let nominal_skip = (sequence - OVERLAP) as f64 * self.tempo;

        while self.input.len() / CHANNELS >= sequence + SEEK + OVERLAP {
            let offset = if self.primed { self.best_offset() } else { 0 };

            for frame in 0..OVERLAP {
                let fade_in  = frame as f32 / OVERLAP as f32;
                let fade_out = 1.0 - fade_in;

                for channel in 0..CHANNELS {
                    let index = (offset + frame) * CHANNELS + channel;
                    output.push(self.tail[frame * CHANNELS + channel] * fade_out + self.input[index] * fade_in);
                }
            }

            let body_start = (offset + OVERLAP) * CHANNELS;
            let body_end   = (offset + sequence - OVERLAP) * CHANNELS;
            output.extend_from_slice(&self.input[body_start..body_end]);
            self.tail.copy_from_slice(&self.input[body_end..body_end + OVERLAP * CHANNELS]);
            self.primed = true;

            self.skip_acc += nominal_skip;
            let skip       = self.skip_acc as usize;
            self.skip_acc -= skip as f64;
            let drain      = (skip * CHANNELS).min(self.input.len());
            self.input.drain(..drain);
        }
    }

    fn correlation(&self, offset: usize, stride: usize) -> f32 {
        let mut correlation = 0.0f32;
        let mut energy      = 1e-9f32;

        for frame in (0..OVERLAP).step_by(stride) {
            let candidate = self.input[(offset + frame) * CHANNELS] + self.input[(offset + frame) * CHANNELS + 1];
            let reference = self.tail[frame * CHANNELS] + self.tail[frame * CHANNELS + 1];
            correlation  += candidate * reference;
            energy       += candidate * candidate;
        }

        correlation / energy.sqrt()
    }

    fn best_offset(&self) -> usize {
        let mut coarse_best  = 0;
        let mut coarse_score = f32::MIN;

        for offset in (0..SEEK).step_by(COARSE_STEP) {
            let score = self.correlation(offset, 4);

            if score > coarse_score {
                coarse_score = score;
                coarse_best  = offset;
            }
        }

        let start          = coarse_best.saturating_sub(COARSE_STEP);
        let end            = (coarse_best + COARSE_STEP + 1).min(SEEK);
        let mut best       = coarse_best;
        let mut best_score = f32::MIN;

        for offset in start..end {
            let score = self.correlation(offset, 2);

            if score > best_score {
                best_score = score;
                best       = offset;
            }
        }

        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_two_halves_output_length() {
        let mut stage = TimescaleStage::new(ResamplingQuality::Low);
        stage.configure(48_000, Some(&Timescale { speed: Some(2.0), pitch: Some(1.0), rate: Some(1.0) }));
        let input      = vec![0.25f32; 48_000 * 2 * 4];
        let mut output = Vec::new();
        stage.process(&input, &mut output);
        let frames = output.len() / 2;
        assert!((86_000..=98_000).contains(&frames), "{frames}");
    }

    #[test]
    fn rate_two_halves_output_length_without_stretch() {
        let mut stage = TimescaleStage::new(ResamplingQuality::Low);
        stage.configure(48_000, Some(&Timescale { speed: Some(1.0), pitch: Some(1.0), rate: Some(2.0) }));
        let input      = vec![0.25f32; 48_000 * 2];
        let mut output = Vec::new();
        stage.process(&input, &mut output);
        let frames = output.len() / 2;
        assert!((23_900..=24_100).contains(&frames), "{frames}");
    }

    #[test]
    fn sequence_scales_inversely_with_tempo() {
        assert!(sequence_frames(0.5) > sequence_frames(1.0));
        assert!(sequence_frames(1.0) > sequence_frames(2.0));
    }
}
