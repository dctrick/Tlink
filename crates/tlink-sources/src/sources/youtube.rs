use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderValue, USER_AGENT};
use serde_json::{Map, Value, json};
use tlink_audio::MediaInput;
use tlink_protocol::{DecodedTrack, LoadResult, Playlist, PlaylistInfo, Track, TrackInfo};
use tokio::sync::Mutex;
use tracing::{debug, warn};
use url::Url;

use super::deezer::urlencode;
use super::search_collection;
use crate::stream::{HlsStream, HttpRequestSpec, HttpStream, ProcessStream};
use crate::{OpenedStream, SearchResult, SearchText, SearchTypes, SourceError, SourceManager, Sources, make_track, strip_prefix};

const WEB_VERSION: &str       = "2.20251120.01.00";
const REMIX_VERSION: &str     = "1.20251117.01.00";
const SEARCH_VIDEOS: &str     = "EgIQAQ%3D%3D";
const SEARCH_SONGS: &str      = "EgWKAQIIAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D";
const STREAM_WINDOW: u64      = 1024 * 1024;
const AUDIO_PRIORITY: [u64; 6] = [251, 250, 249, 140, 141, 139];
const VISITOR_LIFETIME: Duration = Duration::from_secs(3_600);

#[derive(Debug, Clone)]
pub struct YoutubeConfig {
    pub clients:             Vec<String>,
    pub search_enabled:      bool,
    pub playlist_page_limit: u32,
    pub allow_direct_ids:    bool,
    pub po_token:            Option<String>,
    pub visitor_data:        Option<String>,
    pub pot_provider:        Option<String>,
    pub ytdlp:               Option<YtdlpConfig>,
}

#[derive(Debug, Clone)]
pub struct YtdlpConfig {
    pub path:       String,
    pub extra_args: Vec<String>,
}

const YTDLP_FORMAT: &str          = "bestaudio[ext=webm]/bestaudio/best";
const NATIVE_RETRY_AFTER: Duration = Duration::from_secs(600);

struct Profile {
    name:       &'static str,
    id:         u32,
    version:    &'static str,
    user_agent: &'static str,
    extra:      fn() -> Value,
}

const PROFILES: [Profile; 3] = [
    Profile {
        name:       "ANDROID_VR",
        id:         28,
        version:    "1.65.10",
        user_agent: "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
        extra:      || json!({ "androidSdkVersion": 32, "osName": "Android", "osVersion": "12L", "deviceMake": "Oculus", "deviceModel": "Quest 3" }),
    },
    Profile {
        name:       "IOS",
        id:         5,
        version:    "20.10.4",
        user_agent: "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
        extra:      || json!({ "deviceMake": "Apple", "deviceModel": "iPhone16,2", "osName": "iPhone", "osVersion": "18.3.2.22D82" }),
    },
    Profile {
        name:       "ANDROID",
        id:         3,
        version:    "20.10.38",
        user_agent: "com.google.android.youtube/20.10.38 (Linux; U; Android 14) gzip",
        extra:      || json!({ "androidSdkVersion": 34, "osName": "Android", "osVersion": "14" }),
    },
];

struct ClientSlot {
    profile:  &'static Profile,
    failures: AtomicU32,
}

pub struct YoutubeSource {
    config:   YoutubeConfig,
    clients:  Vec<ClientSlot>,
    id_regex: Regex,
    visitor:  Mutex<Option<(String, Instant)>>,
    pot:      Mutex<Option<(String, String, Instant)>>,
    native_capped: Mutex<Option<Instant>>,
}

impl YoutubeSource {
    pub fn new(config: YoutubeConfig) -> Result<Self, SourceError> {
        let mut clients = Vec::new();

        for name in &config.clients {
            match PROFILES.iter().find(|profile| profile.name.eq_ignore_ascii_case(name)) {
                Some(profile) => clients.push(ClientSlot { profile, failures: AtomicU32::new(0) }),
                None => warn!(client = name, "youtube client is not supported by tlink, skipping"),
            }
        }

        if clients.is_empty() {
            return Err(SourceError::Parse(format!("no supported youtube clients in {:?}; supported: ANDROID_VR, IOS, ANDROID", config.clients)));
        }

        Ok(Self {
            config,
            clients,
            id_regex: Regex::new("^[A-Za-z0-9_-]{11}$").expect("static regex"),
            visitor:  Mutex::new(None),
            pot:      Mutex::new(None),
            native_capped: Mutex::new(None),
        })
    }

