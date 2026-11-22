use opus::{Application, Bitrate, Channels};

use crate::error::AudioError;
use crate::{FRAME_LEN, SAMPLE_RATE};

#[derive(Debug, Clone, Copy)]
pub struct EncoderSettings {
    pub complexity:       i32,
    pub bitrate:          Option<i32>,
    pub packet_loss_perc: i32,
}

pub struct Encoder {
    inner:  opus::Encoder,
    output: Vec<u8>,
}

impl Encoder {
    pub fn new(settings: EncoderSettings) -> Result<Self, AudioError> {
        let mut inner = opus::Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::Audio)?;
        inner.set_complexity(settings.complexity.clamp(0, 10))?;
        inner.set_inband_fec(settings.packet_loss_perc > 0)?;
        inner.set_packet_loss_perc(settings.packet_loss_perc.clamp(0, 100))?;

        match settings.bitrate {
            Some(bits) => inner.set_bitrate(Bitrate::Bits(bits))?,
            None => inner.set_bitrate(Bitrate::Auto)?,
        }

        Ok(Self { inner, output: vec![0; 4_000] })
    }

    pub fn encode(&mut self, frame: &[f32; FRAME_LEN]) -> Result<&[u8], AudioError> {
        let length = self.inner.encode_float(frame, &mut self.output)?;
        Ok(&self.output[..length])
    }

    pub fn reset(&mut self) -> Result<(), AudioError> {
        self.inner.reset_state()?;
        Ok(())
    }
}
