use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom};
use std::time::{Duration, Instant};

use symphonia::core::io::MediaSource;
use tokio::runtime::Handle;
use url::Url;

use crate::{HttpClients, SourceError};

#[derive(Debug, Clone)]
pub struct Segment {
    pub uri:         String,
    pub duration_ms: u64,
    pub sequence:    u64,
}

#[derive(Debug, Clone, Default)]
pub struct MediaPlaylist {
    pub segments:        Vec<Segment>,
    pub target_duration: u64,
    pub ended:           bool,
    pub init_segment:    Option<String>,
}

pub fn parse_media_playlist(base: &str, body: &str) -> Result<MediaPlaylist, SourceError> {
    let base         = Url::parse(base)?;
    let mut playlist = MediaPlaylist::default();
    let mut sequence = 0u64;
    let mut duration = 0u64;

    for line in body.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            sequence = value.parse().map_err(|_| SourceError::Parse(format!("bad media sequence {value}")))?;
        } else if let Some(value) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            playlist.target_duration = value.parse().map_err(|_| SourceError::Parse(format!("bad target duration {value}")))?;
        } else if let Some(value) = line.strip_prefix("#EXTINF:") {
            let seconds: f64 = value.split(',').next().unwrap_or(value).parse().map_err(|_| SourceError::Parse(format!("bad extinf {value}")))?;
            duration         = (seconds * 1000.0) as u64;
        } else if line == "#EXT-X-ENDLIST" {
            playlist.ended = true;
        } else if let Some(value) = line.strip_prefix("#EXT-X-MAP:") {
            playlist.init_segment = attribute(value, "URI").map(|uri| base.join(&uri).map(String::from)).transpose()?;
        } else if let Some(value) = line.strip_prefix("#EXT-X-KEY:") {
            if let Some(method) = attribute(value, "METHOD")
                && method != "NONE"
            {
                return Err(SourceError::Unavailable(format!("hls stream is encrypted ({method})")));
            }
        } else if !line.starts_with('#') {
            playlist.segments.push(Segment { uri: base.join(line)?.to_string(), duration_ms: duration, sequence });
            sequence += 1;
            duration  = 0;
        }
    }

    Ok(playlist)
}

pub fn select_variant(base: &str, body: &str, prefer_audio_only: bool) -> Result<Option<String>, SourceError> {
    let base         = Url::parse(base)?;
    let mut variants = Vec::new();
    let mut pending  = None;

    if prefer_audio_only
        && let Some(audio) = body
            .lines()
            .filter_map(|line| line.trim().strip_prefix("#EXT-X-MEDIA:"))
            .filter(|attributes| attributes.contains("TYPE=AUDIO"))
            .find_map(|attributes| attribute(attributes, "URI"))
    {
        return Ok(Some(base.join(&audio)?.to_string()));
    }

    for line in body.lines().map(str::trim) {
        if let Some(attributes) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending = Some(attributes.to_owned());
        } else if !line.is_empty() && !line.starts_with('#') && let Some(attributes) = pending.take() {
            variants.push((attributes, base.join(line)?.to_string()));
        }
    }

    if variants.is_empty() {
        return Ok(None);
    }

    if prefer_audio_only && let Some((_, uri)) = variants.iter().find(|(attributes, _)| attributes.contains("audio_only") || !attributes.contains("RESOLUTION")) {
        return Ok(Some(uri.clone()));
    }

    let bandwidth = |attributes: &str| attribute(attributes, "BANDWIDTH").and_then(|value| value.parse::<u64>().ok()).unwrap_or(u64::MAX);
    variants.sort_by_key(|(attributes, _)| bandwidth(attributes));
    Ok(variants.into_iter().next().map(|(_, uri)| uri))
}

fn attribute(attributes: &str, key: &str) -> Option<String> {
    let start = attributes.find(&format!("{key}="))? + key.len() + 1;
    let rest  = &attributes[start..];

    if let Some(quoted) = rest.strip_prefix('"') {
        return quoted.split('"').next().map(str::to_owned);
    }

    rest.split(',').next().map(str::to_owned)
}

