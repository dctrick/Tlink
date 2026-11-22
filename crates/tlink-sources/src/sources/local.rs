use std::path::Path;

use async_trait::async_trait;
use tlink_audio::MediaInput;
use tlink_protocol::{DecodedTrack, LoadResult, TrackInfo};

use super::{extension_of, file_name_of, probe_duration, source_data_utf};
use crate::{OpenedStream, SourceError, SourceManager, Sources, make_track};

pub struct LocalSource;

fn open_file(path: &str) -> Result<MediaInput, SourceError> {
    let file = std::fs::File::open(path)?;
    Ok(MediaInput { source: Box::new(file), extension: extension_of(path), mime: None })
}

#[async_trait]
impl SourceManager for LocalSource {
    fn name(&self) -> &'static str {
        "local"
    }

    async fn load(&self, _sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        let path = identifier.strip_prefix("file://").unwrap_or(identifier);

        if identifier.contains("://") && !identifier.starts_with("file://") || !Path::new(path).is_file() {
            return Ok(None);
        }

        let duration = probe_duration(open_file(path)?).await?;
        let hint     = extension_of(path).unwrap_or_else(|| "unknown".into());

        let info = TrackInfo {
            identifier:  path.to_owned(),
            is_seekable: duration.is_some(),
            author:      "Unknown artist".into(),
            length:      duration.unwrap_or(i64::MAX as u64),
            is_stream:   duration.is_none(),
            position:    0,
            title:       file_name_of(path),
            uri:         Some(path.to_owned()),
            artwork_url: None,
            isrc:        None,
            source_name: "local".into(),
        };

        Ok(Some(LoadResult::Track(make_track(info, &source_data_utf(&hint)))))
    }

    async fn open(&self, _sources: &Sources, track: &DecodedTrack, _start_ms: u64) -> Result<OpenedStream, SourceError> {
        Ok(OpenedStream { input: open_file(&track.info.identifier)?, starts_at_ms: 0 })
    }
}
