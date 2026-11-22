use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

use crate::error::TrackCodecError;

const TRACK_INFO_VERSIONED: u32 = 1;
const TRACK_INFO_VERSION: u8    = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackInfo {
    pub identifier:  String,
    pub is_seekable: bool,
    pub author:      String,
    pub length:      u64,
    pub is_stream:   bool,
    pub position:    u64,
    pub title:       String,
    pub uri:         Option<String>,
    pub artwork_url: Option<String>,
    pub isrc:        Option<String>,
    pub source_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedTrack {
    pub info:        TrackInfo,
    pub source_data: Vec<u8>,
}

pub fn encode_track(info: &TrackInfo, source_data: &[u8]) -> String {
    let mut body = Vec::with_capacity(256);
    body.push(TRACK_INFO_VERSION);
    write_utf(&mut body, &info.title);
    write_utf(&mut body, &info.author);
    body.extend_from_slice(&(info.length as i64).to_be_bytes());
    write_utf(&mut body, &info.identifier);
    body.push(u8::from(info.is_stream));
    write_nullable_utf(&mut body, info.uri.as_deref());
    write_nullable_utf(&mut body, info.artwork_url.as_deref());
    write_nullable_utf(&mut body, info.isrc.as_deref());
    write_utf(&mut body, &info.source_name);
    body.extend_from_slice(source_data);
    body.extend_from_slice(&(info.position as i64).to_be_bytes());

    let header      = (TRACK_INFO_VERSIONED << 30) | body.len() as u32;
    let mut message = Vec::with_capacity(body.len() + 4);
    message.extend_from_slice(&header.to_be_bytes());
    message.extend_from_slice(&body);
    STANDARD.encode(message)
}

pub fn decode_track(encoded: &str) -> Result<DecodedTrack, TrackCodecError> {
    let bytes      = STANDARD.decode(encoded)?;
    let mut reader = Reader { bytes: &bytes, pos: 0 };
    let header     = reader.u32()?;
    let flags      = header >> 30;
    let size       = (header & 0x3FFF_FFFF) as usize;

    if size != bytes.len() - 4 {
        return Err(TrackCodecError::SizeMismatch { declared: size, actual: bytes.len() - 4 });
    }

    let version = if flags & TRACK_INFO_VERSIONED != 0 {
        reader.u8()?
    } else {
        1
    };

    if !(1..=TRACK_INFO_VERSION).contains(&version) {
        return Err(TrackCodecError::UnsupportedVersion(version));
    }

    let title      = reader.utf()?;
    let author     = reader.utf()?;
    let length     = reader.i64()?;
    let identifier = reader.utf()?;
    let is_stream  = reader.u8()? != 0;
    let uri        = if version >= 2 { reader.nullable_utf()? } else { None };

    let (artwork_url, isrc) = if version >= 3 {
        (reader.nullable_utf()?, reader.nullable_utf()?)
    } else {
        (None, None)
    };

    let source_name = reader.utf()?;
    let tail_start  = bytes.len().checked_sub(8).ok_or(TrackCodecError::UnexpectedEnd)?;

    if reader.pos > tail_start {
        return Err(TrackCodecError::UnexpectedEnd);
    }

    let source_data = bytes[reader.pos..tail_start].to_vec();
    reader.pos      = tail_start;
    let position    = reader.i64()?;

    Ok(DecodedTrack {
        info: TrackInfo {
            identifier,
            is_seekable: !is_stream,
            author,
            length: length.max(0) as u64,
            is_stream,
            position: position.max(0) as u64,
            title,
            uri,
            artwork_url,
            isrc,
            source_name,
        },
        source_data,
    })
}

pub fn write_utf(out: &mut Vec<u8>, value: &str) {
    let start = out.len();
    out.extend_from_slice(&[0, 0]);

    for unit in value.encode_utf16() {
        match unit {
            0x0001..=0x007F => out.push(unit as u8),
            0x0000 | 0x0080..=0x07FF => {
                out.push(0xC0 | ((unit >> 6) & 0x1F) as u8);
                out.push(0x80 | (unit & 0x3F) as u8);
            }
            _ => {
                out.push(0xE0 | ((unit >> 12) & 0x0F) as u8);
                out.push(0x80 | ((unit >> 6) & 0x3F) as u8);
                out.push(0x80 | (unit & 0x3F) as u8);
            }
        }
    }

    let length = (out.len() - start - 2).min(u16::MAX as usize) as u16;
    out[start..start + 2].copy_from_slice(&length.to_be_bytes());
}

fn write_nullable_utf(out: &mut Vec<u8>, value: Option<&str>) {
    match value {
        Some(text) => {
            out.push(1);
            write_utf(out, text);
        }
        None => out.push(0),
    }
}

pub struct Reader<'a> {
    pub bytes: &'a [u8],
    pub pos:   usize,
}

