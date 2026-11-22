use async_trait::async_trait;
use tlink_audio::MediaInput;
use tlink_protocol::{DecodedTrack, LoadResult, TrackInfo};
use url::Url;

use super::deezer::urlencode;
use super::{read_source_utf, source_data_utf};
use crate::stream::{HttpRequestSpec, HttpStream};
use crate::{OpenedStream, SourceError, SourceManager, Sources, make_track, strip_prefix};

const API: &str = "https://api.flowery.pw/v1/tts";

#[derive(Debug, Clone)]
pub struct FloweryTtsConfig {
    pub voice:        String,
    pub translate:    bool,
    pub silence:      u32,
    pub speed:        f32,
    pub audio_format: String,
}

impl Default for FloweryTtsConfig {
    fn default() -> Self {
        Self {
            voice:        "Salli".into(),
            translate:    false,
            silence:      0,
            speed:        1.0,
            audio_format: "mp3".into(),
        }
    }
}

pub struct FloweryTtsSource {
    config: FloweryTtsConfig,
}

impl FloweryTtsSource {
    pub fn new(config: FloweryTtsConfig) -> Self {
        Self { config }
    }

    fn build_url(&self, raw: &str) -> (String, String, String) {
        let mut voice        = self.config.voice.clone();
        let mut translate    = self.config.translate;
        let mut silence      = self.config.silence;
        let mut speed        = self.config.speed;
        let mut audio_format = self.config.audio_format.clone();

        let text = match raw.split_once('?') {
            Some((text, query)) => {
                if let Ok(parsed) = Url::parse(&format!("https://flowery.local/?{query}")) {
                    for (key, value) in parsed.query_pairs() {
                        match key.as_ref() {
                            "voice" => voice = value.into_owned(),
                            "translate" => translate = value == "true",
                            "silence" => {
                                if let Ok(parsed) = value.parse() {
                                    silence = parsed;
                                }
                            }
                            "speed" => {
                                if let Ok(parsed) = value.parse() {
                                    speed = parsed;
                                }
                            }
                            "audio_format" => audio_format = value.into_owned(),
                            _ => {}
                        }
                    }
                }

                text.to_owned()
            }
            None => raw.to_owned(),
        };

        let url = format!(
            "{API}?voice={}&text={}&translate={translate}&silence={silence}&audio_format={}&speed={speed}",
            urlencode(&voice),
            urlencode(&text),
            urlencode(&audio_format),
        );

        (text, url, audio_format)
    }
}

#[async_trait]
impl SourceManager for FloweryTtsSource {
    fn name(&self) -> &'static str {
        "flowerytts"
    }

    async fn load(&self, _sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        let Some(raw) = strip_prefix(identifier, &["ftts://"]) else {
            return Ok(None);
        };

        if raw.is_empty() {
            return Ok(Some(LoadResult::Empty(None)));
        }

        let (text, url, format) = self.build_url(raw);

        let info = TrackInfo {
            identifier:  identifier.to_owned(),
            is_seekable: false,
            author:      "Flowery TTS".into(),
            length:      i64::MAX as u64,
            is_stream:   true,
            position:    0,
            title:       text,
            uri:         Some(url),
            artwork_url: None,
            isrc:        None,
            source_name: "flowerytts".into(),
        };

        Ok(Some(LoadResult::Track(make_track(info, &source_data_utf(&format)))))
    }

    async fn open(&self, sources: &Sources, track: &DecodedTrack, _start_ms: u64) -> Result<OpenedStream, SourceError> {
        let url             = track.info.uri.clone().ok_or_else(|| SourceError::Unavailable("flowery tts track without uri".into()))?;
        let format          = read_source_utf(&track.source_data).unwrap_or_else(|| self.config.audio_format.clone());
        let (stream, probe) = HttpStream::open(sources.http.clone(), HttpRequestSpec::new(&url), 0).await?;

        Ok(OpenedStream {
            input:        MediaInput { source: Box::new(stream), extension: Some(format), mime: probe.content_type },
            starts_at_ms: 0,
        })
    }
}
