use std::time::{Duration, Instant};

use async_trait::async_trait;
use regex::Regex;
use serde_json::{Map, Value};
use tlink_protocol::{DecodedTrack, JsonObject, LoadResult, Playlist, PlaylistInfo, Track, TrackInfo};
use tokio::sync::Mutex;

use super::deezer::urlencode;
use super::mirror::{MirrorExtras, mirror_track, open_mirrored};
use super::search_collection;
use crate::{OpenedStream, SearchResult, SearchTypes, SourceError, SourceManager, Sources, strip_prefix};

const API: &str = "https://api.spotify.com/v1";

#[derive(Debug, Clone)]
pub struct SpotifyConfig {
    pub client_id:      String,
    pub client_secret:  String,
    pub country_code:   String,
    pub playlist_limit: u32,
    pub album_limit:    u32,
}

pub struct SpotifySource {
    config: SpotifyConfig,
    token:  Mutex<Option<(String, Instant)>>,
    link:   Regex,
}

impl SpotifySource {
    pub fn new(config: SpotifyConfig) -> Self {
        Self {
            config,
            token: Mutex::new(None),
            link:  Regex::new(r"^(?:https?://(?:open|play)\.spotify\.com/(?:intl-[a-z]{2}/)?|spotify:)(track|album|playlist|artist)[/:]([A-Za-z0-9]+)").expect("static regex"),
        }
    }

    async fn token(&self, sources: &Sources) -> Result<String, SourceError> {
        let mut slot = self.token.lock().await;

        if let Some((token, expires)) = slot.as_ref()
            && Instant::now() < *expires
        {
            return Ok(token.clone());
        }

        let response = sources
            .http
            .send(false, |client| {
                client
                    .post("https://accounts.spotify.com/api/token")
                    .basic_auth(&self.config.client_id, Some(&self.config.client_secret))
                    .form(&[("grant_type", "client_credentials")])
                    .send()
            })
            .await?;

        let status = response.status();
        let body   = response.text().await?;

        if !status.is_success() {
            return Err(SourceError::Http { status: status.as_u16(), body: format!("spotify token request failed, check plugins.lavasrc.spotify clientId/clientSecret: {}", body.chars().take(200).collect::<String>()) });
        }

        let value: Value = serde_json::from_str(&body)?;
        let token        = value.get("access_token").and_then(Value::as_str).ok_or_else(|| SourceError::Parse(format!("spotify token response: {body}")))?.to_owned();
        let lifetime     = value.get("expires_in").and_then(Value::as_u64).ok_or_else(|| SourceError::Parse(format!("spotify token response: {body}")))?;
        *slot            = Some((token.clone(), Instant::now() + Duration::from_secs(lifetime.saturating_sub(60))));
        Ok(token)
    }

    async fn get(&self, sources: &Sources, url: &str, is_search: bool) -> Result<Value, SourceError> {
        let token    = self.token(sources).await?;
        let response = sources.http.send(is_search, |client| client.get(url).bearer_auth(&token).send()).await?;
        let status   = response.status();
        let body     = response.text().await?;

        if status.as_u16() == 404 {
            return Err(SourceError::Unavailable("spotify item not found".into()));
        }

        if !status.is_success() {
            return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(300).collect() });
        }

        Ok(serde_json::from_str(&body)?)
    }

    async fn get_recommendations(&self, sources: &Sources, url: &str) -> Result<Value, SourceError> {
        let token    = self.token(sources).await?;
        let response = sources.http.send(true, |client| client.get(url).bearer_auth(&token).send()).await?;
        let status   = response.status();
        let body     = response.text().await?;

        if status.as_u16() == 403 || status.as_u16() == 404 {
            return Err(SourceError::Unavailable(format!("spotify recommendations unavailable ({}): {}", status.as_u16(), body.chars().take(300).collect::<String>())));
        }

        if !status.is_success() {
            return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(300).collect() });
        }

        Ok(serde_json::from_str(&body)?)
    }

    async fn paged(&self, sources: &Sources, first: Value, limit: u32, album: Option<&Value>) -> Result<Vec<Track>, SourceError> {
        let mut page   = first;
        let mut tracks = Vec::new();
        let mut pages  = 0;

        loop {
            for item in page.get("items").and_then(Value::as_array).into_iter().flatten() {
                let track = item.get("track").unwrap_or(item);

                if let Some(track) = spotify_track(track, album) {
                    tracks.push(track);
                }
            }

            pages += 1;

            let Some(next) = page.get("next").and_then(Value::as_str) else {
                break;
            };

            if pages >= limit {
                break;
            }

            page = self.get(sources, next, false).await?;
        }

        Ok(tracks)
    }
}

