use std::io::{self, Read, Seek, SeekFrom};

use async_trait::async_trait;
use blowfish::Blowfish;
use blowfish::cipher::{BlockModeDecrypt, KeyIvInit};
use md5::{Digest, Md5};
use regex::Regex;
use serde_json::{Map, Value, json};
use symphonia::core::io::MediaSource;
use tlink_audio::MediaInput;
use tlink_protocol::{DecodedTrack, JsonObject, LoadResult, Playlist, PlaylistInfo, Track, TrackInfo};

use super::mirror::{MirrorExtras, mirror_track, open_mirrored};
use super::search_collection;
use crate::stream::{HttpRequestSpec, HttpStream};
use crate::{OpenedStream, SearchResult, SearchTypes, SourceError, SourceManager, Sources, strip_prefix};

const API: &str    = "https://api.deezer.com";
const CHUNK: usize = 2_048;
const IV: [u8; 8]  = [0, 1, 2, 3, 4, 5, 6, 7];

#[derive(Debug, Clone, Default)]
pub struct DeezerConfig {
    pub master_decryption_key: Option<String>,
    pub arl:                   Option<String>,
    pub formats:               Vec<String>,
}

pub struct DeezerSource {
    config: DeezerConfig,
    link:   Regex,
}

impl Default for DeezerSource {
    fn default() -> Self {
        Self::new()
    }
}

impl DeezerSource {
    pub fn new() -> Self {
        Self::with_config(DeezerConfig::default())
    }