pub struct HlsStream {
    runtime:       Handle,
    http:          HttpClients,
    playlist_url:  String,
    queue:         VecDeque<Segment>,
    last_sequence: Option<u64>,
    live:          bool,
    target:        Duration,
    last_refresh:  Instant,
    buffer:        Vec<u8>,
    read:          usize,
    demuxer:       Option<TsDemuxer>,
    pending_init:  Option<String>,
    position:      u64,
}

impl HlsStream {
    pub async fn open(http: HttpClients, playlist_url: String, start_ms: u64) -> Result<(Self, u64), SourceError> {
        let playlist     = fetch_playlist(&http, &playlist_url).await?;
        let mut skipped  = 0u64;
        let mut segments = playlist.segments.clone();

        if playlist.ended {
            while let Some(first) = segments.first() {
                if skipped + first.duration_ms > start_ms {
                    break;
                }

                skipped += first.duration_ms;
                segments.remove(0);
            }
        } else if segments.len() > 3 {
            segments.drain(..segments.len() - 3);
        }

        let last_sequence = segments.last().map(|segment| segment.sequence);

        let stream = Self {
            runtime:      Handle::current(),
            http,
            playlist_url,
            queue:        segments.into(),
            last_sequence,
            live:         !playlist.ended,
            target:       Duration::from_secs(playlist.target_duration.max(1)),
            last_refresh: Instant::now(),
            buffer:       Vec::new(),
            read:         0,
            demuxer:      None,
            pending_init: playlist.init_segment,
            position:     0,
        };

        Ok((stream, skipped))
    }

    fn refill(&mut self) -> io::Result<bool> {
        if let Some(init) = self.pending_init.take() {
            let bytes   = self.runtime.block_on(fetch_bytes(&self.http, &init)).map_err(io::Error::other)?;
            self.buffer = bytes;
            self.read   = 0;
            return Ok(true);
        }

        loop {
            if let Some(segment) = self.queue.pop_front() {
                let bytes = self.runtime.block_on(fetch_bytes(&self.http, &segment.uri)).map_err(io::Error::other)?;
                self.read = 0;

                if bytes.first() == Some(&0x47) {
                    let demuxer = self.demuxer.get_or_insert_with(TsDemuxer::default);
                    self.buffer.clear();
                    demuxer.push(&bytes, &mut self.buffer);
                } else {
                    self.buffer = bytes;
                }

                return Ok(true);
            }

            if !self.live {
                return Ok(false);
            }

            let wait = self.target.saturating_sub(self.last_refresh.elapsed()).min(Duration::from_secs(2));
            std::thread::sleep(wait);
            self.last_refresh = Instant::now();

            let playlist = self.runtime.block_on(fetch_playlist(&self.http, &self.playlist_url)).map_err(io::Error::other)?;
            let last     = self.last_sequence;

            for segment in playlist.segments {
                if last.is_none_or(|last| segment.sequence > last) {
                    self.last_sequence = Some(segment.sequence);
                    self.queue.push_back(segment);
                }
            }

            if playlist.ended && self.queue.is_empty() {
                return Ok(false);
            }
        }
    }
}

async fn fetch_playlist(http: &HttpClients, url: &str) -> Result<MediaPlaylist, SourceError> {
    let body = fetch_text(http, url).await?;

    if let Some(variant) = select_variant(url, &body, true)? {
        let body = fetch_text(http, &variant).await?;
        return parse_media_playlist(&variant, &body);
    }

    parse_media_playlist(url, &body)
}

async fn fetch_text(http: &HttpClients, url: &str) -> Result<String, SourceError> {
    let response = http.send(false, |client| client.get(url).send()).await?;
    let status   = response.status();
    let body     = response.text().await?;

    if !status.is_success() {
        return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(300).collect() });
    }

    Ok(body)
}

async fn fetch_bytes(http: &HttpClients, url: &str) -> Result<Vec<u8>, SourceError> {
    let response = http.send(false, |client| client.get(url).send()).await?;
    let status   = response.status();

    if !status.is_success() {
        return Err(SourceError::Http { status: status.as_u16(), body: String::new() });
    }

    Ok(response.bytes().await?.to_vec())
}