    async fn po_token(&self, sources: &Sources, visitor: &str) -> Result<Option<String>, SourceError> {
        if let Some(token) = &self.config.po_token {
            return Ok(Some(token.clone()));
        }

        let Some(provider) = &self.config.pot_provider else {
            return Ok(None);
        };

        let mut slot = self.pot.lock().await;

        if let Some((binding, token, fetched)) = slot.as_ref()
            && binding == visitor
            && fetched.elapsed() < Duration::from_secs(6 * 3_600)
        {
            return Ok(Some(token.clone()));
        }

        let response = sources
            .http
            .default_client()
            .post(format!("{}/get_pot", provider.trim_end_matches('/')))
            .json(&json!({ "content_binding": visitor }))
            .send()
            .await?;

        let value = json_response(response).await?;
        let token = value
            .get("poToken")
            .or_else(|| value.get("po_token"))
            .and_then(Value::as_str)
            .ok_or_else(|| SourceError::Parse(format!("po token provider response without token: {}", truncate(&value))))?
            .to_owned();

        *slot = Some((visitor.to_owned(), token.clone(), Instant::now()));
        Ok(Some(token))
    }

    async fn visitor_data(&self, sources: &Sources, refresh: bool) -> Result<String, SourceError> {
        if let Some(visitor) = &self.config.visitor_data {
            return Ok(visitor.clone());
        }

        let mut slot = self.visitor.lock().await;

        if !refresh
            && let Some((visitor, fetched)) = slot.as_ref()
            && fetched.elapsed() < VISITOR_LIFETIME
        {
            return Ok(visitor.clone());
        }

        let body     = json!({ "context": { "client": { "clientName": "WEB", "clientVersion": WEB_VERSION } } });
        let response = sources
            .http
            .send(false, |client| client.post("https://www.youtube.com/youtubei/v1/visitor_id?prettyPrint=false").json(&body).send())
            .await?;

        let value   = json_response(response).await?;
        let visitor = value
            .pointer("/responseContext/visitorData")
            .and_then(Value::as_str)
            .ok_or_else(|| SourceError::Parse(format!("visitor_id response without visitorData: {}", truncate(&value))))?
            .to_owned();

        *slot = Some((visitor.clone(), Instant::now()));
        Ok(visitor)
    }

    fn ordered_clients(&self) -> Vec<&ClientSlot> {
        let mut ordered: Vec<&ClientSlot> = self.clients.iter().collect();
        ordered.sort_by_key(|slot| slot.failures.load(Ordering::Relaxed));
        ordered
    }

    async fn player(&self, sources: &Sources, profile: &Profile, video_id: &str) -> Result<Value, SourceError> {
        let response = self.player_request(sources, profile, video_id, false).await?;

        if response.pointer("/playabilityStatus/status").and_then(Value::as_str) == Some("LOGIN_REQUIRED") {
            return self.player_request(sources, profile, video_id, true).await;
        }

        Ok(response)
    }

    async fn player_request(&self, sources: &Sources, profile: &Profile, video_id: &str, refresh_visitor: bool) -> Result<Value, SourceError> {
        let visitor    = self.visitor_data(sources, refresh_visitor).await?;
        let mut client = json!({ "clientName": profile.name, "clientVersion": profile.version, "hl": "en", "gl": "US", "visitorData": visitor });

        if let (Value::Object(target), Value::Object(extra)) = (&mut client, (profile.extra)()) {
            target.extend(extra);
        }

        let mut body = json!({
            "context": { "client": client },
            "videoId": video_id,
            "contentCheckOk": true,
            "racyCheckOk": true,
        });

        if let Some(token) = self.po_token(sources, &visitor).await? {
            body["serviceIntegrityDimensions"] = json!({ "poToken": token });
        }

        let client_id = profile.id.to_string();

        let response = sources
            .http
            .send(false, |http| {
                http.post("https://youtubei.googleapis.com/youtubei/v1/player?prettyPrint=false")
                    .header(USER_AGENT, profile.user_agent)
                    .header("X-YouTube-Client-Name", &client_id)
                    .header("X-YouTube-Client-Version", profile.version)
                    .header("X-Goog-Visitor-Id", visitor.as_str())
                    .json(&body)
                    .send()
            })
            .await?;

        json_response(response).await
    }

