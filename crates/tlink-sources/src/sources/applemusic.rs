use async_trait::async_trait;
use regex::Regex;
use serde_json::{Map, Value};
use tlink_protocol::{DecodedTrack, JsonObject, LoadResult, Playlist, PlaylistInfo, Track, TrackInfo};
use tokio::sync::Mutex;

use super::deezer::urlencode;
use super::mirror::{MirrorExtras, mirror_track, open_mirrored};
use super::search_collection;
use crate::{OpenedStream, SearchResult, SearchTypes, SourceError, SourceManager, Sources, strip_prefix};

const API: &str = "https://amp-api.music.apple.com/v1/catalog";

pub struct AppleMusicSource {
    storefront: String,
    configured: Option<String>,
    token:      Mutex<Option<String>>,
    link:       Regex,
    bundle:     Regex,
    jwt:        Regex,
}

impl AppleMusicSource {
    pub fn new(storefront: String, media_api_token: Option<String>) -> Self {
        Self {
            storefront,
            configured: media_api_token,
            token:      Mutex::new(None),
            link:       Regex::new(r"^https?://(?:beta\.)?music\.apple\.com/([a-z]{2})/(album|playlist|artist|song)/(?:[^/]+/)?([^/?#]+)(?:\?i=(\d+))?").expect("static regex"),
            bundle:     Regex::new(r#"/assets/index[~-][A-Za-z0-9_-]+\.js"#).expect("static regex"),
            jwt:        Regex::new(r#"eyJh[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+"#).expect("static regex"),
        }
    }

    async fn token(&self, sources: &Sources, refresh: bool) -> Result<String, SourceError> {
        if let Some(token) = &self.configured {
            return Ok(token.clone());
        }

        let mut slot = self.token.lock().await;

        if !refresh && let Some(token) = slot.as_ref() {
            return Ok(token.clone());
        }

        let page   = sources.http.send(false, |client| client.get("https://music.apple.com/us/browse").send()).await?.text().await?;
        let bundle = self.bundle.find(&page).ok_or_else(|| SourceError::Parse("apple music bundle script not found".into()))?.as_str().to_owned();
        let url    = format!("https://music.apple.com{bundle}");
        let script = sources.http.send(false, |client| client.get(&url).send()).await?.text().await?;
        let token  = self.jwt.find(&script).ok_or_else(|| SourceError::Parse("apple music token not found in bundle".into()))?.as_str().to_owned();
        *slot      = Some(token.clone());
        Ok(token)
    }

    async fn get(&self, sources: &Sources, url: &str, is_search: bool) -> Result<Value, SourceError> {
        for attempt in 0..2 {
            let token    = self.token(sources, attempt > 0).await?;
            let response = sources
                .http
                .send(is_search, |client| client.get(url).bearer_auth(&token).header("Origin", "https://music.apple.com").send())
                .await?;

            let status = response.status();
            let body   = response.text().await?;

            if status.as_u16() == 401 && attempt == 0 {
                continue;
            }

            if status.as_u16() == 404 {
                return Err(SourceError::Unavailable("apple music item not found".into()));
            }

            if !status.is_success() {
                return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(300).collect() });
            }

            return Ok(serde_json::from_str(&body)?);
        }

        Err(SourceError::Unavailable("apple music rejected the media api token".into()))
    }

    async fn relationship_tracks(&self, sources: &Sources, resource: &Value) -> Result<Vec<Track>, SourceError> {
        let mut tracks = Vec::new();
        let mut page   = resource.pointer("/relationships/tracks").cloned();

        while let Some(current) = page {
            tracks.extend(current.get("data").and_then(Value::as_array).into_iter().flatten().filter_map(song_track));

            page = match current.get("next").and_then(Value::as_str) {
                Some(next) => Some(self.get(sources, &format!("https://amp-api.music.apple.com{next}"), false).await?),
                None => None,
            };
        }

        Ok(tracks)
    }
}