fn spotify_track(item: &Value, album: Option<&Value>) -> Option<Track> {
    if item.get("type").and_then(Value::as_str) != Some("track") || item.get("is_local").and_then(Value::as_bool) == Some(true) {
        return None;
    }

    let artist = item.get("artists")?.as_array()?.first()?;
    let album  = item.get("album").or(album);

    let artwork = album
        .and_then(|album| album.get("images"))
        .and_then(Value::as_array)
        .and_then(|images| images.first())
        .and_then(|image| image.get("url"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let info = TrackInfo {
        identifier:  item.get("id")?.as_str()?.to_owned(),
        is_seekable: true,
        author:      artist.get("name")?.as_str()?.to_owned(),
        length:      item.get("duration_ms")?.as_u64()?,
        is_stream:   false,
        position:    0,
        title:       item.get("name")?.as_str()?.to_owned(),
        uri:         item.pointer("/external_urls/spotify").and_then(Value::as_str).map(str::to_owned),
        artwork_url: artwork,
        isrc:        item.pointer("/external_ids/isrc").and_then(Value::as_str).map(str::to_owned),
        source_name: "spotify".into(),
    };

    let extras = MirrorExtras {
        album_name:         album.and_then(|album| album.get("name")).and_then(Value::as_str).map(str::to_owned),
        album_url:          album.and_then(|album| album.pointer("/external_urls/spotify")).and_then(Value::as_str).map(str::to_owned),
        artist_url:         artist.pointer("/external_urls/spotify").and_then(Value::as_str).map(str::to_owned),
        artist_artwork_url: None,
        preview_url:        item.get("preview_url").and_then(Value::as_str).map(str::to_owned),
        is_preview:         false,
    };

    Some(mirror_track(info, &extras))
}

fn collection(value: &Value, kind: &str, url: &str, tracks: Vec<Track>) -> LoadResult {
    let name   = value.get("name").and_then(Value::as_str).unwrap_or("Spotify").to_owned();
    let image  = value.get("images").and_then(Value::as_array).and_then(|images| images.first()).and_then(|image| image.get("url")).cloned();
    let author = value.pointer("/owner/display_name").or_else(|| value.pointer("/artists/0/name")).cloned();

    let mut plugin_info = Map::new();
    plugin_info.insert("type".into(), kind.into());
    plugin_info.insert("url".into(), url.into());
    plugin_info.insert("artworkUrl".into(), image.unwrap_or(Value::Null));
    plugin_info.insert("author".into(), author.unwrap_or(Value::Null));
    plugin_info.insert("totalTracks".into(), tracks.len().into());
    LoadResult::Playlist(Playlist { info: PlaylistInfo { name, selected_track: -1 }, plugin_info, tracks })
}

#[async_trait]
impl SourceManager for SpotifySource {
    fn name(&self) -> &'static str {
        "spotify"
    }

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        let market = &self.config.country_code;

        if let Some(query) = strip_prefix(identifier, &["spsearch:"]) {
            let response = self.get(sources, &format!("{API}/search?q={}&type=track&limit=10&market={market}", urlencode(query)), true).await?;
            let tracks: Vec<Track> = response.pointer("/tracks/items").and_then(Value::as_array).into_iter().flatten().filter_map(|item| spotify_track(item, None)).collect();
            return Ok(Some(if tracks.is_empty() { LoadResult::Empty(None) } else { LoadResult::Search(tracks) }));
        }

        if let Some(params) = strip_prefix(identifier, &["sprec:"]) {
            let url      = format!("{API}/recommendations?{params}&market={market}");
            let response = self.get_recommendations(sources, &url).await?;
            let tracks: Vec<Track> = response.get("tracks").and_then(Value::as_array).into_iter().flatten().filter_map(|item| spotify_track(item, None)).collect();
            return Ok(Some(if tracks.is_empty() { LoadResult::Empty(None) } else { LoadResult::Search(tracks) }));
        }

        if let Some(isrc) = strip_prefix(identifier, &["spisrc:"]) {
            let url      = format!("{API}/search?q=isrc:{}&type=track&limit=1&market={market}", urlencode(isrc));
            let response = self.get(sources, &url, false).await?;
            let track    = response.pointer("/tracks/items/0").and_then(|item| spotify_track(item, None));
            return Ok(Some(track.map(LoadResult::Track).unwrap_or(LoadResult::Empty(None))));
        }

        let Some(captures) = self.link.captures(identifier) else {
            return Ok(None);
        };

        let kind = &captures[1];
        let id   = &captures[2];

        let result = match kind {
            "track" => {
                let response = self.get(sources, &format!("{API}/tracks/{id}?market={market}"), false).await?;
                spotify_track(&response, None).map(LoadResult::Track).unwrap_or(LoadResult::Empty(None))
            }
            "album" => {
                let album  = self.get(sources, &format!("{API}/albums/{id}?market={market}"), false).await?;
                let first  = album.get("tracks").cloned().ok_or_else(|| SourceError::Parse("spotify album without tracks".into()))?;
                let tracks = self.paged(sources, first, self.config.album_limit, Some(&album)).await?;
                collection(&album, "album", identifier, tracks)
            }
            "playlist" => {
                let playlist = self.get(sources, &format!("{API}/playlists/{id}?market={market}&fields=name,images,owner(display_name)"), false).await?;
                let first    = self.get(sources, &format!("{API}/playlists/{id}/tracks?limit=100&market={market}"), false).await?;
                let tracks   = self.paged(sources, first, self.config.playlist_limit, None).await?;
                collection(&playlist, "playlist", identifier, tracks)
            }
            _ => {
                let artist = self.get(sources, &format!("{API}/artists/{id}"), false).await?;
                let top    = self.get(sources, &format!("{API}/artists/{id}/top-tracks?market={market}"), false).await?;
                let tracks = top.get("tracks").and_then(Value::as_array).into_iter().flatten().filter_map(|item| spotify_track(item, None)).collect();
                let mut result = collection(&artist, "artist", identifier, tracks);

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
        let Some(query) = strip_prefix(query, &["spsearch:"]) else {
            return Ok(None);
        };

        let mut wanted = Vec::new();

        if types.track {
            wanted.push("track");
        }

        if types.album {
            wanted.push("album");
        }

        if types.artist {
            wanted.push("artist");
        }

        if types.playlist {
            wanted.push("playlist");
        }

        let mut result = SearchResult::default();

        if wanted.is_empty() {
            return Ok(Some(result));
        }

        let market   = &self.config.country_code;
        let url      = format!("{API}/search?q={}&type={}&limit=10&market={market}", urlencode(query), wanted.join(","));
        let response = self.get(sources, &url, true).await?;

        let first_image = |item: &Value| {
            item.get("images")
                .and_then(Value::as_array)
                .and_then(|images| images.first())
                .and_then(|image| image.get("url"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };

        if types.track {
            result.tracks = response.pointer("/tracks/items").and_then(Value::as_array).into_iter().flatten().filter_map(|item| spotify_track(item, None)).collect();
        }

        if types.album {
            result.albums = response
                .pointer("/albums/items")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let name    = item.get("name")?.as_str()?.to_owned();
                    let url     = item.pointer("/external_urls/spotify").and_then(Value::as_str).map(str::to_owned);
                    let author  = item.pointer("/artists/0/name").and_then(Value::as_str).map(str::to_owned);
                    let total   = item.get("total_tracks").and_then(Value::as_u64).unwrap_or(0);
                    Some(search_collection(name, "album", url, first_image(item), author, total))
                })
                .collect();
        }

        if types.artist {
            result.artists = response
                .pointer("/artists/items")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.to_owned();
                    let url  = item.pointer("/external_urls/spotify").and_then(Value::as_str).map(str::to_owned);
                    Some(search_collection(name.clone(), "artist", url, first_image(item), Some(name), 0))
                })
                .collect();
        }

        if types.playlist {
            result.playlists = response
                .pointer("/playlists/items")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let name   = item.get("name")?.as_str()?.to_owned();
                    let url    = item.pointer("/external_urls/spotify").and_then(Value::as_str).map(str::to_owned);
                    let author = item.pointer("/owner/display_name").and_then(Value::as_str).map(str::to_owned);
                    let total  = item.pointer("/tracks/total").and_then(Value::as_u64).unwrap_or(0);
                    Some(search_collection(name, "playlist", url, first_image(item), author, total))
                })
                .collect();
        }

        Ok(Some(result))
    }

    fn plugin_info(&self, track: &DecodedTrack) -> JsonObject {
        MirrorExtras::decode(&track.source_data).plugin_info()
    }
}
