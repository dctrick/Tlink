use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{Time, TimeBase, Timestamp};

use crate::error::AudioError;
use crate::{CHANNELS, FRAME_SAMPLES, SAMPLE_RATE};

pub struct MediaInput {
    pub source:    Box<dyn MediaSource>,
    pub extension: Option<String>,
    pub mime:      Option<String>,
}

pub enum DecodedChunk<'a> {
    Pcm { samples: &'a [f32], rate: u32, position_ms: u64 },
    Opus { packet: &'a [u8], position_ms: u64 },
}

enum Codec {
    Symphonia(Box<dyn AudioDecoder>),
    Opus { decoder: opus::Decoder, channels: usize },
}

pub struct Decoder {
    format:      Box<dyn FormatReader>,
    codec:       Codec,
    track_id:    u32,
    time_base:   Option<TimeBase>,
    rate:        u32,
    duration_ms: Option<u64>,
    interleaved: Vec<f32>,
    stereo:      Vec<f32>,
    packet:      Vec<u8>,
    position_ms: u64,
    passthrough: bool,
}

impl Decoder {
    pub fn open(input: MediaInput) -> Result<Self, AudioError> {
        let stream   = MediaSourceStream::new(input.source, MediaSourceStreamOptions { buffer_len: 256 * 1024 });
        let mut hint = Hint::new();

        if let Some(extension) = &input.extension {
            hint.with_extension(extension);
        }

        if let Some(mime) = &input.mime {
            hint.mime_type(mime);
        }

        let format = symphonia::default::get_probe().probe(
            &hint,
            stream,
            FormatOptions::default(),
            MetadataOptions::default(),
        )?;

        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| AudioError::Unsupported("no audio track".into()))?;

        let params = track
            .codec_params
            .as_ref()
            .and_then(|params| params.audio())
            .ok_or_else(|| AudioError::Unsupported("track has no audio codec parameters".into()))?
            .clone();

        let track_id  = track.id;
        let time_base = track.time_base;
        let channels  = params.channels.as_ref().map(|channels| channels.count()).unwrap_or(CHANNELS);

        let duration_ms = match (track.num_frames, time_base) {
            (Some(frames), Some(base)) => base.calc_time(Timestamp::new(frames as i64)).map(time_to_ms),
            _ => None,
        };

        let (codec, rate) = if params.codec == CODEC_ID_OPUS {
            let decoder = opus::Decoder::new(SAMPLE_RATE, opus::Channels::Stereo)?;
            (Codec::Opus { decoder, channels }, SAMPLE_RATE)
        } else {
            let decoder = symphonia::default::get_codecs().make_audio_decoder(&params, &AudioDecoderOptions::default())?;
            let rate    = params.sample_rate.ok_or_else(|| AudioError::Unsupported("unknown sample rate".into()))?;
            (Codec::Symphonia(decoder), rate)
        };

        Ok(Self {
            format,
            codec,
            track_id,
            time_base,
            rate,
            duration_ms,
            interleaved: Vec::with_capacity(16_384),
            stereo:      Vec::with_capacity(16_384),
            packet:      Vec::with_capacity(1_500),
            position_ms: 0,
            passthrough: false,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.rate
    }

    pub fn duration_ms(&self) -> Option<u64> {
        self.duration_ms
    }

    pub fn position_ms(&self) -> u64 {
        self.position_ms
    }

    pub fn supports_passthrough(&self) -> bool {
        matches!(self.codec, Codec::Opus { channels: 2, .. })
    }

    pub fn set_passthrough(&mut self, enabled: bool) {
        let enabled = enabled && self.supports_passthrough();

        if self.passthrough && !enabled
            && let Codec::Opus { decoder, .. } = &mut self.codec
            && let Err(error) = decoder.reset_state()
        {
            tracing::warn!(%error, "opus decoder reset failed");
        }

        self.passthrough = enabled;
    }

    pub fn seek(&mut self, position_ms: u64) -> Result<u64, AudioError> {
        let seeked = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time { time: Time::from_millis_u64(position_ms), track_id: Some(self.track_id) },
            )
            .map_err(|error| AudioError::Seek(error.to_string()))?;

        match &mut self.codec {
            Codec::Symphonia(decoder) => decoder.reset(),
            Codec::Opus { decoder, .. } => decoder.reset_state()?,
        }

        self.position_ms = self.timestamp_ms(seeked.actual_ts).unwrap_or(position_ms);
        Ok(self.position_ms)
    }

    fn timestamp_ms(&self, timestamp: Timestamp) -> Option<u64> {
        self.time_base.and_then(|base| base.calc_time(timestamp)).map(time_to_ms)
    }

    pub fn next_chunk(&mut self) -> Result<Option<DecodedChunk<'_>>, AudioError> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => return Ok(None),
                Err(SymphoniaError::IoError(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(SymphoniaError::ResetRequired) => {
                    if let Codec::Symphonia(decoder) = &mut self.codec {
                        decoder.reset();
                    }
                    continue;
                }
                Err(error) => return Err(error.into()),
            };

            if packet.track_id != self.track_id {
                continue;
            }

            if let Some(position) = self.timestamp_ms(packet.pts) {
                self.position_ms = position;
            }

            let position_ms = self.position_ms;

            match &mut self.codec {
                Codec::Opus { decoder, .. } => {
                    if self.passthrough && packet.dur.get() == FRAME_SAMPLES as u64 {
                        self.packet.clear();
                        self.packet.extend_from_slice(&packet.data);
                        return Ok(Some(DecodedChunk::Opus { packet: &self.packet, position_ms }));
                    }

                    self.stereo.resize(FRAME_SAMPLES * 6 * CHANNELS, 0.0);

                    let decoded = match decoder.decode_float(&packet.data, &mut self.stereo, false) {
                        Ok(decoded) => decoded,
                        Err(error) => {
                            tracing::debug!(%error, "skipping corrupt opus packet");
                            continue;
                        }
                    };

                    self.stereo.truncate(decoded * CHANNELS);
                    return Ok(Some(DecodedChunk::Pcm { samples: &self.stereo, rate: SAMPLE_RATE, position_ms }));
                }
                Codec::Symphonia(decoder) => {
                    let buffer = match decoder.decode(&packet) {
                        Ok(buffer) => buffer,
                        Err(SymphoniaError::DecodeError(error)) => {
                            tracing::debug!(error, "skipping corrupt packet");
                            continue;
                        }
                        Err(error) => return Err(error.into()),
                    };

                    let channels = buffer.spec().channels().count().max(1);
                    let rate     = buffer.spec().rate();
                    self.interleaved.resize(buffer.samples_interleaved(), 0.0);
                    buffer.copy_to_slice_interleaved(&mut self.interleaved);
                    to_stereo(&self.interleaved, channels, &mut self.stereo);
                    return Ok(Some(DecodedChunk::Pcm { samples: &self.stereo, rate, position_ms }));
                }
            }
        }
    }
}

