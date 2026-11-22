use serde_json::{Value, json};
use tlink_protocol::{DecodedTrack, JsonObject, LoadResult, Reader, Track, TrackInfo, decode_track, write_utf};

use crate::{OpenedStream, SourceError, Sources, make_track};

#[derive(Debug, Clone, Default)]
pub struct MirrorExtras {
    pub album_name:         Option<String>,
    pub album_url:          Option<String>,
    pub artist_url:         Option<String>,
    pub artist_artwork_url: Option<String>,
    pub preview_url:        Option<String>,
    pub is_preview:         bool,
}

impl MirrorExtras {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();

        for field in [&self.album_name, &self.album_url, &self.artist_url, &self.artist_artwork_url, &self.preview_url] {
            match field {
                Some(value) => {
                    out.push(1);
                    write_utf(&mut out, value);
                }
                None => out.push(0),
            }
        }

        out.push(u8::from(self.is_preview));
        out
    }

    pub fn decode(data: &[u8]) -> Self {
        let mut reader = Reader { bytes: data, pos: 0 };
        let mut fields = Vec::with_capacity(5);

        for _ in 0..5 {
            match reader.nullable_utf() {
                Ok(value) => fields.push(value),
                Err(_) => return Self::default(),
            }
        }

        let is_preview = reader.u8().map(|flag| flag != 0).unwrap_or(false);
        let mut fields = fields.into_iter();

        Self {
            album_name:         fields.next().flatten(),
            album_url:          fields.next().flatten(),
            artist_url:         fields.next().flatten(),
            artist_artwork_url: fields.next().flatten(),
            preview_url:        fields.next().flatten(),
            is_preview,
        }
    }

    pub fn plugin_info(&self) -> JsonObject {
        let value = json!({
            "albumName": self.album_name,
            "albumUrl": self.album_url,
            "artistUrl": self.artist_url,
            "artistArtworkUrl": self.artist_artwork_url,
            "previewUrl": self.preview_url,
            "isPreview": self.is_preview,
        });

        match value {
            Value::Object(map) => map,
            _ => unreachable!("json! object literal"),
        }
    }
}

pub fn mirror_track(info: TrackInfo, extras: &MirrorExtras) -> Track {
    let mut track     = make_track(info, &extras.encode());
    track.plugin_info = extras.plugin_info();
    track
}

pub async fn open_mirrored(sources: &Sources, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError> {
    let query = format!("{} {}", track.info.title, track.info.author);

    for provider in &sources.mirror_providers {
        if provider.contains("%ISRC%") && track.info.isrc.is_none() {
            continue;
        }

        let identifier = provider
            .replace("%ISRC%", track.info.isrc.as_deref().unwrap_or_default())
            .replace("%QUERY%", &query);

        let candidate = match sources.load(&identifier).await {
            LoadResult::Track(found) => Some(found),
            LoadResult::Search(found) => found.into_iter().next(),
            LoadResult::Playlist(found) => found.tracks.into_iter().next(),
            LoadResult::Empty(_) | LoadResult::Error(_) => None,
        };

        let Some(candidate) = candidate else {
            continue;
        };

        if candidate.info.source_name == track.info.source_name {
            continue;
        }

        let decoded = decode_track(&candidate.encoded).map_err(|error| SourceError::Parse(error.to_string()))?;
        return Box::pin(sources.open(&decoded, start_ms)).await;
    }

    Err(SourceError::Unavailable(format!("no mirror found for {query}")))
}