    pub fn with_config(config: DeezerConfig) -> Self {
        Self {
            config,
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
        if let (Some(arl), Some(master_key)) = (&self.config.arl, &self.config.master_decryption_key)
            && !arl.is_empty()
            && !master_key.is_empty()
        {
            return self.open_direct(sources, track, arl, master_key).await;
        }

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

impl DeezerSource {
    async fn open_direct(&self, sources: &Sources, track: &DecodedTrack, arl: &str, master_key: &str) -> Result<OpenedStream, SourceError> {
        let cookie   = format!("arl={arl}");
        let user_res = sources
            .http
            .send(false, |client| {
                client
                    .get("https://www.deezer.com/ajax/gw-light.php?method=deezer.getUserData&input=3&api_version=1.0&api_token=null")
                    .header("Cookie", &cookie)
                    .send()
            })
            .await?;

        let user_status = user_res.status();
        let user_body   = user_res.text().await?;

        if !user_status.is_success() {
            return Err(SourceError::Http { status: user_status.as_u16(), body: user_body.chars().take(300).collect() });
        }

        let user: Value   = serde_json::from_str(&user_body)?;
        let api_token     = user.pointer("/results/checkForm").and_then(Value::as_str).ok_or_else(|| SourceError::Parse("deezer user data without checkForm".into()))?;
        let license_token = user.pointer("/results/USER/OPTIONS/license_token").and_then(Value::as_str).ok_or_else(|| SourceError::Unavailable("deezer arl has no license_token".into()))?;

        let list_url  = format!("https://www.deezer.com/ajax/gw-light.php?method=song.getListData&input=3&api_version=1.0&api_token={api_token}");
        let list_body = json!({ "sng_ids": [track.info.identifier] });
        let song_res  = sources
            .http
            .send(false, |client| client.post(&list_url).header("Cookie", &cookie).json(&list_body).send())
            .await?;

        let song: Value = serde_json::from_str(&song_res.text().await?)?;
        let track_token = song.pointer("/results/data/0/TRACK_TOKEN").and_then(Value::as_str).ok_or_else(|| SourceError::Unavailable("deezer song has no TRACK_TOKEN".into()))?;

        let formats: Vec<Value> = if self.config.formats.is_empty() {
            vec![json!({ "cipher": "BF_CBC_STRIPE", "format": "MP3_128" })]
        } else {
            self.config.formats.iter().map(|format| json!({ "cipher": "BF_CBC_STRIPE", "format": format })).collect()
        };

        let media_body = json!({
            "license_token": license_token,
            "media": [{ "type": "FULL", "formats": formats }],
            "track_tokens": [track_token],
        });

        let media_res = sources.http.send(false, |client| client.post("https://media.deezer.com/v1/get_url").json(&media_body).send()).await?;
        let media: Value = serde_json::from_str(&media_res.text().await?)?;
        let entry        = media.pointer("/data/0/media/0").ok_or_else(|| SourceError::Unavailable("deezer media api returned no stream".into()))?;
        let stream_url   = entry.pointer("/sources/0/url").and_then(Value::as_str).ok_or_else(|| SourceError::Unavailable("deezer media entry has no url".into()))?;
        let format       = entry.get("format").and_then(Value::as_str).unwrap_or("MP3_128");
        let ext          = if format.starts_with("FLAC") { "flac" } else { "mp3" };

        let key         = blowfish_key(&track.info.identifier, master_key)?;
        let (stream, _) = HttpStream::open(sources.http.clone(), HttpRequestSpec::new(stream_url), 0).await?;
        let decrypted   = DeezerDecryptStream::new(stream, key);

        Ok(OpenedStream {
            input:        MediaInput { source: Box::new(decrypted), extension: Some(ext.into()), mime: None },
            starts_at_ms: 0,
        })
    }
}

fn blowfish_key(track_id: &str, master_key: &str) -> Result<[u8; 16], SourceError> {
    let master = master_key.as_bytes();

    if master.len() < 16 {
        return Err(SourceError::Parse("deezer masterDecryptionKey must be at least 16 bytes".into()));
    }

    let digest = Md5::digest(track_id.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let hex_bytes   = hex.as_bytes();
    let mut key     = [0u8; 16];

    for index in 0..16 {
        key[index] = hex_bytes[index] ^ hex_bytes[index + 16] ^ master[index];
    }

    Ok(key)
}

struct DeezerDecryptStream {
    inner:       HttpStream,
    key:         [u8; 16],
    chunk_index: u64,
    buffer:      Vec<u8>,
    offset:      usize,
    position:    u64,
}

impl DeezerDecryptStream {
    fn new(inner: HttpStream, key: [u8; 16]) -> Self {
        Self { inner, key, chunk_index: 0, buffer: Vec::new(), offset: 0, position: 0 }
    }

    fn fill_chunk(&mut self) -> io::Result<bool> {
        self.buffer.clear();
        self.offset = 0;
        let mut raw = [0u8; CHUNK];
        let mut got = 0usize;

        while got < CHUNK {
            match self.inner.read(&mut raw[got..])? {
                0 => break,
                read => got += read,
            }
        }

        if got == 0 {
            return Ok(false);
        }

        if got == CHUNK && self.chunk_index.is_multiple_of(3) {
            let mut cipher = cbc::Decryptor::<Blowfish>::new_from_slices(&self.key, &IV).expect("valid blowfish key and iv");

            for chunk in raw.as_chunks_mut::<8>().0 {
                let mut block = blowfish::cipher::Array::from(*chunk);
                cipher.decrypt_block(&mut block);
                chunk.copy_from_slice(&block);
            }
        }

        self.chunk_index += 1;
        self.buffer.extend_from_slice(&raw[..got]);
        Ok(true)
    }
}

impl Read for DeezerDecryptStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.offset >= self.buffer.len() && !self.fill_chunk()? {
            return Ok(0);
        }

        let count = (self.buffer.len() - self.offset).min(out.len());
        out[..count].copy_from_slice(&self.buffer[self.offset..self.offset + count]);
        self.offset   += count;
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for DeezerDecryptStream {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        match target {
            SeekFrom::Current(0) => Ok(self.position),
            SeekFrom::Start(pos) if pos == self.position => Ok(self.position),
            _ => Err(io::Error::new(io::ErrorKind::Unsupported, "deezer decrypted stream is not seekable")),
        }
    }
}

impl MediaSource for DeezerDecryptStream {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        self.inner.byte_len()
    }
}
