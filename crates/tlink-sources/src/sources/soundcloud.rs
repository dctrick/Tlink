use async_trait::async_trait;
use regex::Regex;
use serde_json::{Map, Value};
use tlink_audio::MediaInput;
use tlink_protocol::{DecodedTrack, LoadResult, Playlist, PlaylistInfo, Track, TrackInfo};
use tokio::sync::Mutex;

use super::deezer::urlencode;
use crate::stream::{HlsStream, HttpRequestSpec, HttpStream};
use crate::{OpenedStream, SourceError, SourceManager, Sources, make_track, strip_prefix};

const API: &str = "https://api-v2.soundcloud.com";

pub struct SoundCloudSource {
    search_enabled:  bool,
    filter_previews: bool,
    client_id:       Mutex<Option<String>>,
    link:            Regex,
    script:          Regex,
    client_regex:    Regex,
}

impl SoundCloudSource {
    pub fn new(search_enabled: bool, filter_previews: bool) -> Self {
        Self {
            search_enabled,
            filter_previews,
            client_id:    Mutex::new(None),
            link:         Regex::new(r"^https?://(?:www\.|m\.)?(?:soundcloud\.com|on\.soundcloud\.com)/").expect("static regex"),
            script:       Regex::new(r#"https://a-v2\.sndcdn\.com/assets/[A-Za-z0-9_.-]+\.js"#).expect("static regex"),
            client_regex: Regex::new(r#"client_id\s*[:=]\s*"([A-Za-z0-9]{32})""#).expect("static regex"),
        }
    }

    async fn client_id(&self, sources: &Sources, refresh: bool) -> Result<String, SourceError> {
        let mut slot = self.client_id.lock().await;

        if !refresh && let Some(id) = slot.as_ref() {
            return Ok(id.clone());
        }

        let page = sources.http.send(false, |client| client.get("https://soundcloud.com").send()).await?.text().await?;
        let scripts: Vec<String> = self.script.find_iter(&page).map(|found| found.as_str().to_owned()).collect();

        for script in scripts.iter().rev() {
            let body = sources.http.send(false, |client| client.get(script).send()).await?.text().await?;

            if let Some(captures) = self.client_regex.captures(&body) {
                let id = captures[1].to_owned();
                *slot  = Some(id.clone());
                return Ok(id);
            }
        }

        Err(SourceError::Parse(format!("soundcloud client_id not found in {} scripts", scripts.len())))
    }

    async fn api(&self, sources: &Sources, path_and_query: &str, is_search: bool) -> Result<Value, SourceError> {
        for attempt in 0..2 {
            let id        = self.client_id(sources, attempt > 0).await?;
            let separator = if path_and_query.contains('?') { '&' } else { '?' };
            let url       = if path_and_query.starts_with("http") { format!("{path_and_query}{separator}client_id={id}") } else { format!("{API}{path_and_query}{separator}client_id={id}") };
            let response  = sources.http.send(is_search, |client| client.get(&url).send()).await?;
            let status    = response.status();
            let body      = response.text().await?;

            if (status.as_u16() == 401 || status.as_u16() == 403) && attempt == 0 {
                continue;
            }

            if status.as_u16() == 404 {
                return Err(SourceError::Unavailable("soundcloud item not found".into()));
            }

            if !status.is_success() {
                return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(300).collect() });
            }

            return Ok(serde_json::from_str(&body)?);
        }

        Err(SourceError::Unavailable("soundcloud rejected the client id".into()))
    }