    async fn innertube(&self, sources: &Sources, endpoint: &str, music: bool, mut body: Value) -> Result<Value, SourceError> {
        let (name, version, host) = if music {
            ("WEB_REMIX", REMIX_VERSION, "https://music.youtube.com")
        } else {
            ("WEB", WEB_VERSION, "https://www.youtube.com")
        };

        let visitor     = self.visitor_data(sources, false).await?;
        body["context"] = json!({ "client": { "clientName": name, "clientVersion": version, "hl": "en", "gl": "US", "visitorData": visitor } });
        let url         = format!("{host}/youtubei/v1/{endpoint}?prettyPrint=false");

        let response = sources
            .http
            .send(endpoint == "search", |http| {
                http.post(&url).header("Origin", host).header("X-Goog-Visitor-Id", visitor.as_str()).json(&body).send()
            })
            .await?;

        json_response(response).await
    }

    async fn load_video(&self, sources: &Sources, video_id: &str) -> Result<LoadResult, SourceError> {
        let mut last_error = None;

        for slot in self.ordered_clients() {
            let response = match self.player(sources, slot.profile, video_id).await {
                Ok(response) => response,
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };

            let status = response.pointer("/playabilityStatus/status").and_then(Value::as_str);

            if status == Some("OK") || response.get("videoDetails").is_some() && status != Some("ERROR") {
                let details = response.get("videoDetails").ok_or_else(|| SourceError::Parse(format!("player response has no videoDetails: {}", truncate(&response))))?;
                return Ok(LoadResult::Track(video_track(details)?));
            }

            let reason = playability_reason(&response);

            if status == Some("ERROR") {
                return Err(SourceError::Unavailable(reason));
            }

            last_error = Some(SourceError::Unavailable(reason));
        }

        Err(last_error.unwrap_or_else(|| SourceError::Unavailable("no youtube client could load the video".into())))
    }

    async fn search(&self, sources: &Sources, query: &str, music: bool) -> Result<LoadResult, SourceError> {
        let params   = if music { SEARCH_SONGS } else { SEARCH_VIDEOS };
        let response = self.innertube(sources, "search", music, json!({ "query": query, "params": params })).await?;

        let tracks: Vec<Track> = if music {
            find_all(&response, "musicResponsiveListItemRenderer").into_iter().filter_map(music_item_track).collect()
        } else {
            find_all(&response, "videoRenderer").into_iter().filter_map(search_item_track).collect()
        };

        if tracks.is_empty() {
            return Ok(LoadResult::Empty(None));
        }

        Ok(LoadResult::Search(tracks))
    }

    async fn load_playlist(&self, sources: &Sources, list_id: &str, selected: Option<&str>) -> Result<LoadResult, SourceError> {
        let mut response = self.innertube(sources, "browse", false, json!({ "browseId": format!("VL{list_id}") })).await?;
        let name         = playlist_title(&response).ok_or_else(|| SourceError::Unavailable("playlist not found or private".into()))?;
        let mut tracks   = Vec::new();
        let mut pages    = 0;

        loop {
            tracks.extend(find_all(&response, "lockupViewModel").into_iter().filter_map(lockup_track));
            tracks.extend(find_all(&response, "playlistVideoRenderer").into_iter().filter_map(search_item_track));
            pages += 1;

            let token = find_all(&response, "continuationCommand")
                .into_iter()
                .find_map(|command| command.get("token").and_then(Value::as_str).map(str::to_owned));

            let Some(token) = token else {
                break;
            };

            if pages >= self.config.playlist_page_limit {
                break;
            }

            response = self.innertube(sources, "browse", false, json!({ "continuation": token })).await?;
        }

        Ok(LoadResult::Playlist(playlist(name, tracks, selected)))
    }

    async fn load_mix(&self, sources: &Sources, list_id: &str, video_id: Option<&str>) -> Result<LoadResult, SourceError> {
        let mut body = json!({ "playlistId": list_id });

        if let Some(video_id) = video_id {
            body["videoId"] = json!(video_id);
        }

        let response = self.innertube(sources, "next", false, body).await?;
        let tracks: Vec<Track> = find_all(&response, "playlistPanelVideoRenderer").into_iter().filter_map(search_item_track).collect();

        if tracks.is_empty() {
            return Ok(LoadResult::Empty(None));
        }

        let name = response
            .pointer("/contents/twoColumnWatchNextResults/playlist/playlist/title")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Mix - {}", tracks[0].info.title));

        Ok(LoadResult::Playlist(playlist(name, tracks, video_id)))
    }

