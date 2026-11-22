use async_trait::async_trait;
use reqwest::header::HeaderValue;
use tlink_audio::MediaInput;
use tlink_protocol::{DecodedTrack, LoadResult, TrackInfo};
use url::Url;

use super::{extension_of, file_name_of, probe_duration, read_source_utf, source_data_utf};
use crate::stream::{HlsStream, HttpRequestSpec, HttpStream, parse_media_playlist, select_variant};
use crate::{OpenedStream, SourceError, SourceManager, Sources, make_track};

pub struct HttpSource;

fn is_hls_mime(mime: Option<&str>) -> bool {
    let Some(mime) = mime else {
        return false;
    };

    let base = mime.split(';').next().unwrap_or(mime).trim().to_ascii_lowercase();
    matches!(base.as_str(), "application/vnd.apple.mpegurl" | "application/x-mpegurl")
}

fn is_playlist_mime(mime: Option<&str>) -> bool {
    let Some(mime) = mime else {
        return false;
    };

    let base = mime.split(';').next().unwrap_or(mime).trim().to_ascii_lowercase();
    matches!(base.as_str(), "audio/x-scpls" | "application/pls+xml" | "audio/x-mpegurl" | "audio/mpegurl")
}

fn first_playlist_url(base: &str, body: &str) -> Result<Option<String>, SourceError> {
    let base = Url::parse(base)?;

    for line in body.lines().map(str::trim) {
        if line.len() >= 6 && line[..6].eq_ignore_ascii_case("file1=") {
            let target = line[6..].trim();

            if !target.is_empty() {
                return Ok(Some(base.join(target)?.to_string()));
            }
        }
    }

    for line in body.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') || line.contains('=') {
            continue;
        }

        return Ok(Some(base.join(line)?.to_string()));
    }

    Ok(None)
}

async fn fetch_text(sources: &Sources, url: &str) -> Result<String, SourceError> {
    let response = sources.http.send(false, |client| client.get(url).send()).await?;
    let status   = response.status();
    let body     = response.text().await?;

    if !status.is_success() {
        return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(300).collect() });
    }

    Ok(body)
}

async fn load_hls(sources: &Sources, identifier: &str, title: Option<String>, author: Option<String>) -> Result<LoadResult, SourceError> {
    let body = fetch_text(sources, identifier).await?;

    let (playlist_url, playlist_body) = match select_variant(identifier, &body, true)? {
        Some(variant) => {
            let variant_body = fetch_text(sources, &variant).await?;
            (variant, variant_body)
        }
        None => (identifier.to_owned(), body),
    };

    let playlist  = parse_media_playlist(&playlist_url, &playlist_body)?;
    let is_stream = !playlist.ended;
    let duration  = playlist.segments.iter().map(|segment| segment.duration_ms).sum::<u64>();

    let length = if !is_stream && duration > 0 {
        duration
    } else {
        i64::MAX as u64
    };

    let info = TrackInfo {
        identifier:  identifier.to_owned(),
        is_seekable: !is_stream,
        author:      author.filter(|author| !author.is_empty()).unwrap_or_else(|| "Unknown artist".into()),
        length,
        is_stream,
        position:    0,
        title:       title.filter(|title| !title.is_empty()).unwrap_or_else(|| file_name_of(identifier)),
        uri:         Some(identifier.to_owned()),
        artwork_url: None,
        isrc:        None,
        source_name: "http".into(),
    };

    Ok(LoadResult::Track(make_track(info, &source_data_utf("hls"))))
}

