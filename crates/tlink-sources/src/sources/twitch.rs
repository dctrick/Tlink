use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};
use tlink_audio::MediaInput;
use tlink_protocol::{DecodedTrack, LoadResult, TrackInfo};

use super::deezer::urlencode;
use crate::stream::HlsStream;
use crate::{OpenedStream, SourceError, SourceManager, Sources, make_track};

const CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";

const TOKEN_QUERY: &str = "query PlaybackAccessToken_Template($login: String!, $isLive: Boolean!, $vodID: ID!, $isVod: Boolean!, $playerType: String!) { streamPlaybackAccessToken(channelName: $login, params: {platform: \"web\", playerBackend: \"mediaplayer\", playerType: $playerType}) @include(if: $isLive) { value signature __typename } videoPlaybackAccessToken(id: $vodID, params: {platform: \"web\", playerBackend: \"mediaplayer\", playerType: $playerType}) @include(if: $isVod) { value signature __typename } }";

pub struct TwitchSource {
    link: Regex,
}

impl Default for TwitchSource {
    fn default() -> Self {
        Self::new()
    }
}

impl TwitchSource {
    pub fn new() -> Self {
        Self { link: Regex::new(r"^https?://(?:www\.|go\.|m\.)?twitch\.tv/([A-Za-z0-9_]+)/?$").expect("static regex") }
    }

    async fn gql(&self, sources: &Sources, body: Value) -> Result<Value, SourceError> {
        let response = sources
            .http
            .send(false, |client| client.post("https://gql.twitch.tv/gql").header("Client-ID", CLIENT_ID).json(&body).send())
            .await?;
        let status   = response.status();
        let text     = response.text().await?;

        if !status.is_success() {
            return Err(SourceError::Http { status: status.as_u16(), body: text.chars().take(300).collect() });
        }

        Ok(serde_json::from_str(&text)?)
    }

    async fn playlist_url(&self, sources: &Sources, channel: &str) -> Result<String, SourceError> {
        let response = self
            .gql(sources, json!({
                "operationName": "PlaybackAccessToken_Template",
                "query": TOKEN_QUERY,
                "variables": { "isLive": true, "login": channel, "isVod": false, "vodID": "", "playerType": "site" },
            }))
            .await?;

        let token     = response.pointer("/data/streamPlaybackAccessToken").ok_or_else(|| SourceError::Unavailable(format!("{channel} is offline")))?;
        let value     = token.get("value").and_then(Value::as_str).ok_or_else(|| SourceError::Parse(format!("twitch token: {token}")))?;
        let signature = token.get("signature").and_then(Value::as_str).ok_or_else(|| SourceError::Parse(format!("twitch token: {token}")))?;

        Ok(format!(
            "https://usher.ttvnw.net/api/channel/hls/{channel}.m3u8?player=twitchweb&token={}&sig={signature}&allow_audio_only=true&allow_source=true&type=any&p={}",
            urlencode(value),
            rand::random::<u32>() % 1_000_000,
        ))
    }
}

#[async_trait]
impl SourceManager for TwitchSource {
    fn name(&self) -> &'static str {
        "twitch"
    }

    async fn load(&self, sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        let Some(captures) = self.link.captures(identifier) else {
            return Ok(None);
        };

        let channel  = captures[1].to_ascii_lowercase();
        let response = self
            .gql(sources, json!({ "query": format!("query {{ user(login: \"{channel}\") {{ displayName profileImageURL(width: 300) stream {{ title type }} }} }}") }))
            .await?;

        let user = response.pointer("/data/user").filter(|user| !user.is_null()).ok_or_else(|| SourceError::Unavailable(format!("twitch channel {channel} not found")))?;

        if user.pointer("/stream").is_none_or(Value::is_null) {
            return Ok(Some(LoadResult::Empty(None)));
        }

        let info = TrackInfo {
            identifier:  channel.clone(),
            is_seekable: false,
            author:      user.get("displayName").and_then(Value::as_str).unwrap_or(&channel).to_owned(),
            length:      i64::MAX as u64,
            is_stream:   true,
            position:    0,
            title:       user.pointer("/stream/title").and_then(Value::as_str).unwrap_or("Twitch stream").to_owned(),
            uri:         Some(format!("https://www.twitch.tv/{channel}")),
            artwork_url: user.get("profileImageURL").and_then(Value::as_str).map(str::to_owned),
            isrc:        None,
            source_name: "twitch".into(),
        };

        Ok(Some(LoadResult::Track(make_track(info, &[]))))
    }

    async fn open(&self, sources: &Sources, track: &DecodedTrack, _start_ms: u64) -> Result<OpenedStream, SourceError> {
        let url         = self.playlist_url(sources, &track.info.identifier).await?;
        let (stream, _) = HlsStream::open(sources.http.clone(), url, 0).await?;
        Ok(OpenedStream { input: MediaInput { source: Box::new(stream), extension: Some("aac".into()), mime: None }, starts_at_ms: 0 })
    }
}