    async fn load_music_browse(&self, sources: &Sources, browse_id: &str) -> Result<LoadResult, SourceError> {
        let response = self.innertube(sources, "browse", true, json!({ "browseId": browse_id })).await?;

        let name = ["musicResponsiveHeaderRenderer", "musicImmersiveHeaderRenderer", "musicVisualHeaderRenderer", "musicDetailHeaderRenderer"]
            .into_iter()
            .find_map(|key| find_all(&response, key).into_iter().find_map(|header| text(header.get("title"))))
            .unwrap_or_else(|| "YouTube Music".into());

        let header_author = find_all(&response, "musicResponsiveHeaderRenderer")
            .into_iter()
            .find_map(|header| text(header.get("straplineTextOne")));

        let mut tracks: Vec<Track> = find_all(&response, "musicResponsiveListItemRenderer").into_iter().filter_map(music_item_track).collect();

        if let Some(author) = header_author.filter(|author| !author.is_empty()) {
            for track in &mut tracks {
                if track.info.author.is_empty() || track.info.author.contains(':') {
                    track.info.author = author.clone();
                }
            }
        }

        if tracks.is_empty() {
            return Ok(LoadResult::Empty(None));
        }

        Ok(LoadResult::Playlist(playlist(name, tracks, None)))
    }
}

#[async_trait]
impl SourceManager for YoutubeSource {
    fn name(&self) -> &'static str {
        "youtube"
    }

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        if let Some(query) = strip_prefix(identifier, &["ytsearch:"]) {
            if !self.config.search_enabled {
                return Ok(None);
            }

            return self.search(sources, query, false).await.map(Some);
        }

        if let Some(query) = strip_prefix(identifier, &["ytmsearch:"]) {
            if !self.config.search_enabled {
                return Ok(None);
            }

            return self.search(sources, query, true).await.map(Some);
        }

        if self.config.allow_direct_ids && self.id_regex.is_match(identifier) {
            return self.load_video(sources, identifier).await.map(Some);
        }

        let Some(link) = parse_link(identifier) else {
            return Ok(None);
        };

        if let Some(browse_id) = link.browse {
            return self.load_music_browse(sources, &browse_id).await.map(Some);
        }

        let result = match (link.video, link.list) {
            (video, Some(list)) if list.starts_with("RD") => self.load_mix(sources, &list, video.as_deref()).await?,
            (video, Some(list)) => match self.load_playlist(sources, &list, video.as_deref()).await {
                Ok(result) => result,
                Err(error) if video.is_some() => {
                    debug!(%error, "playlist failed, falling back to the video");
                    self.load_video(sources, video.as_deref().expect("checked above")).await?
                }
                Err(error) => return Err(error),
            },
            (Some(video), None) => self.load_video(sources, &video).await?,
            (None, None) => return Ok(None),
        };

        Ok(Some(result))
    }

    async fn open(&self, sources: &Sources, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError> {
        let mut last_error = None;
        let skip_native    = self.config.ytdlp.is_some() && !track.info.is_stream && self.native_capped.lock().await.is_some_and(|since| since.elapsed() < NATIVE_RETRY_AFTER);

        for slot in self.ordered_clients().into_iter().filter(|_| !skip_native) {
            match self.open_with(sources, slot.profile, track, start_ms).await {
                Ok(stream) => {
                    slot.failures.store(0, Ordering::Relaxed);
                    return Ok(stream);
                }
                Err(error) => {
                    slot.failures.fetch_add(1, Ordering::Relaxed);
                    warn!(client = slot.profile.name, video = track.info.identifier, %error, "youtube client failed");
                    last_error = Some(error);
                }
            }
        }

        if let Some(ytdlp) = &self.config.ytdlp
            && !track.info.is_stream
        {
            if !skip_native {
                *self.native_capped.lock().await = Some(Instant::now());
            }

            return open_ytdlp(ytdlp.clone(), &track.info.identifier).await;
        }

        Err(last_error.unwrap_or_else(|| SourceError::Unavailable("no youtube client could play the video".into())))
    }

    async fn search(&self, sources: &Sources, query: &str, types: SearchTypes) -> Result<Option<SearchResult>, SourceError> {
        let (query, music) = if let Some(query) = strip_prefix(query, &["ytsearch:"]) {
            (query, false)
        } else if let Some(query) = strip_prefix(query, &["ytmsearch:"]) {
            (query, true)
        } else {
            return Ok(None);
        };

        if !self.config.search_enabled {
            return Ok(None);
        }

        let mut result = SearchResult::default();

        if types.track || types.album || types.artist || types.playlist {
            let response = self.innertube(sources, "search", music, json!({ "query": query })).await?;

            if types.track {
                result.tracks = if music {
                    find_all(&response, "musicResponsiveListItemRenderer").into_iter().filter_map(music_item_track).collect()
                } else {
                    let mut tracks: Vec<Track> = find_all(&response, "videoRenderer").into_iter().filter_map(search_item_track).collect();
                    tracks.extend(find_all(&response, "lockupViewModel").into_iter().filter_map(lockup_track));
                    tracks
                };
            }

            if types.playlist {
                result.playlists.extend(find_all(&response, "playlistRenderer").into_iter().filter_map(search_playlist));
                result.playlists.extend(find_all(&response, "lockupViewModel").into_iter().filter_map(lockup_playlist));
            }

            if types.artist {
                result.artists.extend(find_all(&response, "channelRenderer").into_iter().filter_map(search_channel));
            }
        }

        if types.text {
            let url      = format!("https://suggestqueries.google.com/complete/search?client=firefox&ds=yt&q={}", urlencode(query));
            let response = sources.http.send(true, |client| client.get(&url).send()).await?;

            if response.status().is_success()
                && let Ok(Value::Array(parts)) = serde_json::from_str::<Value>(&response.text().await?)
                && let Some(suggestions) = parts.get(1).and_then(Value::as_array)
            {
                result.texts = suggestions
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|text| SearchText { text: text.to_owned(), plugin: Map::new() })
                    .collect();
            }
        }

        Ok(Some(result))
    }
}

