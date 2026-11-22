use std::f64::consts::PI;

const PHASES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResamplingQuality {
    Low,
    Medium,
    High,
}

impl ResamplingQuality {
    fn taps(self) -> usize {
        match self {
            Self::Low => 4,
            Self::Medium => 16,
            Self::High => 32,
        }
    }
}

pub struct Resampler {
    quality:  ResamplingQuality,
    taps:     usize,
    half:     usize,
    step:     f64,
    cutoff:   f64,
    position: f64,
    buffer:   Vec<f32>,
    table:    Vec<f32>,
}

impl Resampler {
    pub fn new(quality: ResamplingQuality) -> Self {
        let taps = quality.taps();
        let half = taps / 2;

        Self {
            quality,
            taps,
            half,
            step:     1.0,
            cutoff:   1.0,
            position: half as f64,
            buffer:   Vec::new(),
            table:    Vec::new(),
        }
    }

    pub fn set_step(&mut self, step: f64) {
        if (step - self.step).abs() < f64::EPSILON {
            return;
        }

        self.step      = step;
        let new_cutoff = (1.0 / step).min(1.0) * if step > 1.0 { 0.95 } else { 1.0 };

        if (self.step - 1.0).abs() < f64::EPSILON {
            self.cutoff   = 1.0;
            self.table    = Vec::new();
            self.buffer   = Vec::new();
            self.position = self.half as f64;
            return;
        }

        if (new_cutoff - self.cutoff).abs() > 0.01 || self.table.is_empty() {
            self.cutoff = new_cutoff;
            self.rebuild_table();
        }
    }

    pub fn reset(&mut self) {
        if self.buffer.is_empty() {
            self.position = self.half as f64;
            return;
        }

        self.buffer.clear();
        self.buffer.resize(self.half * 2, 0.0);
        self.position = self.half as f64;
    }

    fn rebuild_table(&mut self) {
        if self.quality == ResamplingQuality::Low {
            self.table.clear();
            return;
        }

        let taps   = self.taps;
        let half   = self.half as f64;
        let cutoff = self.cutoff;
        self.table = Vec::with_capacity((PHASES + 1) * taps);

        for phase in 0..=PHASES {
            let frac = phase as f64 / PHASES as f64;

            for tap in 0..taps {
                let x      = tap as f64 - (half - 1.0) - frac;
                let sinc   = if x.abs() < 1e-9 { 1.0 } else { (PI * x * cutoff).sin() / (PI * x) };
                let n      = (x + half) / (2.0 * half);
                let window = 0.42 - 0.5 * (2.0 * PI * n).cos() + 0.08 * (4.0 * PI * n).cos();
                self.table.push((sinc * window) as f32);
            }
        }

        for phase in 0..=PHASES {
            let row = &mut self.table[phase * taps..(phase + 1) * taps];
            let sum: f32 = row.iter().sum();

            if sum.abs() > 1e-6 {
                row.iter_mut().for_each(|coefficient| *coefficient /= sum);
            }
        }
    }

    pub fn process(&mut self, input: &[f32], output: &mut Vec<f32>) {
        if (self.step - 1.0).abs() < f64::EPSILON && self.buffer.is_empty() {
            output.extend_from_slice(input);
            return;
        }

        if self.buffer.is_empty() {
            self.buffer.resize(self.half * 2, 0.0);
        }

        if self.quality != ResamplingQuality::Low && self.table.is_empty() {
            self.rebuild_table();
        }

        self.buffer.extend_from_slice(input);
        let frames = self.buffer.len() / 2;

        loop {
            let base = self.position as usize;

            if base + self.half >= frames {
                break;
            }

            let frac = self.position - base as f64;

            if frac == 0.0 && self.step == 1.0 {
                output.push(self.buffer[base * 2]);
                output.push(self.buffer[base * 2 + 1]);
            } else {
                let (left, right) = self.interpolate(base, frac);
                output.push(left);
                output.push(right);
            }

            self.position += self.step;
        }

        let keep_from = (self.position as usize).saturating_sub(self.half);

        if keep_from > 0 {
            let drain      = keep_from.min(frames);
            self.buffer.drain(..drain * 2);
            self.position -= drain as f64;
        }
    }

    fn interpolate(&self, base: usize, frac: f64) -> (f32, f32) {
        if self.quality == ResamplingQuality::Low {
            return self.cubic(base, frac as f32);
        }

        let scaled    = frac * PHASES as f64;
        let phase     = scaled as usize;
        let mix       = (scaled - phase as f64) as f32;
        let row_a     = &self.table[phase * self.taps..(phase + 1) * self.taps];
        let row_b     = &self.table[(phase + 1) * self.taps..(phase + 2) * self.taps];
        let start     = base + 1 - self.half;
        let mut left  = 0.0f32;
        let mut right = 0.0f32;

        for tap in 0..self.taps {
            let coefficient = row_a[tap] + (row_b[tap] - row_a[tap]) * mix;
            let index       = (start + tap) * 2;
            left           += self.buffer[index] * coefficient;
            right          += self.buffer[index + 1] * coefficient;
        }

        (left, right)
    }

    fn cubic(&self, base: usize, t: f32) -> (f32, f32) {
        let sample = |frame: usize, channel: usize| self.buffer[frame * 2 + channel];
        let mut out = [0.0f32; 2];

        for (channel, value) in out.iter_mut().enumerate() {
            let y0 = sample(base - 1, channel);
            let y1 = sample(base, channel);
            let y2 = sample(base + 1, channel);
            let y3 = sample(base + 2, channel);
            let c1 = 0.5 * (y2 - y0);
            let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
            let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
            *value = ((c3 * t + c2) * t + c1) * t + y1;
        }

        (out[0], out[1])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: f64, frequency: f64, frames: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|index| {
                let value = (2.0 * PI * frequency * index as f64 / rate).sin() as f32;
                [value, value]
            })
            .collect()
    }

    #[test]
    fn identity_step_passes_samples_through() {
        let input = sine(48_000.0, 440.0, 4_800);

        for quality in [ResamplingQuality::Low, ResamplingQuality::Medium, ResamplingQuality::High] {
            let mut resampler = Resampler::new(quality);
            let mut output    = Vec::new();
            resampler.process(&input, &mut output);
            let compare       = output.len() / 2;
            assert!(compare >= input.len() / 2 - resampler.half);

            for index in 0..compare {
                assert!((output[index * 2] - input[index * 2]).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn converts_44100_to_48000_with_expected_length() {
        let input         = sine(44_100.0, 1_000.0, 44_100);
        let mut resampler = Resampler::new(ResamplingQuality::Medium);
        resampler.set_step(44_100.0 / 48_000.0);
        let mut output = Vec::new();
        resampler.process(&input, &mut output);
        let frames = output.len() / 2;
        assert!((47_900..=48_000).contains(&frames), "{frames}");

        let expected   = sine(48_000.0, 1_000.0, frames);
        let error: f32 = (1_000..frames - 1_000)
            .map(|index| (output[index * 2] - expected[index * 2]).abs())
            .fold(0.0, f32::max);
        assert!(error < 0.02, "{error}");
    }
}
