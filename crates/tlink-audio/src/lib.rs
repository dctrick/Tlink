mod decoder;
mod encoder;
mod error;
pub mod filters;
mod frame;
mod resample;
mod timescale;

pub use decoder::{DecodedChunk, Decoder, MediaInput};
pub use encoder::{Encoder, EncoderSettings};
pub use error::AudioError;
pub use filters::FilterChain;
pub use frame::FrameAssembler;
pub use resample::{Resampler, ResamplingQuality};
pub use timescale::TimescaleStage;

pub const SAMPLE_RATE: u32    = 48_000;
pub const CHANNELS: usize     = 2;
pub const FRAME_SAMPLES: usize = 960;
pub const FRAME_LEN: usize    = FRAME_SAMPLES * CHANNELS;
pub const FRAME_MS: u64       = 20;