async fn open_ytdlp(config: YtdlpConfig, video_id: &str) -> Result<OpenedStream, SourceError> {
    let mut args: Vec<String> = ["-f", YTDLP_FORMAT, "--no-playlist", "--no-progress", "--quiet", "--no-warnings", "-o", "-"].map(str::to_owned).to_vec();
    args.extend(config.extra_args);
    args.push("--".into());
    args.push(format!("https://www.youtube.com/watch?v={video_id}"));

    let stream = tokio::task::spawn_blocking(move || {
        let stream = ProcessStream::spawn(&config.path, &args)?;
        stream.wait_for_data()?;
        Ok::<_, SourceError>(stream)
    })
    .await
    .map_err(|error| SourceError::Parse(format!("yt-dlp task failed: {error}")))??;

    debug!(video = video_id, "streaming through yt-dlp");
    Ok(OpenedStream { input: MediaInput { source: Box::new(stream), extension: None, mime: None }, starts_at_ms: 0 })
}

impl YoutubeSource {
    async fn open_with(&self, sources: &Sources, profile: &Profile, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError> {
        let response = self.player(sources, profile, &track.info.identifier).await?;

        if response.pointer("/playabilityStatus/status").and_then(Value::as_str) != Some("OK") {
            return Err(SourceError::Unavailable(playability_reason(&response)));
        }

        let streaming = response.get("streamingData").ok_or_else(|| SourceError::Parse(format!("no streamingData: {}", truncate(&response))))?;
        let live      = response.pointer("/videoDetails/isLive").and_then(Value::as_bool).unwrap_or(false);

        if live && let Some(hls) = streaming.get("hlsManifestUrl").and_then(Value::as_str) {
            let (stream, starts_at_ms) = HlsStream::open(sources.http.clone(), hls.to_owned(), start_ms).await?;
            return Ok(OpenedStream {
                input: MediaInput { source: Box::new(stream), extension: Some("aac".into()), mime: None },
                starts_at_ms,
            });
        }

        let formats = streaming
            .get("adaptiveFormats")
            .and_then(Value::as_array)
            .ok_or_else(|| SourceError::Parse(format!("no adaptiveFormats: {}", truncate(streaming))))?;

        let format = AUDIO_PRIORITY
            .iter()
            .find_map(|itag| formats.iter().find(|format| format.get("itag").and_then(Value::as_u64) == Some(*itag) && format.get("url").is_some()))
            .or_else(|| {
                formats.iter().find(|format| {
                    format.get("url").is_some() && format.get("mimeType").and_then(Value::as_str).is_some_and(|mime| mime.starts_with("audio/"))
                })
            })
            .ok_or_else(|| SourceError::Unavailable(format!("{} returned no direct audio formats", profile.name)))?;

        let visitor = self.visitor_data(sources, false).await?;

        let url = match self.po_token(sources, &visitor).await? {
            Some(token) => format!("{}&pot={token}", format["url"].as_str().expect("filtered on url")),
            None => format["url"].as_str().expect("filtered on url").to_owned(),
        };

        let mime = format.get("mimeType").and_then(Value::as_str).unwrap_or("audio/webm").to_owned();
        let ext  = if mime.contains("webm") { "webm" } else { "m4a" };

        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(profile.user_agent));

        let length = format.get("contentLength").and_then(Value::as_str).and_then(|raw| raw.parse::<u64>().ok());

        if let Some(length) = length
            && length > STREAM_WINDOW
        {
            let range = format!("bytes={}-{}", length - 1024, length - 1);

            let tail = sources
                .http
                .send(false, |client| client.get(&url).headers(headers.clone()).header(reqwest::header::RANGE, &range).send())
                .await?;

            if !tail.status().is_success() {
                return Err(SourceError::Http { status: tail.status().as_u16(), body: format!("{} only serves the first part of this stream; configure plugins.youtube.poToken with visitorData or plugins.youtube.potProvider", profile.name) });
            }
        }

        let spec        = HttpRequestSpec { url, headers, range_window: Some(STREAM_WINDOW) };
        let (stream, _) = HttpStream::open(sources.http.clone(), spec, 0).await?;

        Ok(OpenedStream {
            input:        MediaInput { source: Box::new(stream), extension: Some(ext.into()), mime: mime.split(';').next().map(str::to_owned) },
            starts_at_ms: 0,
        })
    }
}