    fn track(&self, item: &Value) -> Option<Track> {
        let preview = item.get("policy").and_then(Value::as_str) == Some("SNIP");

        if preview && self.filter_previews {
            return None;
        }

        let artwork = item
            .get("artwork_url")
            .and_then(Value::as_str)
            .or_else(|| item.pointer("/user/avatar_url").and_then(Value::as_str))
            .map(|url| url.replace("-large.", "-t500x500."));

        let length = if preview {
            item.get("full_duration").and_then(Value::as_u64).map(|_| 30_000)
        } else {
            item.get("duration").and_then(Value::as_u64)
        };

        let info = TrackInfo {
            identifier:  item.get("id")?.as_u64()?.to_string(),
            is_seekable: true,
            author:      item.pointer("/user/username")?.as_str()?.to_owned(),
            length:      length?,
            is_stream:   false,
            position:    0,
            title:       item.get("title")?.as_str()?.to_owned(),
            uri:         item.get("permalink_url").and_then(Value::as_str).map(str::to_owned),
            artwork_url: artwork,
            isrc:        item.pointer("/publisher_metadata/isrc").and_then(Value::as_str).map(str::to_owned),
            source_name: "soundcloud".into(),
        };

        Some(make_track(info, &[]))
    }

    async fn playlist_tracks(&self, sources: &Sources, items: &[Value]) -> Result<Vec<Track>, SourceError> {
        let mut full: Vec<Value> = Vec::with_capacity(items.len());
        let missing: Vec<u64>    = items.iter().filter(|item| item.get("title").is_none()).filter_map(|item| item.get("id").and_then(Value::as_u64)).collect();
        let mut fetched          = Map::new();

        for chunk in missing.chunks(50) {
            let ids      = chunk.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
            let response = self.api(sources, &format!("/tracks?ids={ids}"), false).await?;

            for track in response.as_array().into_iter().flatten() {
                if let Some(id) = track.get("id").and_then(Value::as_u64) {
                    fetched.insert(id.to_string(), track.clone());
                }
            }
        }

        for item in items {
            match item.get("title") {
                Some(_) => full.push(item.clone()),
                None => {
                    let id = item.get("id").and_then(Value::as_u64).map(|id| id.to_string());

                    if let Some(track) = id.and_then(|id| fetched.get(&id)) {
                        full.push(track.clone());
                    }
                }
            }
        }

        Ok(full.iter().filter_map(|item| self.track(item)).collect())
    }
}

