use async_trait::async_trait;
use regex::Regex;
use serde_json::Value;
use tlink_audio::MediaInput;
use tlink_protocol::{DecodedTrack, LoadResult, TrackInfo};

use crate::stream::{HlsStream, HttpRequestSpec, HttpStream};
use crate::{OpenedStream, SourceError, SourceManager, Sources, make_track};

pub struct VimeoSource {
    link: Regex,
}

impl Default for VimeoSource {
    fn default() -> Self {
        Self::new()
    }
}

impl VimeoSource {
    pub fn new() -> Self {
        Self { link: Regex::new(r"^https?://(?:www\.|player\.)?vimeo\.com/(?:video/)?(\d+)").expect("static regex") }
    }

    async fn config(&self, sources: &Sources, id: &str) -> Result<Value, SourceError> {
        let response = sources
            .http
            .default_client()
            .get(format!("https://player.vimeo.com/video/{id}/config"))
            .header("Referer", "https://vimeo.com/")
            .send()
            .await?;
        let status = response.status();
        let body   = response.text().await?;

        if status.as_u16() == 404 || status.as_u16() == 403 {
            return Err(SourceError::Unavailable(format!("vimeo video {id} is unavailable")));
        }

        if !status.is_success() {
            return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(300).collect() });
        }

        Ok(serde_json::from_str(&body)?)
    }
}

#[async_trait]
impl SourceManager for VimeoSource {
    fn name(&self) -> &'static str {
        "vimeo"
    }

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        let Some(captures) = self.link.captures(identifier) else {
            return Ok(None);
        };

        let id     = captures[1].to_owned();
        let config = self.config(sources, &id).await?;
        let video  = config.get("video").ok_or_else(|| SourceError::Parse(format!("vimeo config without video: {}", config.to_string().chars().take(200).collect::<String>())))?;

        let info = TrackInfo {
            identifier:  id.clone(),
            is_seekable: true,
            author:      video.pointer("/owner/name").and_then(Value::as_str).unwrap_or("Unknown artist").to_owned(),
            length:      video.get("duration").and_then(Value::as_u64).map(|seconds| seconds * 1000).ok_or_else(|| SourceError::Parse("vimeo video without duration".into()))?,
            is_stream:   false,
            position:    0,
            title:       video.get("title").and_then(Value::as_str).unwrap_or("Vimeo video").to_owned(),
            uri:         Some(format!("https://vimeo.com/{id}")),
            artwork_url: video.pointer("/thumbs/base").and_then(Value::as_str).map(str::to_owned),
            isrc:        None,
            source_name: "vimeo".into(),
        };

        Ok(Some(LoadResult::Track(make_track(info, &[]))))
    }

    async fn open(&self, sources: &Sources, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError> {
        let config = self.config(sources, &track.info.identifier).await?;

        if let Some(progressive) = config.pointer("/request/files/progressive").and_then(Value::as_array).and_then(|files| files.iter().min_by_key(|file| file.get("width").and_then(Value::as_u64).unwrap_or(u64::MAX)))
            && let Some(url) = progressive.get("url").and_then(Value::as_str)
        {
            let (stream, _) = HttpStream::open(sources.http.default_client(), HttpRequestSpec::new(url), 0).await?;
            return Ok(OpenedStream { input: MediaInput { source: Box::new(stream), extension: Some("mp4".into()), mime: None }, starts_at_ms: 0 });
        }

        let hls = config.pointer("/request/files/hls").ok_or_else(|| SourceError::Unavailable("vimeo video has no stream".into()))?;
        let cdn = hls.get("default_cdn").and_then(Value::as_str).ok_or_else(|| SourceError::Parse("vimeo hls without default cdn".into()))?;
        let url = hls.pointer(&format!("/cdns/{cdn}/url")).and_then(Value::as_str).ok_or_else(|| SourceError::Parse("vimeo hls without url".into()))?;

        let (stream, starts_at_ms) = HlsStream::open(sources.http.default_client(), url.to_owned(), start_ms).await?;
        Ok(OpenedStream { input: MediaInput { source: Box::new(stream), extension: Some("mp4".into()), mime: None }, starts_at_ms })
    }
}
