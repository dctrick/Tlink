use async_trait::async_trait;
use regex::Regex;
use serde_json::{Map, Value};
use tlink_protocol::{DecodedTrack, JsonObject, LoadResult, Playlist, PlaylistInfo, Track, TrackInfo};

use super::deezer::urlencode;
use super::mirror::{MirrorExtras, mirror_track, open_mirrored};
use crate::{OpenedStream, SourceError, SourceManager, Sources, strip_prefix};

const API: &str = "https://api.music.yandex.net";

pub struct YandexMusicSource {
    token: String,
    link:  Regex,
}

impl YandexMusicSource {
    pub fn new(token: String) -> Self {
        Self {
            token,
            link: Regex::new(r"^https?://music\.yandex\.(?:ru|com|kz|by|uz)/(?:album/(\d+)/track/(\d+)|album/(\d+)|artist/(\d+)|users/([^/]+)/playlists/(\d+))").expect("static regex"),
        }
    }

    async fn get(&self, sources: &Sources, path: &str, is_search: bool) -> Result<Value, SourceError> {
        let url      = format!("{API}{path}");
        let auth     = format!("OAuth {}", self.token);
        let response = sources.http.send(is_search, |client| client.get(&url).header("Authorization", &auth).send()).await?;
        let status   = response.status();
        let body     = response.text().await?;

        if status.as_u16() == 404 {
            return Err(SourceError::Unavailable("yandex music item not found".into()));
        }

        if !status.is_success() {
            return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(300).collect() });
        }

        let value: Value = serde_json::from_str(&body)?;
        Ok(value.get("result").cloned().unwrap_or(value))
    }
}

fn cover_url(raw: Option<&str>) -> Option<String> {
    raw.map(|uri| format!("https://{}", uri.replace("%%", "400x400")))
}

fn yandex_track(item: &Value) -> Option<Track> {
    let item   = item.get("track").unwrap_or(item);
    let id     = item.get("id").and_then(|value| value.as_str().map(str::to_owned).or_else(|| value.as_u64().map(|id| id.to_string())))?;
    let title  = item.get("title")?.as_str()?.to_owned();
    let length = item.get("durationMs")?.as_u64()?;
    let author = item
        .get("artists")
        .and_then(Value::as_array)
        .map(|artists| artists.iter().filter_map(|artist| artist.get("name").and_then(Value::as_str)).collect::<Vec<_>>().join(", "))
        .filter(|author| !author.is_empty())
        .unwrap_or_else(|| "Unknown artist".into());

    let album_id = item.pointer("/albums/0/id").and_then(Value::as_u64);
    let uri      = album_id.map(|album| format!("https://music.yandex.ru/album/{album}/track/{id}"));

    let info = TrackInfo {
        identifier:  id,
        is_seekable: true,
        author,
        length,
        is_stream:   false,
        position:    0,
        title,
        uri,
        artwork_url: cover_url(item.get("coverUri").and_then(Value::as_str)),
        isrc:        None,
        source_name: "yandexmusic".into(),
    };

    let extras = MirrorExtras {
        album_name:         item.pointer("/albums/0/title").and_then(Value::as_str).map(str::to_owned),
        album_url:          album_id.map(|album| format!("https://music.yandex.ru/album/{album}")),
        artist_url:         item.pointer("/artists/0/id").and_then(Value::as_u64).map(|artist| format!("https://music.yandex.ru/artist/{artist}")),
        artist_artwork_url: cover_url(item.pointer("/artists/0/cover/uri").and_then(Value::as_str)),
        preview_url:        None,
        is_preview:         false,
    };

    Some(mirror_track(info, &extras))
}

#[async_trait]
impl SourceManager for YandexMusicSource {
    fn name(&self) -> &'static str {
        "yandexmusic"
    }

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        if let Some(query) = strip_prefix(identifier, &["ymsearch:"]) {
            let response = self.get(sources, &format!("/search?text={}&type=track&page=0", urlencode(query)), true).await?;
            let tracks: Vec<Track> = response.pointer("/tracks/results").and_then(Value::as_array).into_iter().flatten().filter_map(yandex_track).collect();
            return Ok(Some(if tracks.is_empty() { LoadResult::Empty(None) } else { LoadResult::Search(tracks) }));
        }

        let Some(captures) = self.link.captures(identifier) else {
            return Ok(None);
        };

        if let Some(track_id) = captures.get(2) {
            let response = self.get(sources, &format!("/tracks/{}", track_id.as_str()), false).await?;
            let track    = response.as_array().and_then(|items| items.first()).and_then(yandex_track);
            return Ok(Some(track.map(LoadResult::Track).unwrap_or(LoadResult::Empty(None))));
        }

        if let Some(album_id) = captures.get(3) {
            let response = self.get(sources, &format!("/albums/{}/with-tracks", album_id.as_str()), false).await?;
            let tracks: Vec<Track> = response
                .get("volumes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_array)
                .flatten()
                .filter_map(yandex_track)
                .collect();

            let name = response.get("title").and_then(Value::as_str).unwrap_or("Yandex Music album").to_owned();
            return Ok(Some(LoadResult::Playlist(Playlist { info: PlaylistInfo { name, selected_track: -1 }, plugin_info: Map::new(), tracks })));
        }

        if let Some(artist_id) = captures.get(4) {
            let response = self.get(sources, &format!("/artists/{}/tracks?page-size=50", artist_id.as_str()), false).await?;
            let tracks: Vec<Track> = response.get("tracks").and_then(Value::as_array).into_iter().flatten().filter_map(yandex_track).collect();
            return Ok(Some(LoadResult::Playlist(Playlist { info: PlaylistInfo { name: "Artist Top Tracks".into(), selected_track: -1 }, plugin_info: Map::new(), tracks })));
        }

        if let (Some(user), Some(kind)) = (captures.get(5), captures.get(6)) {
            let response = self.get(sources, &format!("/users/{}/playlists/{}", user.as_str(), kind.as_str()), false).await?;
            let tracks: Vec<Track> = response.get("tracks").and_then(Value::as_array).into_iter().flatten().filter_map(yandex_track).collect();
            let name     = response.get("title").and_then(Value::as_str).unwrap_or("Yandex Music playlist").to_owned();
            return Ok(Some(LoadResult::Playlist(Playlist { info: PlaylistInfo { name, selected_track: -1 }, plugin_info: Map::new(), tracks })));
        }

        Ok(None)
    }

    async fn open(&self, sources: &Sources, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError> {
        open_mirrored(sources, track, start_ms).await
    }

    fn plugin_info(&self, track: &DecodedTrack) -> JsonObject {
        MirrorExtras::decode(&track.source_data).plugin_info()
    }
}