impl Read for HlsStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.read >= self.buffer.len() {
            if !self.refill()? {
                return Ok(0);
            }
        }

        let count = (self.buffer.len() - self.read).min(out.len());
        out[..count].copy_from_slice(&self.buffer[self.read..self.read + count]);
        self.read     += count;
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for HlsStream {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        match target {
            SeekFrom::Current(0) => Ok(self.position),
            SeekFrom::Start(offset) if offset == self.position => Ok(self.position),
            _ => Err(io::Error::new(io::ErrorKind::Unsupported, "hls streams are not byte seekable")),
        }
    }
}

impl MediaSource for HlsStream {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

#[derive(Default)]
pub struct TsDemuxer {
    pmt_pid:   Option<u16>,
    audio_pid: Option<u16>,
}

impl TsDemuxer {
    pub fn push(&mut self, data: &[u8], output: &mut Vec<u8>) {
        for packet in data.as_chunks::<188>().0 {
            if packet[0] != 0x47 {
                continue;
            }

            let unit_start = packet[1] & 0x40 != 0;
            let pid        = (u16::from(packet[1] & 0x1F) << 8) | u16::from(packet[2]);
            let adaptation = (packet[3] >> 4) & 0x03;
            let mut offset = 4usize;

            if adaptation == 2 || adaptation == 0 {
                continue;
            }

            if adaptation == 3 {
                offset += 1 + packet[4] as usize;
            }

            if offset >= 188 {
                continue;
            }

            let payload = &packet[offset..];

            if pid == 0 && unit_start {
                self.parse_pat(payload);
            } else if Some(pid) == self.pmt_pid && unit_start {
                self.parse_pmt(payload);
            } else if Some(pid) == self.audio_pid {
                if unit_start {
                    if payload.len() < 9 || payload[0..3] != [0, 0, 1] {
                        continue;
                    }

                    let header = 9 + payload[8] as usize;

                    if header < payload.len() {
                        output.extend_from_slice(&payload[header..]);
                    }
                } else {
                    output.extend_from_slice(payload);
                }
            }
        }
    }

    fn parse_pat(&mut self, payload: &[u8]) {
        let pointer = payload[0] as usize;
        let table   = &payload[1 + pointer..];

        if table.len() < 12 {
            return;
        }

        self.pmt_pid = Some((u16::from(table[10] & 0x1F) << 8) | u16::from(table[11]));
    }

    fn parse_pmt(&mut self, payload: &[u8]) {
        let pointer = payload[0] as usize;
        let table   = &payload[1 + pointer..];

        if table.len() < 12 {
            return;
        }

        let section_length = ((usize::from(table[1] & 0x0F)) << 8) | usize::from(table[2]);
        let info_length    = ((usize::from(table[10] & 0x0F)) << 8) | usize::from(table[11]);
        let end            = (3 + section_length).saturating_sub(4).min(table.len());
        let mut index      = 12 + info_length;

        while index + 5 <= end {
            let stream_type = table[index];
            let pid         = (u16::from(table[index + 1] & 0x1F) << 8) | u16::from(table[index + 2]);
            let es_length   = ((usize::from(table[index + 3] & 0x0F)) << 8) | usize::from(table[index + 4]);

            if matches!(stream_type, 0x0F | 0x03 | 0x04) {
                self.audio_pid = Some(pid);
                return;
            }

            index += 5 + es_length;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_vod_playlist() {
        let body     = "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXT-X-MEDIA-SEQUENCE:5\n#EXTINF:9.5,\nseg5.ts\n#EXTINF:4.0,\nhttps://cdn.example/seg6.ts\n#EXT-X-ENDLIST\n";
        let playlist = parse_media_playlist("https://host/path/list.m3u8", body).unwrap();
        assert!(playlist.ended);
        assert_eq!(playlist.segments.len(), 2);
        assert_eq!(playlist.segments[0].uri, "https://host/path/seg5.ts");
        assert_eq!(playlist.segments[0].duration_ms, 9_500);
        assert_eq!(playlist.segments[1].sequence, 6);
    }

    #[test]
    fn picks_audio_only_variant() {
        let body = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080\n1080p.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=160000,VIDEO=\"audio_only\"\naudio.m3u8\n";
        assert_eq!(select_variant("https://h/m.m3u8", body, true).unwrap().as_deref(), Some("https://h/audio.m3u8"));
    }
}