fn artwork(attributes: &Value) -> Option<String> {
    let template = attributes.pointer("/artwork/url")?.as_str()?;
    Some(template.replace("{w}", "1000").replace("{h}", "1000"))
}

fn song_track(song: &Value) -> Option<Track> {
    let attributes = song.get("attributes")?;

    let info = TrackInfo {
        identifier:  song.get("id")?.as_str()?.to_owned(),
        is_seekable: true,
        author:      attributes.get("artistName")?.as_str()?.to_owned(),
        length:      attributes.get("durationInMillis")?.as_u64()?,
        is_stream:   false,
        position:    0,
        title:       attributes.get("name")?.as_str()?.to_owned(),
        uri:         attributes.get("url").and_then(Value::as_str).map(str::to_owned),
        artwork_url: artwork(attributes),
        isrc:        attributes.get("isrc").and_then(Value::as_str).map(str::to_owned),
        source_name: "applemusic".into(),
    };

    let extras = MirrorExtras {
        album_name:         attributes.get("albumName").and_then(Value::as_str).map(str::to_owned),
        album_url:          None,
        artist_url:         None,
        artist_artwork_url: None,
        preview_url:        attributes.pointer("/previews/0/url").and_then(Value::as_str).map(str::to_owned),
        is_preview:         false,
    };

    Some(mirror_track(info, &extras))
}

fn collection(resource: &Value, kind: &str, url: &str, tracks: Vec<Track>) -> LoadResult {
    let attributes = resource.get("attributes").cloned().unwrap_or(Value::Null);
    let name       = attributes.get("name").and_then(Value::as_str).unwrap_or("Apple Music").to_owned();

    let mut plugin_info = Map::new();
    plugin_info.insert("type".into(), kind.into());
    plugin_info.insert("url".into(), url.into());
    plugin_info.insert("artworkUrl".into(), artwork(&attributes).map(Value::from).unwrap_or(Value::Null));
    plugin_info.insert("author".into(), attributes.get("artistName").or_else(|| attributes.get("curatorName")).cloned().unwrap_or(Value::Null));
    plugin_info.insert("totalTracks".into(), tracks.len().into());
    LoadResult::Playlist(Playlist { info: PlaylistInfo { name, selected_track: -1 }, plugin_info, tracks })
}