struct Link {
    video:  Option<String>,
    list:   Option<String>,
    browse: Option<String>,
}

fn parse_link(identifier: &str) -> Option<Link> {
    let url  = Url::parse(identifier).ok()?;
    let host = url.host_str()?.trim_start_matches("www.").trim_start_matches("m.");

    let query = |key: &str| url.query_pairs().find(|(name, _)| name == key).map(|(_, value)| value.into_owned());

    match host {
        "youtu.be" => Some(Link { video: url.path_segments()?.next().map(str::to_owned), list: query("list"), browse: None }),
        "youtube.com" | "music.youtube.com" | "youtube-nocookie.com" => {
            let mut segments = url.path_segments()?;
            let first        = segments.next()?;

            if host == "music.youtube.com" && matches!(first, "browse" | "channel") {
                let id = segments.next().filter(|id| !id.is_empty())?.to_owned();
                return Some(Link { video: None, list: None, browse: Some(id) });
            }

            let video = match first {
                "watch" => query("v"),
                "shorts" | "live" | "embed" | "v" => segments.next().map(str::to_owned),
                "playlist" => None,
                _ => return None,
            };

            Some(Link { video, list: query("list"), browse: None })
        }
        _ => None,
    }
}

async fn json_response(response: reqwest::Response) -> Result<Value, SourceError> {
    let status = response.status();
    let body   = response.text().await?;

    if !status.is_success() {
        return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(300).collect() });
    }

    serde_json::from_str(&body).map_err(|error| SourceError::Parse(format!("{error}: {}", body.chars().take(300).collect::<String>())))
}

fn truncate(value: &Value) -> String {
    value.to_string().chars().take(300).collect()
}

fn playability_reason(response: &Value) -> String {
    let status = response.pointer("/playabilityStatus/status").and_then(Value::as_str).unwrap_or("UNKNOWN");

    match response.pointer("/playabilityStatus/reason").and_then(Value::as_str) {
        Some(reason) => format!("{status}: {reason}"),
        None => status.to_owned(),
    }
}

pub(crate) fn find_all<'a>(value: &'a Value, key: &str) -> Vec<&'a Value> {
    let mut found = Vec::new();
    let mut stack = vec![value];

    while let Some(current) = stack.pop() {
        match current {
            Value::Object(map) => {
                for (name, child) in map {
                    if name == key {
                        found.push(child);
                    } else {
                        stack.push(child);
                    }
                }
            }
            Value::Array(items) => stack.extend(items.iter().rev()),
            _ => {}
        }
    }

    found
}

pub(crate) fn text(value: Option<&Value>) -> Option<String> {
    let value = value?;

    if let Some(simple) = value.get("simpleText").and_then(Value::as_str) {
        return Some(simple.to_owned());
    }

    if let Some(content) = value.get("content").and_then(Value::as_str) {
        return Some(content.to_owned());
    }

    let runs = value.get("runs")?.as_array()?;
    Some(runs.iter().filter_map(|run| run.get("text").and_then(Value::as_str)).collect())
}

pub(crate) fn parse_duration(raw: &str) -> Option<u64> {
    raw.trim().split(':').try_fold(0u64, |total, part| part.trim().parse::<u64>().ok().map(|part| total * 60 + part)).map(|seconds| seconds * 1000)
}

fn artwork(video_id: &str) -> String {
    format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg")
}

