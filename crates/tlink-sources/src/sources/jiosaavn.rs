use async_trait::async_trait;
use regex::Regex;
use serde_json::{Map, Value};
use tlink_protocol::{DecodedTrack, JsonObject, LoadResult, Playlist, PlaylistInfo, Track, TrackInfo};

use super::deezer::urlencode;
use super::mirror::{MirrorExtras, mirror_track, open_mirrored};
use super::search_collection;
use crate::{OpenedStream, SearchResult, SearchTypes, SourceError, SourceManager, Sources, strip_prefix};

const API: &str = "https://www.jiosaavn.com/api.php";

pub struct JioSaavnSource {
    link: Regex,
}

impl Default for JioSaavnSource {
    fn default() -> Self {
        Self::new()
    }
}

impl JioSaavnSource {
    pub fn new() -> Self {
        Self {
            link: Regex::new(r"^https?://(?:www\.)?jiosaavn\.com/(song|album|featured|s/playlist|artist)/(?:[^/]+/)*([^/?#]+)").expect("static regex"),
        }
    }

    async fn get(&self, sources: &Sources, query: &str, is_search: bool) -> Result<Value, SourceError> {
        let url      = format!("{API}?{query}&_format=json&_marker=0&api_version=4&ctx=web6dot0");
        let response = sources.http.send(is_search, |client| client.get(&url).send()).await?;
        let status   = response.status();
        let body     = response.text().await?;

        if !status.is_success() {
            return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(300).collect() });
        }

        Ok(serde_json::from_str(&body)?)
    }
}

fn clean_entities(raw: &str) -> String {
    raw.replace("&quot;", "\"").replace("&amp;", "&").replace("&#039;", "'").replace("&apos;", "'")
}

fn saavn_track(item: &Value) -> Option<Track> {
    let id    = item.get("id")?.as_str()?.to_owned();
    let title = clean_entities(item.get("title").or_else(|| item.get("song")).and_then(Value::as_str)?);

    let author = item
        .pointer("/more_info/artistMap/primary_artists")
        .and_then(Value::as_array)
        .map(|artists| artists.iter().filter_map(|artist| artist.get("name").and_then(Value::as_str)).collect::<Vec<_>>().join(", "))
        .filter(|author| !author.is_empty())
        .or_else(|| item.get("subtitle").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| "Unknown artist".into());

    let duration_secs = item
        .pointer("/more_info/duration")
        .or_else(|| item.get("duration"))
        .and_then(|value| value.as_str().and_then(|raw| raw.parse::<u64>().ok()).or_else(|| value.as_u64()))?;

    let artwork = item.get("image").and_then(Value::as_str).map(|url| url.replace("150x150", "500x500").replace("50x50", "500x500"));

    let info = TrackInfo {
        identifier:  id,
        is_seekable: true,
        author:      clean_entities(&author),
        length:      duration_secs * 1_000,
        is_stream:   false,
        position:    0,
        title,
        uri:         item.get("perma_url").and_then(Value::as_str).map(str::to_owned),
        artwork_url: artwork,
        isrc:        None,
        source_name: "jiosaavn".into(),
    };

    let extras = MirrorExtras {
        album_name:         item.pointer("/more_info/album").and_then(Value::as_str).map(clean_entities),
        album_url:          item.pointer("/more_info/album_url").and_then(Value::as_str).map(str::to_owned),
        artist_url:         None,
        artist_artwork_url: None,
        preview_url:        item.pointer("/more_info/vlink").and_then(Value::as_str).map(str::to_owned),
        is_preview:         false,
    };

    Some(mirror_track(info, &extras))
}

