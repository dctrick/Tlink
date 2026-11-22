use async_trait::async_trait;
use regex::Regex;
use serde_json::{Map, Value};
use tlink_protocol::{DecodedTrack, JsonObject, LoadResult, Playlist, PlaylistInfo, Track, TrackInfo};

use super::mirror::{MirrorExtras, mirror_track, open_mirrored};
use super::search_collection;
use crate::{OpenedStream, SearchResult, SearchTypes, SourceError, SourceManager, Sources, strip_prefix};

const API: &str = "https://api.deezer.com";

pub struct DeezerSource {
    link: Regex,
}

impl Default for DeezerSource {
    fn default() -> Self {
        Self::new()
    }
}

impl DeezerSource {
    pub fn new() -> Self {
        Self {
            link: Regex::new(r"^https?://(?:www\.)?deezer\.com/(?:[a-z]{2}(?:-[a-z]{2})?/)?(track|album|playlist|artist)/(\d+)").expect("static regex"),
        }
    }

    async fn get(&self, sources: &Sources, path: &str, is_search: bool) -> Result<Value, SourceError> {
        let url      = format!("{API}{path}");
        let response = sources.http.send(is_search, |client| client.get(&url).send()).await?;
        let status   = response.status();
        let body     = response.text().await?;

        if !status.is_success() {
            return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(300).collect() });
        }

        let value: Value = serde_json::from_str(&body)?;

        if let Some(error) = value.get("error") {
            if error.get("code").and_then(Value::as_u64) == Some(800) {
                return Err(SourceError::Unavailable("deezer item not found".into()));
            }

            return Err(SourceError::Parse(format!("deezer error: {error}")));
        }

        Ok(value)
    }

    async fn tracks_of(&self, sources: &Sources, first: Value) -> Result<Vec<Track>, SourceError> {
        let mut page   = first;
        let mut tracks = Vec::new();

        loop {
            if let Some(items) = page.get("data").and_then(Value::as_array) {
                tracks.extend(items.iter().filter_map(|item| deezer_track(item, None)));
            }

            let Some(next) = page.get("next").and_then(Value::as_str) else {
                break;
            };

            let path = next.strip_prefix(API).ok_or_else(|| SourceError::Parse(format!("unexpected deezer next url {next}")))?.to_owned();
            page     = self.get(sources, &path, false).await?;
        }

        Ok(tracks)
    }
}

pub(crate) fn deezer_track(item: &Value, album: Option<&Value>) -> Option<Track> {
    let id     = item.get("id")?.as_u64()?.to_string();
    let artist = item.get("artist")?;
    let album  = item.get("album").or(album);

    let info = TrackInfo {
        identifier:  id,
        is_seekable: true,
        author:      artist.get("name")?.as_str()?.to_owned(),
        length:      item.get("duration")?.as_u64()? * 1000,
        is_stream:   false,
        position:    0,
        title:       item.get("title")?.as_str()?.to_owned(),
        uri:         item.get("link").and_then(Value::as_str).map(str::to_owned),
        artwork_url: album.and_then(|album| album.get("cover_xl")).and_then(Value::as_str).map(str::to_owned),
        isrc:        item.get("isrc").and_then(Value::as_str).map(str::to_owned),
        source_name: "deezer".into(),
    };

    let extras = MirrorExtras {
        album_name:         album.and_then(|album| album.get("title")).and_then(Value::as_str).map(str::to_owned),
        album_url:          album.and_then(|album| album.get("id")).and_then(Value::as_u64).map(|id| format!("https://www.deezer.com/album/{id}")),
        artist_url:         artist.get("link").and_then(Value::as_str).map(str::to_owned),
        artist_artwork_url: artist.get("picture_xl").and_then(Value::as_str).map(str::to_owned),
        preview_url:        item.get("preview").and_then(Value::as_str).map(str::to_owned),
        is_preview:         false,
    };

    Some(mirror_track(info, &extras))
}

fn named_playlist(name: String, tracks: Vec<Track>, kind: &str, url: &str, artwork: Option<&str>, author: Option<&str>) -> LoadResult {
    let mut plugin_info = Map::new();
    plugin_info.insert("type".into(), kind.into());
    plugin_info.insert("url".into(), url.into());
    plugin_info.insert("artworkUrl".into(), artwork.map(Value::from).unwrap_or(Value::Null));
    plugin_info.insert("author".into(), author.map(Value::from).unwrap_or(Value::Null));
    plugin_info.insert("totalTracks".into(), tracks.len().into());
    LoadResult::Playlist(Playlist { info: PlaylistInfo { name, selected_track: -1 }, plugin_info, tracks })
}