#[async_trait]
impl SourceManager for SoundCloudSource {
    fn name(&self) -> &'static str {
        "soundcloud"
    }

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        if let Some(query) = strip_prefix(identifier, &["scsearch:"]) {
            if !self.search_enabled {
                return Ok(None);
            }

            let response = self.api(sources, &format!("/search/tracks?q={}&limit=20", urlencode(query)), true).await?;
            let tracks: Vec<Track> = response.get("collection").and_then(Value::as_array).into_iter().flatten().filter_map(|item| self.track(item)).collect();
            return Ok(Some(if tracks.is_empty() { LoadResult::Empty(None) } else { LoadResult::Search(tracks) }));
        }

        if !self.link.is_match(identifier) {
            return Ok(None);
        }

        let resolved = self.api(sources, &format!("/resolve?url={}", urlencode(identifier)), false).await?;

        let result = match resolved.get("kind").and_then(Value::as_str) {
            Some("track") => self.track(&resolved).map(LoadResult::Track).unwrap_or(LoadResult::Empty(None)),
            Some("playlist") => {
                let items  = resolved.get("tracks").and_then(Value::as_array).cloned().unwrap_or_default();
                let tracks = self.playlist_tracks(sources, &items).await?;
                let name   = resolved.get("title").and_then(Value::as_str).unwrap_or("SoundCloud playlist").to_owned();
                LoadResult::Playlist(Playlist { info: PlaylistInfo { name, selected_track: -1 }, plugin_info: Map::new(), tracks })
            }
            Some("user") => {
                let id       = resolved.get("id").and_then(Value::as_u64).ok_or_else(|| SourceError::Parse("soundcloud user without id".into()))?;
                let response = self.api(sources, &format!("/users/{id}/tracks?limit=50"), false).await?;
                let tracks   = response.get("collection").and_then(Value::as_array).into_iter().flatten().filter_map(|item| self.track(item)).collect();
                let name     = resolved.get("username").and_then(Value::as_str).unwrap_or("SoundCloud user").to_owned();
                LoadResult::Playlist(Playlist { info: PlaylistInfo { name, selected_track: -1 }, plugin_info: Map::new(), tracks })
            }
            _ => LoadResult::Empty(None),
        };

        Ok(Some(result))
    }

    async fn open(&self, sources: &Sources, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError> {
        let item = if track.info.identifier.chars().all(|character| character.is_ascii_digit()) {
            self.api(sources, &format!("/tracks/{}", track.info.identifier), false).await?
        } else {
            let uri = track.info.uri.as_deref().ok_or_else(|| SourceError::Unavailable("soundcloud track without uri".into()))?;
            self.api(sources, &format!("/resolve?url={}", urlencode(uri)), false).await?
        };

        let transcodings = item.pointer("/media/transcodings").and_then(Value::as_array).ok_or_else(|| SourceError::Unavailable("soundcloud track has no transcodings".into()))?;

        let rank = |transcoding: &Value| {
            let protocol = transcoding.pointer("/format/protocol").and_then(Value::as_str).unwrap_or_default();
            let mime     = transcoding.pointer("/format/mime_type").and_then(Value::as_str).unwrap_or_default();

            match (protocol, mime) {
                ("progressive", _) => 0,
                ("hls", mime) if mime.contains("mpeg") => 1,
                ("hls", mime) if mime.contains("ogg") => 2,
                ("hls", _) => 3,
                _ => 9,
            }
        };

        let mut candidates: Vec<&Value> = transcodings
            .iter()
            .filter(|transcoding| transcoding.get("url").is_some() && !transcoding.pointer("/format/protocol").and_then(Value::as_str).is_some_and(|protocol| protocol.contains("encrypted")))
            .collect();

        candidates.sort_by_key(|transcoding| rank(transcoding));

        if candidates.is_empty() {
            return Err(SourceError::Unavailable("soundcloud track has no playable transcoding".into()));
        }

        let authorization = item.get("track_authorization").and_then(Value::as_str);
        let mut last_err  = None;

        for transcoding in candidates {
            let base   = transcoding["url"].as_str().expect("filtered on url");
            let lookup = match authorization {
                Some(authorization) => {
                    let separator = if base.contains('?') { '&' } else { '?' };
                    format!("{base}{separator}track_authorization={authorization}")
                }
                None => base.to_owned(),
            };

            let resolved = match self.api(sources, &lookup, false).await {
                Ok(resolved) => resolved,
                Err(error) => {
                    last_err = Some(error);
                    continue;
                }
            };

            let url  = resolved.get("url").and_then(Value::as_str).ok_or_else(|| SourceError::Parse(format!("soundcloud stream lookup: {resolved}")))?.to_owned();
            let mime = transcoding.pointer("/format/mime_type").and_then(Value::as_str).unwrap_or("audio/mpeg").to_owned();
            let ext  = if mime.contains("ogg") { "ogg" } else if mime.contains("mp4") || mime.contains("aac") { "m4a" } else { "mp3" };

            if transcoding.pointer("/format/protocol").and_then(Value::as_str) == Some("progressive") {
                let (stream, _) = HttpStream::open(sources.http.clone(), HttpRequestSpec::new(url), 0).await?;
                return Ok(OpenedStream { input: MediaInput { source: Box::new(stream), extension: Some(ext.into()), mime: Some(mime) }, starts_at_ms: 0 });
            }

            let (stream, starts_at_ms) = HlsStream::open(sources.http.clone(), url, start_ms).await?;
            return Ok(OpenedStream { input: MediaInput { source: Box::new(stream), extension: Some(ext.into()), mime: None }, starts_at_ms });
        }

        Err(last_err.unwrap_or_else(|| SourceError::Unavailable("soundcloud track has no playable stream".into())))
    }
}