#[async_trait]
impl SourceManager for JioSaavnSource {
    fn name(&self) -> &'static str {
        "jiosaavn"
    }

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        if let Some(query) = strip_prefix(identifier, &["jssearch:"]) {
            let response = self.get(sources, &format!("__call=search.getResults&q={}&p=1&n=20", urlencode(query)), true).await?;
            let tracks: Vec<Track> = response.get("results").and_then(Value::as_array).into_iter().flatten().filter_map(saavn_track).collect();
            return Ok(Some(if tracks.is_empty() { LoadResult::Empty(None) } else { LoadResult::Search(tracks) }));
        }

        let Some(captures) = self.link.captures(identifier) else {
            return Ok(None);
        };

        let raw_kind = &captures[1];
        let token    = &captures[2];

        let api_type = match raw_kind {
            "song" => "song",
            "album" => "album",
            "artist" => "artist",
            _ => "playlist",
        };

        let response = self.get(sources, &format!("__call=webapi.get&token={}&type={api_type}", urlencode(token)), false).await?;

        if api_type == "song" {
            let track = response.pointer("/songs/0").and_then(saavn_track);
            return Ok(Some(track.map(LoadResult::Track).unwrap_or(LoadResult::Empty(None))));
        }

        let list_value = response.get("list").or_else(|| response.get("topSongs")).and_then(Value::as_array);
        let tracks: Vec<Track> = list_value.into_iter().flatten().filter_map(saavn_track).collect();

        if tracks.is_empty() {
            return Ok(Some(LoadResult::Empty(None)));
        }

        let name = clean_entities(response.get("title").or_else(|| response.get("name")).and_then(Value::as_str).unwrap_or("JioSaavn"));

        let mut plugin_info = Map::new();
        plugin_info.insert("type".into(), api_type.into());
        plugin_info.insert("url".into(), identifier.into());
        plugin_info.insert("artworkUrl".into(), response.get("image").cloned().unwrap_or(Value::Null));
        plugin_info.insert("totalTracks".into(), tracks.len().into());
        Ok(Some(LoadResult::Playlist(Playlist { info: PlaylistInfo { name, selected_track: -1 }, plugin_info, tracks })))
    }

    async fn open(&self, sources: &Sources, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError> {
        open_mirrored(sources, track, start_ms).await
    }

    async fn search(&self, sources: &Sources, query: &str, types: SearchTypes) -> Result<Option<SearchResult>, SourceError> {
        let Some(query) = strip_prefix(query, &["jssearch:"]) else {
            return Ok(None);
        };

        let encoded    = urlencode(query);
        let mut result = SearchResult::default();

        if types.track {
            let response  = self.get(sources, &format!("__call=search.getResults&q={encoded}&p=1&n=10"), true).await?;
            result.tracks = response.get("results").and_then(Value::as_array).into_iter().flatten().filter_map(saavn_track).collect();
        }

        if types.album {
            let response  = self.get(sources, &format!("__call=search.getAlbumResults&q={encoded}&p=1&n=10"), true).await?;
            result.albums = response
                .get("results")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let name    = clean_entities(item.get("title")?.as_str()?);
                    let url     = item.get("perma_url").and_then(Value::as_str).map(str::to_owned);
                    let artwork = item.get("image").and_then(Value::as_str).map(|url| url.replace("150x150", "500x500"));
                    let author  = item.get("subtitle").and_then(Value::as_str).map(clean_entities);
                    Some(search_collection(name, "album", url, artwork, author, 0))
                })
                .collect();
        }

        if types.artist {
            let response   = self.get(sources, &format!("__call=search.getArtistResults&q={encoded}&p=1&n=10"), true).await?;
            result.artists = response
                .get("results")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let name    = clean_entities(item.get("name")?.as_str()?);
                    let url     = item.get("perma_url").and_then(Value::as_str).map(str::to_owned);
                    let artwork = item.get("image").and_then(Value::as_str).map(|url| url.replace("150x150", "500x500"));
                    Some(search_collection(name.clone(), "artist", url, artwork, Some(name), 0))
                })
                .collect();
        }

        if types.playlist {
            let response     = self.get(sources, &format!("__call=search.getPlaylistResults&q={encoded}&p=1&n=10"), true).await?;
            result.playlists = response
                .get("results")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let name    = clean_entities(item.get("title")?.as_str()?);
                    let url     = item.get("perma_url").and_then(Value::as_str).map(str::to_owned);
                    let artwork = item.get("image").and_then(Value::as_str).map(|url| url.replace("150x150", "500x500"));
                    let author  = item.get("subtitle").and_then(Value::as_str).map(clean_entities);
                    Some(search_collection(name, "playlist", url, artwork, author, 0))
                })
                .collect();
        }

        Ok(Some(result))
    }

    fn plugin_info(&self, track: &DecodedTrack) -> JsonObject {
        MirrorExtras::decode(&track.source_data).plugin_info()
    }
}