fn info(video_id: &str, title: String, author: String, length: Option<u64>, source: &str) -> TrackInfo {
    let is_stream = length.is_none();

    TrackInfo {
        identifier:  video_id.to_owned(),
        is_seekable: !is_stream,
        author,
        length:      length.unwrap_or(i64::MAX as u64),
        is_stream,
        position:    0,
        title,
        uri:         Some(format!("https://www.youtube.com/watch?v={video_id}")),
        artwork_url: Some(artwork(video_id)),
        isrc:        None,
        source_name: source.to_owned(),
    }
}

fn video_track(details: &Value) -> Result<Track, SourceError> {
    let video_id = details.get("videoId").and_then(Value::as_str).ok_or_else(|| SourceError::Parse(format!("videoDetails without videoId: {}", truncate(details))))?;
    let title    = details.get("title").and_then(Value::as_str).unwrap_or("Unknown title").to_owned();
    let author   = details.get("author").and_then(Value::as_str).unwrap_or("Unknown author").to_owned();
    let live     = details.get("isLive").and_then(Value::as_bool).unwrap_or(false);
    let seconds  = details.get("lengthSeconds").and_then(Value::as_str).and_then(|raw| raw.parse::<u64>().ok());
    let length   = if live { None } else { seconds.map(|seconds| seconds * 1000) };
    Ok(make_track(info(video_id, title, author, length, "youtube"), &[]))
}

fn search_item_track(item: &Value) -> Option<Track> {
    let video_id = item.get("videoId")?.as_str()?;
    let title    = text(item.get("title"))?;
    let author   = text(item.get("ownerText")).or_else(|| text(item.get("shortBylineText"))).or_else(|| text(item.get("longBylineText"))).unwrap_or_default();
    let length   = text(item.get("lengthText")).and_then(|raw| parse_duration(&raw)).or_else(|| {
        item.get("lengthSeconds").and_then(Value::as_str).and_then(|raw| raw.parse::<u64>().ok()).map(|seconds| seconds * 1000)
    });
    Some(make_track(info(video_id, title, author, length, "youtube"), &[]))
}

fn lockup_track(item: &Value) -> Option<Track> {
    if item.get("contentType")?.as_str()? != "LOCKUP_CONTENT_TYPE_VIDEO" {
        return None;
    }

    let video_id = item.get("contentId")?.as_str()?;
    let metadata = item.pointer("/metadata/lockupMetadataViewModel")?;
    let title    = text(metadata.get("title"))?;

    let author = find_all(metadata, "metadataParts")
        .into_iter()
        .filter_map(Value::as_array)
        .flatten()
        .find_map(|part| text(part.get("text")))
        .unwrap_or_default();

    let length = find_all(item.get("contentImage")?, "thumbnailBadgeViewModel")
        .into_iter()
        .find_map(|badge| badge.get("text").and_then(Value::as_str).and_then(parse_duration));

    Some(make_track(info(video_id, title, author, length, "youtube"), &[]))
}

fn music_item_track(item: &Value) -> Option<Track> {
    let video_id = item.pointer("/playlistItemData/videoId")?.as_str()?;
    let columns  = item.get("flexColumns")?.as_array()?;
    let title    = text(columns.first()?.pointer("/musicResponsiveListItemFlexColumnRenderer/text"))?;

    let details: Vec<String> = columns
        .get(1)?
        .pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs")?
        .as_array()?
        .iter()
        .filter_map(|run| run.get("text").and_then(Value::as_str))
        .map(str::trim)
        .filter(|part| !part.is_empty() && *part != "•" && *part != "\u{2022}")
        .map(str::to_owned)
        .collect();

    let author = details.first().cloned().unwrap_or_default();
    let length = details.iter().rev().find_map(|part| part.contains(':').then(|| parse_duration(part)).flatten());
    let mut track_info = info(video_id, title, author, length, "youtube");
    track_info.uri     = Some(format!("https://music.youtube.com/watch?v={video_id}"));

    if let Some(thumbnail) = find_all(item.get("thumbnail")?, "thumbnails").into_iter().filter_map(Value::as_array).flatten().last() {
        track_info.artwork_url = thumbnail.get("url").and_then(Value::as_str).map(str::to_owned);
    }

    Some(make_track(track_info, &[]))
}

fn playlist_title(response: &Value) -> Option<String> {
    if let Some(title) = response.pointer("/metadata/playlistMetadataRenderer/title").and_then(Value::as_str) {
        return Some(title.to_owned());
    }

    find_all(response, "pageHeaderRenderer").into_iter().find_map(|header| header.get("pageTitle").and_then(Value::as_str).map(str::to_owned))
}