async fn load_direct(sources: &Sources, identifier: &str, allow_playlist: bool) -> Result<LoadResult, SourceError> {
    let extension = extension_of(identifier);

    if extension.as_deref() == Some("m3u8") {
        return load_hls(sources, identifier, None, None).await;
    }

    if allow_playlist && matches!(extension.as_deref(), Some("pls" | "m3u")) {
        let body = fetch_text(sources, identifier).await?;

        if body.contains("#EXT-X-") {
            return load_hls(sources, identifier, None, None).await;
        }

        let Some(target) = first_playlist_url(identifier, &body)? else {
            return Ok(LoadResult::Empty(None));
        };

        return Box::pin(load_direct(sources, &target, false)).await;
    }

    let mut spec = HttpRequestSpec::new(identifier);
    spec.headers.insert("Icy-MetaData", HeaderValue::from_static("1"));

    let (stream, probe) = HttpStream::open(sources.http.clone(), spec, 0).await?;
    let mime            = probe.content_type.clone();

    if is_hls_mime(mime.as_deref()) {
        drop(stream);
        return load_hls(sources, identifier, probe.icy_name, probe.icy_description).await;
    }

    if allow_playlist && is_playlist_mime(mime.as_deref()) {
        drop(stream);
        let body = fetch_text(sources, identifier).await?;

        let Some(target) = first_playlist_url(identifier, &body)? else {
            return Ok(LoadResult::Empty(None));
        };

        return Box::pin(load_direct(sources, &target, false)).await;
    }

    if mime.as_deref().is_some_and(|mime| mime.starts_with("text/html")) {
        return Ok(LoadResult::Empty(None));
    }

    let hint      = extension.clone().or_else(|| mime.clone()).unwrap_or_else(|| "unknown".into());
    let is_stream = probe.length.is_none();

    let duration = if is_stream {
        None
    } else {
        probe_duration(MediaInput { source: Box::new(stream), extension: extension.clone(), mime: mime.clone() }).await?
    };

    let title  = probe.icy_name.filter(|name| !name.is_empty()).unwrap_or_else(|| file_name_of(identifier));
    let author = probe.icy_description.filter(|description| !description.is_empty()).unwrap_or_else(|| "Unknown artist".into());

    let info = TrackInfo {
        identifier:  identifier.to_owned(),
        is_seekable: !is_stream && duration.is_some(),
        author,
        length:      duration.unwrap_or(i64::MAX as u64),
        is_stream:   is_stream || duration.is_none(),
        position:    0,
        title,
        uri:         Some(identifier.to_owned()),
        artwork_url: None,
        isrc:        None,
        source_name: "http".into(),
    };

    Ok(LoadResult::Track(make_track(info, &source_data_utf(&hint))))
}

#[async_trait]
impl SourceManager for HttpSource {
    fn name(&self) -> &'static str {
        "http"
    }

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        if !(identifier.starts_with("https://") || identifier.starts_with("http://")) {
            return Ok(None);
        }

        load_direct(sources, identifier, true).await.map(Some)
    }

    async fn open(&self, sources: &Sources, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError> {
        let url  = track.info.uri.clone().unwrap_or_else(|| track.info.identifier.clone());
        let hint = read_source_utf(&track.source_data);

        if hint.as_deref() == Some("hls") {
            let (stream, starts_at_ms) = HlsStream::open(sources.http.clone(), url, start_ms).await?;

            return Ok(OpenedStream {
                input: MediaInput { source: Box::new(stream), extension: Some("aac".into()), mime: None },
                starts_at_ms,
            });
        }

        let (stream, probe) = HttpStream::open(sources.http.clone(), HttpRequestSpec::new(&url), 0).await?;
        let extension       = extension_of(&url).or_else(|| hint.filter(|hint| !hint.contains('/') && hint != "unknown"));

        Ok(OpenedStream {
            input: MediaInput {
                source:    Box::new(stream),
                extension,
                mime:      probe.content_type,
            },
            starts_at_ms: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pls_first_file() {
        let pls = "[playlist]\nNumberOfEntries=2\nFile1=https://stream.example.com/live.mp3\nTitle1=Radio\nFile2=https://backup.example.com/live.mp3\n";
        assert_eq!(first_playlist_url("https://radio.example.com/listen.pls", pls).unwrap().as_deref(), Some("https://stream.example.com/live.mp3"));
    }

    #[test]
    fn parses_m3u_first_non_comment() {
        let m3u = "#EXTM3U\n#EXTINF:-1,Station\nstreams/main.aac\n";
        assert_eq!(first_playlist_url("https://radio.example.com/listen.m3u", m3u).unwrap().as_deref(), Some("https://radio.example.com/streams/main.aac"));
    }
}
