use async_trait::async_trait;
use regex::Regex;
use serde_json::{Map, Value};
use tlink_audio::MediaInput;
use tlink_protocol::{DecodedTrack, LoadResult, Playlist, PlaylistInfo, Track, TrackInfo};

use super::deezer::urlencode;
use crate::stream::{HttpRequestSpec, HttpStream};
use crate::{OpenedStream, SourceError, SourceManager, Sources, make_track, strip_prefix};

pub struct BandcampSource {
    link:    Regex,
    tralbum: Regex,
    result:  Regex,
}

impl Default for BandcampSource {
    fn default() -> Self {
        Self::new()
    }
}

impl BandcampSource {
    pub fn new() -> Self {
        Self {
            link:    Regex::new(r"^https?://[A-Za-z0-9-]+\.bandcamp\.com/(?:track|album)/[A-Za-z0-9_-]+").expect("static regex"),
            tralbum: Regex::new(r#"data-tralbum="([^"]+)""#).expect("static regex"),
            result:  Regex::new(r#"<div class="itemurl">\s*<a href="(https://[^"?]+)"#).expect("static regex"),
        }
    }

    async fn page(&self, sources: &Sources, url: &str) -> Result<Value, SourceError> {
        let response = sources.http.default_client().get(url).send().await?;
        let status   = response.status();
        let body     = response.text().await?;

        if !status.is_success() {
            return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(200).collect() });
        }

        let raw = self.tralbum.captures(&body).ok_or_else(|| SourceError::Parse("bandcamp page has no data-tralbum".into()))?;
        Ok(serde_json::from_str(&unescape_html(&raw[1]))?)
    }

    fn tracks(&self, tralbum: &Value, page_url: &str) -> Vec<Track> {
        let artist  = tralbum.get("artist").and_then(Value::as_str).unwrap_or("Unknown artist");
        let artwork = tralbum.get("art_id").and_then(Value::as_u64).map(|id| format!("https://f4.bcbits.com/img/a{id}_10.jpg"));
        let base    = page_url.split("/track/").next().and_then(|root| root.split("/album/").next()).unwrap_or(page_url).to_owned();

        tralbum
            .get("trackinfo")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|item| item.pointer("/file/mp3-128").is_some())
            .filter_map(|item| {
                let link = item.get("title_link").and_then(Value::as_str).map(|path| format!("{base}{path}")).unwrap_or_else(|| page_url.to_owned());

                let info = TrackInfo {
                    identifier:  link.clone(),
                    is_seekable: true,
                    author:      artist.to_owned(),
                    length:      (item.get("duration")?.as_f64()? * 1000.0) as u64,
                    is_stream:   false,
                    position:    0,
                    title:       item.get("title")?.as_str()?.to_owned(),
                    uri:         Some(link),
                    artwork_url: artwork.clone(),
                    isrc:        None,
                    source_name: "bandcamp".into(),
                };

                Some(make_track(info, &[]))
            })
            .collect()
    }
}

fn unescape_html(raw: &str) -> String {
    raw.replace("&quot;", "\"").replace("&#39;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

#[async_trait]
impl SourceManager for BandcampSource {
    fn name(&self) -> &'static str {
        "bandcamp"
    }

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        if let Some(query) = strip_prefix(identifier, &["bcsearch:"]) {
            let html = sources
                .http
                .default_client()
                .get(format!("https://bandcamp.com/search?q={}&item_type=t", urlencode(query)))
                .send()
                .await?
                .text()
                .await?;

            let links: Vec<String> = self.result.captures_iter(&html).map(|captures| captures[1].to_owned()).take(5).collect();
            let mut tracks         = Vec::new();

            for link in links {
                if let Ok(tralbum) = self.page(sources, &link).await {
                    tracks.extend(self.tracks(&tralbum, &link).into_iter().take(1));
                }
            }

            return Ok(Some(if tracks.is_empty() { LoadResult::Empty(None) } else { LoadResult::Search(tracks) }));
        }

        if !self.link.is_match(identifier) {
            return Ok(None);
        }

        let tralbum = self.page(sources, identifier).await?;
        let tracks  = self.tracks(&tralbum, identifier);

        if identifier.contains("/track/") {
            return Ok(Some(tracks.into_iter().next().map(LoadResult::Track).unwrap_or(LoadResult::Empty(None))));
        }

        let name = tralbum.pointer("/current/title").and_then(Value::as_str).unwrap_or("Bandcamp album").to_owned();
        Ok(Some(LoadResult::Playlist(Playlist { info: PlaylistInfo { name, selected_track: -1 }, plugin_info: Map::new(), tracks })))
    }

    async fn open(&self, sources: &Sources, track: &DecodedTrack, _start_ms: u64) -> Result<OpenedStream, SourceError> {
        let tralbum = self.page(sources, &track.info.identifier).await?;

        let file = tralbum
            .get("trackinfo")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|item| item.get("title").and_then(Value::as_str) == Some(track.info.title.as_str()))
            .or_else(|| tralbum.pointer("/trackinfo/0"))
            .and_then(|item| item.pointer("/file/mp3-128"))
            .and_then(Value::as_str)
            .ok_or_else(|| SourceError::Unavailable("bandcamp track has no stream".into()))?;

        let (stream, _) = HttpStream::open(sources.http.default_client(), HttpRequestSpec::new(file), 0).await?;
        Ok(OpenedStream { input: MediaInput { source: Box::new(stream), extension: Some("mp3".into()), mime: Some("audio/mpeg".into()) }, starts_at_ms: 0 })
    }
}