#[async_trait]
impl SourceManager for AppleMusicSource {
    fn name(&self) -> &'static str {
        "applemusic"
    }

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        if let Some(query) = strip_prefix(identifier, &["amsearch:"]) {
            let url      = format!("{API}/{}/search?term={}&types=songs&limit=10", self.storefront, urlencode(query));
            let response = self.get(sources, &url, true).await?;
            let tracks: Vec<Track> = response.pointer("/results/songs/data").and_then(Value::as_array).into_iter().flatten().filter_map(song_track).collect();
            return Ok(Some(if tracks.is_empty() { LoadResult::Empty(None) } else { LoadResult::Search(tracks) }));
        }

        if let Some(isrc) = strip_prefix(identifier, &["amisrc:"]) {
            let url      = format!("{API}/{}/songs?filter[isrc]={}", self.storefront, urlencode(isrc));
            let response = self.get(sources, &url, false).await?;
            let track    = response.pointer("/data/0").and_then(song_track);
            return Ok(Some(track.map(LoadResult::Track).unwrap_or(LoadResult::Empty(None))));
        }

        let Some(captures) = self.link.captures(identifier) else {
            return Ok(None);
        };

        let storefront = &captures[1];
        let kind       = &captures[2];
        let id         = &captures[3];

        if let Some(song) = captures.get(4).map(|song| song.as_str()).or((kind == "song").then_some(id)) {
            let response = self.get(sources, &format!("{API}/{storefront}/songs/{song}"), false).await?;
            let track    = response.pointer("/data/0").and_then(song_track);
            return Ok(Some(track.map(LoadResult::Track).unwrap_or(LoadResult::Empty(None))));
        }

        let result = match kind {
            "album" | "playlist" => {
                let response = self.get(sources, &format!("{API}/{storefront}/{kind}s/{id}"), false).await?;
                let resource = response.pointer("/data/0").ok_or_else(|| SourceError::Unavailable(format!("apple music {kind} not found")))?;
                let tracks   = self.relationship_tracks(sources, resource).await?;
                collection(resource, kind, identifier, tracks)
            }
            _ => {
                let artist   = self.get(sources, &format!("{API}/{storefront}/artists/{id}"), false).await?;
                let resource = artist.pointer("/data/0").ok_or_else(|| SourceError::Unavailable("apple music artist not found".into()))?;
                let top      = self.get(sources, &format!("{API}/{storefront}/artists/{id}/view/top-songs"), false).await?;
                let tracks   = top.get("data").and_then(Value::as_array).into_iter().flatten().filter_map(song_track).collect();
                let mut result = collection(resource, "artist", identifier, tracks);

                if let LoadResult::Playlist(playlist) = &mut result {
                    playlist.info.name = format!("{}'s Top Tracks", playlist.info.name);
                }

                result
            }
        };

        Ok(Some(result))
    }

    async fn open(&self, sources: &Sources, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError> {
        open_mirrored(sources, track, start_ms).await
    }

    async fn search(&self, sources: &Sources, query: &str, types: SearchTypes) -> Result<Option<SearchResult>, SourceError> {
        let Some(query) = strip_prefix(query, &["amsearch:"]) else {
            return Ok(None);
        };

        let mut wanted = Vec::new();

        if types.track {
            wanted.push("songs");
        }

        if types.album {
            wanted.push("albums");
        }

        if types.artist {
            wanted.push("artists");
        }

        if types.playlist {
            wanted.push("playlists");
        }

        let mut result = SearchResult::default();

        if wanted.is_empty() {
            return Ok(Some(result));
        }

        let url      = format!("{API}/{}/search?term={}&types={}&limit=10", self.storefront, urlencode(query), wanted.join(","));
        let response = self.get(sources, &url, true).await?;

        if types.track {
            result.tracks = response.pointer("/results/songs/data").and_then(Value::as_array).into_iter().flatten().filter_map(song_track).collect();
        }

        if types.album {
            result.albums = response
                .pointer("/results/albums/data")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let attrs  = item.get("attributes")?;
                    let name   = attrs.get("name")?.as_str()?.to_owned();
                    let url    = attrs.get("url").and_then(Value::as_str).map(str::to_owned);
                    let author = attrs.get("artistName").and_then(Value::as_str).map(str::to_owned);
                    let total  = attrs.get("trackCount").and_then(Value::as_u64).unwrap_or(0);
                    Some(search_collection(name, "album", url, artwork(attrs), author, total))
                })
                .collect();
        }

        if types.artist {
            result.artists = response
                .pointer("/results/artists/data")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let attrs = item.get("attributes")?;
                    let name  = attrs.get("name")?.as_str()?.to_owned();
                    let url   = attrs.get("url").and_then(Value::as_str).map(str::to_owned);
                    Some(search_collection(name.clone(), "artist", url, artwork(attrs), Some(name), 0))
                })
                .collect();
        }

        if types.playlist {
            result.playlists = response
                .pointer("/results/playlists/data")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let attrs  = item.get("attributes")?;
                    let name   = attrs.get("name")?.as_str()?.to_owned();
                    let url    = attrs.get("url").and_then(Value::as_str).map(str::to_owned);
                    let author = attrs.get("curatorName").and_then(Value::as_str).map(str::to_owned);
                    Some(search_collection(name, "playlist", url, artwork(attrs), author, 0))
                })
                .collect();
        }

        Ok(Some(result))
    }

    fn plugin_info(&self, track: &DecodedTrack) -> JsonObject {
        MirrorExtras::decode(&track.source_data).plugin_info()
    }
}
