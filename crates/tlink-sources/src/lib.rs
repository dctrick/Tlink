mod client;
pub mod lyrics;
mod routeplanner;
pub mod sources;
pub mod sponsorblock;
pub mod stream;

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Map;
use thiserror::Error;
use tlink_audio::MediaInput;
use tlink_protocol::{DecodedTrack, Exception, JsonObject, LoadResult, Severity, Track, TrackInfo, encode_track};
use tracing::warn;

pub use client::{HttpClients, HttpSettings};
pub use routeplanner::{IpBlock, RoutePlanner, RoutePlannerConfig, Strategy};

#[derive(Debug, Error)]
pub enum SourceError {
    #[error("request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("http {status}: {body}")]
    Http { status: u16, body: String },
    #[error("invalid url: {0}")]
    Url(#[from] url::ParseError),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("parse: {0}")]
    Parse(String),
    #[error("{0}")]
    Unavailable(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("audio: {0}")]
    Audio(#[from] tlink_audio::AudioError),
    #[error("no source manager can play tracks from {0}")]
    NoManager(String),
}

impl SourceError {
    pub fn severity(&self) -> Severity {
        match self {
            Self::Unavailable(_) | Self::Http { status: 400..=499, .. } => Severity::Common,
            Self::Request(_) | Self::Http { .. } | Self::Io(_) => Severity::Suspicious,
            _ => Severity::Fault,
        }
    }

    pub fn to_exception(&self) -> Exception {
        Exception::new(self.severity(), self.to_string())
    }
}

pub struct OpenedStream {
    pub input:        MediaInput,
    pub starts_at_ms: u64,
}

#[async_trait]
pub trait SourceManager: Send + Sync {
    fn name(&self) -> &'static str;

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError>;

    async fn open(&self, sources: &Sources, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError>;

    fn plugin_info(&self, _track: &DecodedTrack) -> JsonObject {
        JsonObject::new()
    }
}

pub struct Sources {
    managers:            Vec<Arc<dyn SourceManager>>,
    pub http:            HttpClients,
    pub mirror_providers: Vec<String>,
}

impl Sources {
    pub fn new(http: HttpClients, mirror_providers: Vec<String>) -> Self {
        Self { managers: Vec::new(), http, mirror_providers }
    }

    pub fn register(&mut self, manager: Arc<dyn SourceManager>) {
        self.managers.push(manager);
    }

    pub fn names(&self) -> Vec<String> {
        self.managers.iter().map(|manager| manager.name().to_owned()).collect()
    }

    pub fn has(&self, name: &str) -> bool {
        self.managers.iter().any(|manager| manager.name() == name)
    }

    pub async fn load(&self, identifier: &str) -> LoadResult {
        for manager in &self.managers {
            match manager.load(self, identifier).await {
                Ok(Some(result)) => return result,
                Ok(None) => continue,
                Err(error) => {
                    warn!(source = manager.name(), identifier, %error, "load failed");
                    return LoadResult::Error(error.to_exception());
                }
            }
        }

        LoadResult::Empty(None)
    }

    pub async fn open(&self, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError> {
        let manager = self
            .managers
            .iter()
            .find(|manager| manager.name() == track.info.source_name)
            .ok_or_else(|| SourceError::NoManager(track.info.source_name.clone()))?;

        manager.open(self, track, start_ms).await
    }

    pub fn track_from_decoded(&self, encoded: String, decoded: &DecodedTrack, user_data: JsonObject) -> Track {
        let plugin_info = self
            .managers
            .iter()
            .find(|manager| manager.name() == decoded.info.source_name)
            .map(|manager| manager.plugin_info(decoded))
            .unwrap_or_default();

        Track { encoded, info: decoded.info.clone(), plugin_info, user_data }
    }
}

pub fn make_track(info: TrackInfo, source_data: &[u8]) -> Track {
    Track {
        encoded:     encode_track(&info, source_data),
        info,
        plugin_info: Map::new(),
        user_data:   Map::new(),
    }
}

pub fn strip_prefix<'a>(identifier: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    prefixes.iter().find_map(|prefix| identifier.strip_prefix(prefix)).map(str::trim)
}
