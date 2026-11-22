mod client;
pub mod lyrics;
mod routeplanner;
pub mod sources;
pub mod sponsorblock;
pub mod stream;

use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::Map;
use thiserror::Error;
use tlink_audio::MediaInput;
use tlink_protocol::{DecodedTrack, Exception, JsonObject, LoadResult, Playlist, Severity, Track, TrackInfo, encode_track};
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

#[derive(Debug, Clone, Copy, Default)]
pub struct SearchTypes {
    pub track:    bool,
    pub album:    bool,
    pub artist:   bool,
    pub playlist: bool,
    pub text:     bool,
}

impl SearchTypes {
    pub fn parse(raw: Option<&str>) -> Self {
        let Some(raw) = raw.filter(|raw| !raw.trim().is_empty()) else {
            return Self { track: true, album: true, artist: true, playlist: true, text: true };
        };

        let mut types = Self::default();

        for part in raw.split(',').map(|part| part.trim().to_ascii_lowercase()) {
            match part.as_str() {
                "track" => types.track = true,
                "album" => types.album = true,
                "artist" => types.artist = true,
                "playlist" => types.playlist = true,
                "text" => types.text = true,
                _ => {}
            }
        }

        types
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchText {
    pub text:   String,
    pub plugin: JsonObject,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SearchResult {
    pub tracks:    Vec<Track>,
    pub albums:    Vec<Playlist>,
    pub artists:   Vec<Playlist>,
    pub playlists: Vec<Playlist>,
    pub texts:     Vec<SearchText>,
    pub plugin:    JsonObject,
}

impl SearchResult {
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
            && self.albums.is_empty()
            && self.artists.is_empty()
            && self.playlists.is_empty()
            && self.texts.is_empty()
    }
}

#[async_trait]
pub trait SourceManager: Send + Sync {
    fn name(&self) -> &'static str;

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError>;

    async fn open(&self, sources: &Sources, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError>;

    async fn search(&self, _sources: &Sources, _query: &str, _types: SearchTypes) -> Result<Option<SearchResult>, SourceError> {
        Ok(None)
    }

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

    pub async fn search(&self, query: &str, types: SearchTypes) -> Result<Option<SearchResult>, SourceError> {
        for manager in &self.managers {
            if let Some(result) = manager.search(self, query, types).await? {
                return Ok(Some(result));
            }
        }

        if !types.track {
            return Ok(None);
        }

        let tracks = match self.load(query).await {
            LoadResult::Search(tracks) => tracks,
            LoadResult::Track(track) => vec![track],
            LoadResult::Playlist(playlist) => playlist.tracks,
            LoadResult::Empty(_) => Vec::new(),
            LoadResult::Error(exception) => return Err(SourceError::Unavailable(exception.message.unwrap_or_else(|| "search failed".into()))),
        };

        if tracks.is_empty() {
            return Ok(None);
        }

        Ok(Some(SearchResult { tracks, ..SearchResult::default() }))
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