impl Reader<'_> {
    fn take(&mut self, count: usize) -> Result<&[u8], TrackCodecError> {
        let end = self.pos.checked_add(count).ok_or(TrackCodecError::UnexpectedEnd)?;

        if end > self.bytes.len() {
            return Err(TrackCodecError::UnexpectedEnd);
        }

        let slice = &self.bytes[self.pos..end];
        self.pos  = end;
        Ok(slice)
    }

    pub fn u8(&mut self) -> Result<u8, TrackCodecError> {
        Ok(self.take(1)?[0])
    }

    pub fn u16(&mut self) -> Result<u16, TrackCodecError> {
        let raw = self.take(2)?;
        Ok(u16::from_be_bytes([raw[0], raw[1]]))
    }

    pub fn u32(&mut self) -> Result<u32, TrackCodecError> {
        let raw = self.take(4)?;
        Ok(u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]))
    }

    pub fn i64(&mut self) -> Result<i64, TrackCodecError> {
        let raw: [u8; 8] = self.take(8)?.try_into().map_err(|_| TrackCodecError::UnexpectedEnd)?;
        Ok(i64::from_be_bytes(raw))
    }

    pub fn utf(&mut self) -> Result<String, TrackCodecError> {
        let length = self.u16()? as usize;
        decode_modified_utf8(self.take(length)?)
    }

    pub fn nullable_utf(&mut self) -> Result<Option<String>, TrackCodecError> {
        if self.u8()? == 0 {
            return Ok(None);
        }

        Ok(Some(self.utf()?))
    }
}

fn decode_modified_utf8(raw: &[u8]) -> Result<String, TrackCodecError> {
    let mut units = Vec::with_capacity(raw.len());
    let mut index = 0;

    while index < raw.len() {
        let first = raw[index] as u16;

        if first & 0x80 == 0 {
            units.push(first);
            index += 1;
        } else if first & 0xE0 == 0xC0 {
            let second = *raw.get(index + 1).ok_or(TrackCodecError::InvalidUtf)? as u16;
            units.push(((first & 0x1F) << 6) | (second & 0x3F));
            index += 2;
        } else if first & 0xF0 == 0xE0 {
            let second = *raw.get(index + 1).ok_or(TrackCodecError::InvalidUtf)? as u16;
            let third  = *raw.get(index + 2).ok_or(TrackCodecError::InvalidUtf)? as u16;
            units.push(((first & 0x0F) << 12) | ((second & 0x3F) << 6) | (third & 0x3F));
            index += 3;
        } else {
            return Err(TrackCodecError::InvalidUtf);
        }
    }

    String::from_utf16(&units).map_err(|_| TrackCodecError::InvalidUtf)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAVALINK_SAMPLE: &str = "QAAAjQIAJVJpY2sgQXN0bGV5IC0gTmV2ZXIgR29ubmEgR2l2ZSBZb3UgVXAADlJpY2tBc3RsZXlWRVZPAAAAAAADPCAAC2RRdzR3OVdnWGNRAAEAK2h0dHBzOi8vd3d3LnlvdXR1YmUuY29tL3dhdGNoP3Y9ZFF3NHc5V2dYY1EAB3lvdXR1YmUAAAAAAAAAAA==";

    fn sample_info() -> TrackInfo {
        TrackInfo {
            identifier:  "id\u{0}ünï😀".into(),
            is_seekable: true,
            author:      "Author".into(),
            length:      212_000,
            is_stream:   false,
            position:    1_500,
            title:       "Title".into(),
            uri:         Some("https://example.com/a.mp3".into()),
            artwork_url: None,
            isrc:        Some("USRC17607839".into()),
            source_name: "http".into(),
        }
    }

    #[test]
    fn decodes_lavalink_v2_sample() {
        let decoded = decode_track(LAVALINK_SAMPLE).unwrap();
        assert_eq!(decoded.info.title, "Rick Astley - Never Gonna Give You Up");
        assert_eq!(decoded.info.author, "RickAstleyVEVO");
        assert_eq!(decoded.info.length, 212_000);
        assert_eq!(decoded.info.identifier, "dQw4w9WgXcQ");
        assert_eq!(decoded.info.uri.as_deref(), Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert_eq!(decoded.info.source_name, "youtube");
        assert!(decoded.source_data.is_empty());
    }

    #[test]
    fn round_trips_with_source_data() {
        let info    = sample_info();
        let encoded = encode_track(&info, b"\x00\x03mp3");
        let decoded = decode_track(&encoded).unwrap();
        assert_eq!(decoded.info, info);
        assert_eq!(decoded.source_data, b"\x00\x03mp3");
    }

    #[test]
    fn null_char_uses_two_byte_form() {
        let mut out = Vec::new();
        write_utf(&mut out, "\u{0}");
        assert_eq!(out, vec![0, 2, 0xC0, 0x80]);
    }

    #[test]
    fn rejects_truncated_input() {
        let encoded = encode_track(&sample_info(), &[]);
        let mut raw = STANDARD.decode(encoded).unwrap();
        raw.truncate(raw.len() - 3);
        assert!(decode_track(&STANDARD.encode(raw)).is_err());
    }
}