#[async_trait]
impl SourceManager for DeezerSource {
    fn name(&self) -> &'static str {
        "deezer"
    }

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        if let Some(query) = strip_prefix(identifier, &["dzsearch:"]) {
            let response = self.get(sources, &format!("/search?q={}", urlencode(query)), true).await?;
            let tracks: Vec<Track> = response.get("data").and_then(Value::as_array).into_iter().flatten().filter_map(|item| deezer_track(item, None)).collect();
            return Ok(Some(if tracks.is_empty() { LoadResult::Empty(None) } else { LoadResult::Search(tracks) }));
        }

        if let Some(isrc) = strip_prefix(identifier, &["dzisrc:"]) {
            let response = self.get(sources, &format!("/track/isrc:{isrc}"), false).await?;
            return Ok(Some(deezer_track(&response, None).map(LoadResult::Track).unwrap_or(LoadResult::Empty(None))));
        }

        let Some(captures) = self.link.captures(identifier) else {
            return Ok(None);
        };

        let kind = &captures[1];
        let id   = &captures[2];

        let result = match kind {
            "track" => {
                let response = self.get(sources, &format!("/track/{id}"), false).await?;
                deezer_track(&response, None).map(LoadResult::Track).unwrap_or(LoadResult::Empty(None))
            }
            "album" | "playlist" => {
                let response = self.get(sources, &format!("/{kind}/{id}"), false).await?;
                let first    = response.get("tracks").cloned().ok_or_else(|| SourceError::Parse(format!("deezer {kind} without tracks")))?;
                let mut list = self.tracks_of(sources, first).await?;

                if kind == "album" {
                    for track in &mut list {
                        if track.info.artwork_url.is_none() {
                            track.info.artwork_url = response.get("cover_xl").and_then(Value::as_str).map(str::to_owned);
                        }
                    }
                }

                let name    = response.get("title").and_then(Value::as_str).unwrap_or("Deezer").to_owned();
                let artwork = response.get("cover_xl").or_else(|| response.get("picture_xl")).and_then(Value::as_str);
                let author  = response.pointer("/artist/name").or_else(|| response.pointer("/creator/name")).and_then(Value::as_str);
                named_playlist(name, list, kind, identifier, artwork, author)
            }
            _ => {
                let artist   = self.get(sources, &format!("/artist/{id}"), false).await?;
                let top      = self.get(sources, &format!("/artist/{id}/top?limit=50"), false).await?;
                let tracks   = self.tracks_of(sources, top).await?;
                let name     = format!("{}'s Top Tracks", artist.get("name").and_then(Value::as_str).unwrap_or("Artist"));
                named_playlist(name, tracks, "artist", identifier, artist.get("picture_xl").and_then(Value::as_str), artist.get("name").and_then(Value::as_str))
            }
        };

        Ok(Some(result))
    }

    async fn open(&self, sources: &Sources, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError> {
        open_mirrored(sources, track, start_ms).await
    }

    async fn search(&self, sources: &Sources, query: &str, types: SearchTypes) -> Result<Option<SearchResult>, SourceError> {
        let Some(query) = strip_prefix(query, &["dzsearch:"]) else {
            return Ok(None);
        };

        let encoded    = urlencode(query);
        let mut result = SearchResult::default();

        if types.track {
            let response  = self.get(sources, &format!("/search?q={encoded}"), true).await?;
            result.tracks = response.get("data").and_then(Value::as_array).into_iter().flatten().filter_map(|item| deezer_track(item, None)).collect();
        }

        if types.album {
            let response  = self.get(sources, &format!("/search/album?q={encoded}"), true).await?;
            result.albums = response
                .get("data")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let name    = item.get("title")?.as_str()?.to_owned();
                    let url     = item.get("link").and_then(Value::as_str).map(str::to_owned);
                    let artwork = item.get("cover_xl").and_then(Value::as_str).map(str::to_owned);
                    let author  = item.pointer("/artist/name").and_then(Value::as_str).map(str::to_owned);
                    let total   = item.get("nb_tracks").and_then(Value::as_u64).unwrap_or(0);
                    Some(search_collection(name, "album", url, artwork, author, total))
                })
                .collect();
        }

        if types.artist {
            let response   = self.get(sources, &format!("/search/artist?q={encoded}"), true).await?;
            result.artists = response
                .get("data")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let name    = item.get("name")?.as_str()?.to_owned();
                    let url     = item.get("link").and_then(Value::as_str).map(str::to_owned);
                    let artwork = item.get("picture_xl").and_then(Value::as_str).map(str::to_owned);
                    Some(search_collection(name.clone(), "artist", url, artwork, Some(name), 0))
                })
                .collect();
        }

        if types.playlist {
            let response     = self.get(sources, &format!("/search/playlist?q={encoded}"), true).await?;
            result.playlists = response
                .get("data")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let name    = item.get("title")?.as_str()?.to_owned();
                    let url     = item.get("link").and_then(Value::as_str).map(str::to_owned);
                    let artwork = item.get("picture_xl").and_then(Value::as_str).map(str::to_owned);
                    let author  = item.pointer("/user/name").and_then(Value::as_str).map(str::to_owned);
                    let total   = item.get("nb_tracks").and_then(Value::as_u64).unwrap_or(0);
                    Some(search_collection(name, "playlist", url, artwork, author, total))
                })
                .collect();
        }

        Ok(Some(result))
    }

    fn plugin_info(&self, track: &DecodedTrack) -> JsonObject {
        MirrorExtras::decode(&track.source_data).plugin_info()
    }
}

pub(crate) fn urlencode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}
