use async_trait::async_trait;
use tlink_audio::MediaInput;
use tlink_protocol::{DecodedTrack, LoadResult, TrackInfo};

use super::{extension_of, file_name_of, probe_duration, read_source_utf, source_data_utf};
use crate::stream::{HttpRequestSpec, HttpStream};
use crate::{OpenedStream, SourceError, SourceManager, Sources, make_track};

pub struct HttpSource;

#[async_trait]
impl SourceManager for HttpSource {
    fn name(&self) -> &'static str {
        "http"
    }

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        if !(identifier.starts_with("https://") || identifier.starts_with("http://")) {
            return Ok(None);
        }

        let client             = sources.http.default_client();
        let (stream, probe)    = HttpStream::open(client, HttpRequestSpec::new(identifier), 0).await?;
        let mime               = probe.content_type.clone();

        if mime.as_deref().is_some_and(|mime| mime.starts_with("text/html")) {
            return Ok(Some(LoadResult::Empty(None)));
        }

        let extension = extension_of(identifier);
        let hint      = extension.clone().or_else(|| mime.clone()).unwrap_or_else(|| "unknown".into());
        let is_stream = probe.length.is_none();

        let duration = if is_stream {
            None
        } else {
            probe_duration(MediaInput { source: Box::new(stream), extension: extension.clone(), mime: mime.clone() }).await?
        };

        let info = TrackInfo {
            identifier:  identifier.to_owned(),
            is_seekable: !is_stream && duration.is_some(),
            author:      "Unknown artist".into(),
            length:      duration.unwrap_or(i64::MAX as u64),
            is_stream:   is_stream || duration.is_none(),
            position:    0,
            title:       probe.icy_name.unwrap_or_else(|| file_name_of(identifier)),
            uri:         Some(identifier.to_owned()),
            artwork_url: None,
            isrc:        None,
            source_name: "http".into(),
        };

        Ok(Some(LoadResult::Track(make_track(info, &source_data_utf(&hint)))))
    }

    async fn open(&self, sources: &Sources, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError> {
        let _               = start_ms;
        let url             = track.info.uri.clone().unwrap_or_else(|| track.info.identifier.clone());
        let (stream, probe) = HttpStream::open(sources.http.default_client(), HttpRequestSpec::new(&url), 0).await?;
        let hint            = read_source_utf(&track.source_data).filter(|hint| !hint.contains('/') && hint != "unknown");

        Ok(OpenedStream {
            input: MediaInput {
                source:    Box::new(stream),
                extension: extension_of(&url).or(hint),
                mime:      probe.content_type,
            },
            starts_at_ms: 0,
        })
    }
}