fn time_to_ms(time: Time) -> u64 {
    time.as_millis().max(0) as u64
}

fn to_stereo(input: &[f32], channels: usize, output: &mut Vec<f32>) {
    output.clear();

    match channels {
        1 => output.extend(input.iter().flat_map(|sample| [*sample, *sample])),
        2 => output.extend_from_slice(input),
        _ => output.extend(input.chunks_exact(channels).flat_map(|frame| [frame[0], frame[1]])),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn wav(rate: u32, seconds: u32) -> Vec<u8> {
        let frames   = rate * seconds;
        let data_len = frames * 4;
        let mut out  = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * 4).to_le_bytes());
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());

        for index in 0..frames {
            let value = ((index as f32 / rate as f32 * 440.0 * std::f32::consts::TAU).sin() * 10_000.0) as i16;
            out.extend_from_slice(&value.to_le_bytes());
            out.extend_from_slice(&value.to_le_bytes());
        }

        out
    }

    #[test]
    fn decodes_and_seeks_wav() {
        let input = MediaInput { source: Box::new(Cursor::new(wav(44_100, 3))), extension: Some("wav".into()), mime: None };
        let mut decoder = Decoder::open(input).unwrap();
        assert_eq!(decoder.sample_rate(), 44_100);
        assert_eq!(decoder.duration_ms(), Some(3_000));

        let mut samples = 0;

        while let Some(chunk) = decoder.next_chunk().unwrap() {
            let DecodedChunk::Pcm { samples: pcm, .. } = chunk else { panic!("expected pcm") };
            samples += pcm.len();
        }

        assert_eq!(samples, 44_100 * 3 * 2);
        let landed = decoder.seek(1_500).unwrap();
        assert!((1_400..=1_600).contains(&landed), "{landed}");
    }
}
