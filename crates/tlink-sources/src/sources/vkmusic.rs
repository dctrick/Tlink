use async_trait::async_trait;
use regex::Regex;
use serde_json::{Map, Value};
use tlink_protocol::{DecodedTrack, JsonObject, LoadResult, Playlist, PlaylistInfo, Track, TrackInfo};

use super::deezer::urlencode;
use super::mirror::{MirrorExtras, mirror_track, open_mirrored};
use crate::{OpenedStream, SourceError, SourceManager, Sources, strip_prefix};

const API: &str = "https://api.vk.com/method";
const VERSION: &str = "5.131";

pub struct VkMusicSource {
    token: String,
    link:  Regex,
}

impl VkMusicSource {
    pub fn new(token: String) -> Self {
        Self {
            token,
            link: Regex::new(r"^https?://(?:m\.)?vk\.(?:com|ru)/(?:audio(-?\d+_\d+)|music/(?:playlist|album)/(-?\d+)_(\d+)(?:_([A-Za-z0-9]+))?|artist/([^/?#]+))").expect("static regex"),
        }
    }

    async fn get(&self, sources: &Sources, method: &str, params: &str, is_search: bool) -> Result<Value, SourceError> {
        let url      = format!("{API}/{method}?{params}&access_token={}&v={VERSION}", urlencode(&self.token));
        let response = sources.http.send(is_search, |client| client.get(&url).send()).await?;
        let status   = response.status();
        let body     = response.text().await?;

        if !status.is_success() {
            return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(300).collect() });
        }

        let value: Value = serde_json::from_str(&body)?;

        if let Some(error) = value.get("error") {
            let message = error.get("error_msg").and_then(Value::as_str).unwrap_or("vk api error");
            return Err(SourceError::Unavailable(format!("vk music error: {message}")));
        }

        value.get("response").cloned().ok_or_else(|| SourceError::Parse(format!("vk response missing field: {}", body.chars().take(300).collect::<String>())))
    }
}

fn vk_track(item: &Value) -> Option<Track> {
    let owner_id = item.get("owner_id")?.as_i64()?;
    let id       = item.get("id")?.as_i64()?;
    let full_id  = format!("{owner_id}_{id}");
    let title    = item.get("title")?.as_str()?.to_owned();
    let author   = item.get("artist")?.as_str()?.to_owned();
    let duration = item.get("duration")?.as_u64()? * 1_000;
    let artwork  = item.pointer("/album/thumb/photo_600").or_else(|| item.pointer("/album/thumb/photo_300")).and_then(Value::as_str).map(str::to_owned);

    let info = TrackInfo {
        identifier:  full_id.clone(),
        is_seekable: true,
        author,
        length:      duration,
        is_stream:   false,
        position:    0,
        title,
        uri:         Some(format!("https://vk.com/audio{full_id}")),
        artwork_url: artwork,
        isrc:        None,
        source_name: "vkmusic".into(),
    };

    let extras = MirrorExtras {
        album_name:         item.pointer("/album/title").and_then(Value::as_str).map(str::to_owned),
        album_url:          None,
        artist_url:         None,
        artist_artwork_url: None,
        preview_url:        None,
        is_preview:         false,
    };

    Some(mirror_track(info, &extras))
}

#[async_trait]
impl SourceManager for VkMusicSource {
    fn name(&self) -> &'static str {
        "vkmusic"
    }

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        if let Some(query) = strip_prefix(identifier, &["vksearch:"]) {
            let response = self.get(sources, "audio.search", &format!("q={}&count=20", urlencode(query)), true).await?;
            let tracks: Vec<Track> = response.get("items").and_then(Value::as_array).into_iter().flatten().filter_map(vk_track).collect();
            return Ok(Some(if tracks.is_empty() { LoadResult::Empty(None) } else { LoadResult::Search(tracks) }));
        }

        let Some(captures) = self.link.captures(identifier) else {
            return Ok(None);
        };

        if let Some(audio_id) = captures.get(1) {
            let response = self.get(sources, "audio.getById", &format!("audios={}", audio_id.as_str()), false).await?;
            let track    = response.as_array().and_then(|items| items.first()).and_then(vk_track);
            return Ok(Some(track.map(LoadResult::Track).unwrap_or(LoadResult::Empty(None))));
        }

        if let (Some(owner), Some(playlist_id)) = (captures.get(2), captures.get(3)) {
            let mut params = format!("owner_id={}&album_id={}&count=100", owner.as_str(), playlist_id.as_str());

            if let Some(access_key) = captures.get(4) {
                params.push_str(&format!("&access_key={}", access_key.as_str()));
            }

            let response = self.get(sources, "audio.get", &params, false).await?;
            let tracks: Vec<Track> = response.get("items").and_then(Value::as_array).into_iter().flatten().filter_map(vk_track).collect();
            return Ok(Some(LoadResult::Playlist(Playlist { info: PlaylistInfo { name: "VK Music playlist".into(), selected_track: -1 }, plugin_info: Map::new(), tracks })));
        }

        if let Some(artist) = captures.get(5) {
            let response = self.get(sources, "audio.getAudiosByArtist", &format!("artist_id={}&count=50", urlencode(artist.as_str())), false).await?;
            let tracks: Vec<Track> = response.get("items").and_then(Value::as_array).into_iter().flatten().filter_map(vk_track).collect();
            return Ok(Some(LoadResult::Playlist(Playlist { info: PlaylistInfo { name: "VK Music artist".into(), selected_track: -1 }, plugin_info: Map::new(), tracks })));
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
