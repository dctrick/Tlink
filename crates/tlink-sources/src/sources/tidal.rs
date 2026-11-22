use async_trait::async_trait;
use regex::Regex;
use serde_json::{Map, Value};
use tlink_protocol::{DecodedTrack, JsonObject, LoadResult, Playlist, PlaylistInfo, Track, TrackInfo};

use super::deezer::urlencode;
use super::mirror::{MirrorExtras, mirror_track, open_mirrored};
use super::search_collection;
use crate::{OpenedStream, SearchResult, SearchTypes, SourceError, SourceManager, Sources, strip_prefix};

const API: &str = "https://api.tidal.com/v1";

pub struct TidalSource {
    country_code: String,
    token:        String,
    link:         Regex,
}

impl TidalSource {
    pub fn new(country_code: String, token: String) -> Self {
        Self {
            country_code,
            token,
            link: Regex::new(r"^https?://(?:(?:listen|www)\.)?tidal\.com/(?:browse/)?(track|album|playlist|mix|artist)/([A-Za-z0-9_-]+)").expect("static regex"),
        }
    }

    async fn get(&self, sources: &Sources, path: &str, is_search: bool) -> Result<Value, SourceError> {
        let separator = if path.contains('?') { '&' } else { '?' };
        let url       = format!("{API}{path}{separator}countryCode={}", self.country_code);
        let response  = sources.http.send(is_search, |client| client.get(&url).header("x-tidal-token", &self.token).send()).await?;
        let status    = response.status();
        let body      = response.text().await?;

        if status.as_u16() == 404 {
            return Err(SourceError::Unavailable("tidal item not found".into()));
        }

        if !status.is_success() {
            return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(300).collect() });
        }

        Ok(serde_json::from_str(&body)?)
    }
}

fn cover(uuid: Option<&str>) -> Option<String> {
    uuid.map(|uuid| format!("https://resources.tidal.com/images/{}/640x640.jpg", uuid.replace('-', "/")))
}

fn tidal_track(item: &Value) -> Option<Track> {
    let item     = item.get("item").unwrap_or(item);
    let id       = item.get("id")?.as_u64()?.to_string();
    let title    = item.get("title")?.as_str()?.to_owned();
    let duration = item.get("duration")?.as_u64()? * 1_000;
    let author   = item
        .get("artists")
        .and_then(Value::as_array)
        .map(|artists| artists.iter().filter_map(|artist| artist.get("name").and_then(Value::as_str)).collect::<Vec<_>>().join(", "))
        .filter(|author| !author.is_empty())
        .or_else(|| item.pointer("/artist/name").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| "Unknown artist".into());

    let album_id = item.pointer("/album/id").and_then(Value::as_u64);

    let info = TrackInfo {
        identifier:  id.clone(),
        is_seekable: true,
        author,
        length:      duration,
        is_stream:   false,
        position:    0,
        title,
        uri:         item.get("url").and_then(Value::as_str).map(str::to_owned).or_else(|| Some(format!("https://tidal.com/browse/track/{id}"))),
        artwork_url: cover(item.pointer("/album/cover").and_then(Value::as_str)),
        isrc:        item.get("isrc").and_then(Value::as_str).map(str::to_owned),
        source_name: "tidal".into(),
    };

    let extras = MirrorExtras {
        album_name:         item.pointer("/album/title").and_then(Value::as_str).map(str::to_owned),
        album_url:          album_id.map(|album| format!("https://tidal.com/browse/album/{album}")),
        artist_url:         item.pointer("/artist/id").and_then(Value::as_u64).map(|artist| format!("https://tidal.com/browse/artist/{artist}")),
        artist_artwork_url: cover(item.pointer("/artist/picture").and_then(Value::as_str)),
        preview_url:        None,
        is_preview:         false,
    };

    Some(mirror_track(info, &extras))
}