fn playlist(name: String, tracks: Vec<Track>, selected: Option<&str>) -> Playlist {
    let selected_track = selected
        .and_then(|video| tracks.iter().position(|track| track.info.identifier == video))
        .map(|index| index as i32)
        .unwrap_or(-1);

    Playlist { info: PlaylistInfo { name, selected_track }, plugin_info: Map::new(), tracks }
}

fn normalize_url(url: &str) -> String {
    if url.starts_with("//") { format!("https:{url}") } else { url.to_owned() }
}

fn search_playlist(item: &Value) -> Option<Playlist> {
    let id      = item.get("playlistId")?.as_str()?;
    let title   = text(item.get("title"))?;
    let author  = text(item.get("shortBylineText")).or_else(|| text(item.get("longBylineText")));
    let artwork = find_all(item, "thumbnails")
        .into_iter()
        .filter_map(Value::as_array)
        .flatten()
        .last()
        .and_then(|thumb| thumb.get("url"))
        .and_then(Value::as_str)
        .map(normalize_url);
    let total   = item.get("videoCount").and_then(Value::as_str).and_then(|raw| raw.parse::<u64>().ok()).unwrap_or(0);
    Some(search_collection(title, "playlist", Some(format!("https://www.youtube.com/playlist?list={id}")), artwork, author, total))
}

fn lockup_playlist(item: &Value) -> Option<Playlist> {
    if item.get("contentType")?.as_str()? != "LOCKUP_CONTENT_TYPE_PLAYLIST" {
        return None;
    }

    let id       = item.get("contentId")?.as_str()?;
    let metadata = item.pointer("/metadata/lockupMetadataViewModel")?;
    let title    = text(metadata.get("title"))?;

    let author = find_all(metadata, "metadataParts")
        .into_iter()
        .filter_map(Value::as_array)
        .flatten()
        .find_map(|part| text(part.get("text")));

    let artwork = item
        .get("contentImage")
        .and_then(|image| {
            find_all(image, "sources")
                .into_iter()
                .filter_map(Value::as_array)
                .flatten()
                .last()
                .and_then(|source| source.get("url"))
                .and_then(Value::as_str)
                .map(normalize_url)
        });

    let total = item
        .get("contentImage")
        .and_then(|image| {
            find_all(image, "thumbnailBadgeViewModel")
                .into_iter()
                .find_map(|badge| badge.get("text").and_then(Value::as_str).and_then(|raw| raw.split_whitespace().next()?.parse::<u64>().ok()))
        })
        .unwrap_or(0);

    Some(search_collection(title, "playlist", Some(format!("https://www.youtube.com/playlist?list={id}")), artwork, author, total))
}

fn search_channel(item: &Value) -> Option<Playlist> {
    let id      = item.get("channelId")?.as_str()?;
    let title   = text(item.get("title"))?;
    let artwork = find_all(item, "thumbnails")
        .into_iter()
        .filter_map(Value::as_array)
        .flatten()
        .last()
        .and_then(|thumb| thumb.get("url"))
        .and_then(Value::as_str)
        .map(normalize_url);

    Some(search_collection(title.clone(), "artist", Some(format!("https://www.youtube.com/channel/{id}")), artwork, Some(title), 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_links() {
        let link = parse_link("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PL123").unwrap();
        assert_eq!(link.video.as_deref(), Some("dQw4w9WgXcQ"));
        assert_eq!(link.list.as_deref(), Some("PL123"));
        assert_eq!(parse_link("https://youtu.be/dQw4w9WgXcQ").unwrap().video.as_deref(), Some("dQw4w9WgXcQ"));
        assert_eq!(parse_link("https://youtube.com/shorts/abcdefghijk").unwrap().video.as_deref(), Some("abcdefghijk"));
        assert_eq!(parse_link("https://music.youtube.com/browse/MPREb_abc123").unwrap().browse.as_deref(), Some("MPREb_abc123"));
        assert_eq!(parse_link("https://music.youtube.com/channel/UC123456").unwrap().browse.as_deref(), Some("UC123456"));
        assert!(parse_link("https://example.com/watch?v=x").is_none());
    }

    #[test]
    fn parses_durations() {
        assert_eq!(parse_duration("3:34"), Some(214_000));
        assert_eq!(parse_duration("1:02:03"), Some(3_723_000));
        assert_eq!(parse_duration("LIVE"), None);
    }
}
