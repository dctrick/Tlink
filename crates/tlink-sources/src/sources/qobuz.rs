use async_trait::async_trait;
use regex::Regex;
use serde_json::{Map, Value};
use tlink_protocol::{DecodedTrack, JsonObject, LoadResult, Playlist, PlaylistInfo, Track, TrackInfo};

use super::deezer::urlencode;
use super::mirror::{MirrorExtras, mirror_track, open_mirrored};
use crate::{OpenedStream, SourceError, SourceManager, Sources, strip_prefix};

const API: &str = "https://www.qobuz.com/api.json/0.2";

pub struct QobuzSource {
    app_id:     String,
    user_token: String,
    link:       Regex,
}

impl QobuzSource {
    pub fn new(app_id: String, user_token: String) -> Self {
        Self {
            app_id,
            user_token,
            link: Regex::new(r"^https?://(?:open|play)\.qobuz\.com/(track|album|playlist|artist)/([A-Za-z0-9_-]+)").expect("static regex"),
        }
    }

    async fn get(&self, sources: &Sources, path: &str, is_search: bool) -> Result<Value, SourceError> {
        let url      = format!("{API}{path}");
        let response = sources
            .http
            .send(is_search, |client| client.get(&url).header("X-App-Id", &self.app_id).header("X-User-Auth-Token", &self.user_token).send())
            .await?;

        let status = response.status();
        let body   = response.text().await?;

        if status.as_u16() == 404 {
            return Err(SourceError::Unavailable("qobuz item not found".into()));
        }

        if !status.is_success() {
            return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(300).collect() });
        }

        Ok(serde_json::from_str(&body)?)
    }
}

fn qobuz_track(item: &Value, album: Option<&Value>) -> Option<Track> {
    let id       = item.get("id")?.as_u64()?.to_string();
    let title    = item.get("title")?.as_str()?.to_owned();
    let duration = item.get("duration")?.as_u64()? * 1_000;
    let album    = item.get("album").or(album);
    let author   = item
        .pointer("/performer/name")
        .or_else(|| album.and_then(|album| album.pointer("/artist/name")))
        .and_then(Value::as_str)
        .unwrap_or("Unknown artist")
        .to_owned();

    let artwork = album.and_then(|album| album.pointer("/image/large")).and_then(Value::as_str).map(str::to_owned);

    let info = TrackInfo {
        identifier:  id.clone(),
        is_seekable: true,
        author,
        length:      duration,
        is_stream:   false,
        position:    0,
        title,
        uri:         Some(format!("https://open.qobuz.com/track/{id}")),
        artwork_url: artwork,
        isrc:        item.get("isrc").and_then(Value::as_str).map(str::to_owned),
        source_name: "qobuz".into(),
    };

    let extras = MirrorExtras {
        album_name:         album.and_then(|album| album.get("title")).and_then(Value::as_str).map(str::to_owned),
        album_url:          album.and_then(|album| album.get("id")).and_then(Value::as_str).map(|id| format!("https://open.qobuz.com/album/{id}")),
        artist_url:         item.pointer("/performer/id").and_then(Value::as_u64).map(|id| format!("https://open.qobuz.com/artist/{id}")),
        artist_artwork_url: None,
        preview_url:        None,
        is_preview:         false,
    };

    Some(mirror_track(info, &extras))
}

#[async_trait]
impl SourceManager for QobuzSource {
    fn name(&self) -> &'static str {
        "qobuz"
    }

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        if let Some(query) = strip_prefix(identifier, &["qbsearch:"]) {
            let response = self.get(sources, &format!("/track/search?query={}&limit=20", urlencode(query)), true).await?;
            let tracks: Vec<Track> = response.pointer("/tracks/items").and_then(Value::as_array).into_iter().flatten().filter_map(|item| qobuz_track(item, None)).collect();
            return Ok(Some(if tracks.is_empty() { LoadResult::Empty(None) } else { LoadResult::Search(tracks) }));
        }

        let Some(captures) = self.link.captures(identifier) else {
            return Ok(None);
        };

        let kind = &captures[1];
        let id   = &captures[2];

        let result = match kind {
            "track" => {
                let response = self.get(sources, &format!("/track/get?track_id={id}"), false).await?;
                qobuz_track(&response, None).map(LoadResult::Track).unwrap_or(LoadResult::Empty(None))
            }
            "album" => {
                let response = self.get(sources, &format!("/album/get?album_id={id}"), false).await?;
                let tracks: Vec<Track> = response.pointer("/tracks/items").and_then(Value::as_array).into_iter().flatten().filter_map(|item| qobuz_track(item, Some(&response))).collect();
                let name     = response.get("title").and_then(Value::as_str).unwrap_or("Qobuz album").to_owned();
                LoadResult::Playlist(Playlist { info: PlaylistInfo { name, selected_track: -1 }, plugin_info: Map::new(), tracks })
            }
            "playlist" => {
                let response = self.get(sources, &format!("/playlist/get?playlist_id={id}&extra=tracks&limit=100"), false).await?;
                let tracks: Vec<Track> = response.pointer("/tracks/items").and_then(Value::as_array).into_iter().flatten().filter_map(|item| qobuz_track(item, None)).collect();
                let name     = response.get("name").and_then(Value::as_str).unwrap_or("Qobuz playlist").to_owned();
                LoadResult::Playlist(Playlist { info: PlaylistInfo { name, selected_track: -1 }, plugin_info: Map::new(), tracks })
            }
            _ => {
                let response = self.get(sources, &format!("/artist/get?artist_id={id}&extra=tracks&limit=50"), false).await?;
                let tracks: Vec<Track> = response.pointer("/tracks/items").and_then(Value::as_array).into_iter().flatten().filter_map(|item| qobuz_track(item, None)).collect();
                let name     = format!("{}'s Top Tracks", response.get("name").and_then(Value::as_str).unwrap_or("Artist"));
                LoadResult::Playlist(Playlist { info: PlaylistInfo { name, selected_track: -1 }, plugin_info: Map::new(), tracks })
            }
        };

        Ok(Some(result))
    }

    async fn open(&self, sources: &Sources, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError> {
        open_mirrored(sources, track, start_ms).await
    }

    fn plugin_info(&self, track: &DecodedTrack) -> JsonObject {
        MirrorExtras::decode(&track.source_data).plugin_info()
    }
}