#[async_trait]
impl SourceManager for TidalSource {
    fn name(&self) -> &'static str {
        "tidal"
    }

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        if let Some(query) = strip_prefix(identifier, &["tdsearch:"]) {
            let response = self.get(sources, &format!("/search/tracks?query={}&limit=20", urlencode(query)), true).await?;
            let tracks: Vec<Track> = response.get("items").and_then(Value::as_array).into_iter().flatten().filter_map(tidal_track).collect();
            return Ok(Some(if tracks.is_empty() { LoadResult::Empty(None) } else { LoadResult::Search(tracks) }));
        }

        let Some(captures) = self.link.captures(identifier) else {
            return Ok(None);
        };

        let kind = &captures[1];
        let id   = &captures[2];

        let result = match kind {
            "track" => {
                let response = self.get(sources, &format!("/tracks/{id}"), false).await?;
                tidal_track(&response).map(LoadResult::Track).unwrap_or(LoadResult::Empty(None))
            }
            "album" => {
                let album  = self.get(sources, &format!("/albums/{id}"), false).await?;
                let items  = self.get(sources, &format!("/albums/{id}/tracks?limit=100"), false).await?;
                let tracks: Vec<Track> = items.get("items").and_then(Value::as_array).into_iter().flatten().filter_map(tidal_track).collect();
                let name   = album.get("title").and_then(Value::as_str).unwrap_or("Tidal album").to_owned();
                LoadResult::Playlist(Playlist { info: PlaylistInfo { name, selected_track: -1 }, plugin_info: Map::new(), tracks })
            }
            "playlist" => {
                let playlist = self.get(sources, &format!("/playlists/{id}"), false).await?;
                let items    = self.get(sources, &format!("/playlists/{id}/tracks?limit=100"), false).await?;
                let tracks: Vec<Track> = items.get("items").and_then(Value::as_array).into_iter().flatten().filter_map(tidal_track).collect();
                let name     = playlist.get("title").and_then(Value::as_str).unwrap_or("Tidal playlist").to_owned();
                LoadResult::Playlist(Playlist { info: PlaylistInfo { name, selected_track: -1 }, plugin_info: Map::new(), tracks })
            }
            "mix" => {
                let items  = self.get(sources, &format!("/mixes/{id}/items?limit=100"), false).await?;
                let tracks: Vec<Track> = items.get("items").and_then(Value::as_array).into_iter().flatten().filter_map(tidal_track).collect();
                LoadResult::Playlist(Playlist { info: PlaylistInfo { name: "Tidal mix".into(), selected_track: -1 }, plugin_info: Map::new(), tracks })
            }
            _ => {
                let artist = self.get(sources, &format!("/artists/{id}"), false).await?;
                let items  = self.get(sources, &format!("/artists/{id}/toptracks?limit=50"), false).await?;
                let tracks: Vec<Track> = items.get("items").and_then(Value::as_array).into_iter().flatten().filter_map(tidal_track).collect();
                let name   = format!("{}'s Top Tracks", artist.get("name").and_then(Value::as_str).unwrap_or("Artist"));
                LoadResult::Playlist(Playlist { info: PlaylistInfo { name, selected_track: -1 }, plugin_info: Map::new(), tracks })
            }
        };

        Ok(Some(result))
    }

    async fn open(&self, sources: &Sources, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError> {
        open_mirrored(sources, track, start_ms).await
    }

    async fn search(&self, sources: &Sources, query: &str, types: SearchTypes) -> Result<Option<SearchResult>, SourceError> {
        let Some(query) = strip_prefix(query, &["tdsearch:"]) else {
            return Ok(None);
        };

        let mut wanted = Vec::new();

        if types.track {
            wanted.push("TRACKS");
        }

        if types.album {
            wanted.push("ALBUMS");
        }

        if types.artist {
            wanted.push("ARTISTS");
        }

        if types.playlist {
            wanted.push("PLAYLISTS");
        }

        let mut result = SearchResult::default();

        if wanted.is_empty() {
            return Ok(Some(result));
        }

        let response = self.get(sources, &format!("/search?query={}&types={}&limit=10", urlencode(query), wanted.join(",")), true).await?;

        if types.track {
            result.tracks = response.pointer("/tracks/items").and_then(Value::as_array).into_iter().flatten().filter_map(tidal_track).collect();
        }

        if types.album {
            result.albums = response
                .pointer("/albums/items")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let name   = item.get("title")?.as_str()?.to_owned();
                    let url    = item.get("url").and_then(Value::as_str).map(str::to_owned);
                    let author = item.pointer("/artist/name").and_then(Value::as_str).map(str::to_owned);
                    let total  = item.get("numberOfTracks").and_then(Value::as_u64).unwrap_or(0);
                    Some(search_collection(name, "album", url, cover(item.get("cover").and_then(Value::as_str)), author, total))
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
                    let url  = item.get("url").and_then(Value::as_str).map(str::to_owned);
                    Some(search_collection(name.clone(), "artist", url, cover(item.get("picture").and_then(Value::as_str)), Some(name), 0))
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
                    let name   = item.get("title")?.as_str()?.to_owned();
                    let url    = item.get("url").and_then(Value::as_str).map(str::to_owned);
                    let author = item.pointer("/creator/name").and_then(Value::as_str).map(str::to_owned);
                    let total  = item.get("numberOfTracks").and_then(Value::as_u64).unwrap_or(0);
                    Some(search_collection(name, "playlist", url, cover(item.get("squareImage").and_then(Value::as_str)), author, total))
                })
                .collect();
        }

        Ok(Some(result))
    }

    fn plugin_info(&self, track: &DecodedTrack) -> JsonObject {
        MirrorExtras::decode(&track.source_data).plugin_info()
    }
}
