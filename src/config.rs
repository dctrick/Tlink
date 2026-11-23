use std::collections::HashMap;
use std::path::Path;

use serde::Deserialize;
use serde_yaml_ng::{Mapping, Value};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read { path: String, source: std::io::Error },
    #[error("invalid yaml: {0}")]
    Yaml(#[from] serde_yaml_ng::Error),
    #[error("{0}")]
    Invalid(String),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    #[serde(default)]
    pub server:   ServerSection,
    pub lavalink: LavalinkSection,
    #[serde(default)]
    pub plugins:  PluginsSection,
    #[serde(default)]
    pub metrics:  MetricsSection,
    #[serde(default)]
    pub tlink:    TlinkSection,
    #[serde(default)]
    pub logging:  LoggingSection,
}

#[derive(Debug, Deserialize)]
pub struct ServerSection {
    #[serde(default = "default_port")]
    pub port:    u16,
    #[serde(default = "default_address")]
    pub address: String,
    pub ssl:     Option<SslSection>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SslSection {
    #[serde(default)]
    pub enabled:     bool,
    pub certificate: Option<String>,
    pub private_key: Option<String>,
}

impl Default for ServerSection {
    fn default() -> Self {
        Self { port: default_port(), address: default_address(), ssl: None }
    }
}

fn default_port() -> u16 {
    2333
}

fn default_address() -> String {
    "0.0.0.0".into()
}

#[derive(Debug, Deserialize)]
pub struct LavalinkSection {
    pub server: LavalinkServer,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LavalinkServer {
    pub password:                            String,
    #[serde(default)]
    pub sources:                             SourcesToggle,
    #[serde(default)]
    pub filters:                             HashMap<String, bool>,
    #[serde(default = "default_buffer_duration")]
    pub buffer_duration_ms:                  i64,
    #[serde(default = "default_frame_buffer")]
    pub frame_buffer_duration_ms:            u64,
    #[serde(default = "default_quality")]
    pub opus_encoding_quality:               i32,
    #[serde(default = "default_resampling")]
    pub resampling_quality:                  String,
    #[serde(default = "default_stuck")]
    pub track_stuck_threshold_ms:            u64,
    #[serde(default = "enabled")]
    pub use_seek_ghosting:                   bool,
    #[serde(default = "default_playlist_limit")]
    pub youtube_playlist_load_limit:         u32,
    #[serde(default = "default_update_interval")]
    pub player_update_interval:              u64,
    #[serde(default = "enabled")]
    pub youtube_search_enabled:              bool,
    #[serde(default = "enabled")]
    pub soundcloud_search_enabled:           bool,
    #[serde(default)]
    pub soundcloud_filter_out_preview_tracks: bool,
    pub ratelimit:                           Option<RateLimit>,
    pub http_config:                         Option<HttpConfig>,
    #[serde(default)]
    pub timeouts:                            Timeouts,
}

fn default_buffer_duration() -> i64 {
    400
}

fn default_frame_buffer() -> u64 {
    5_000
}

fn default_quality() -> i32 {
    10
}

fn default_resampling() -> String {
    "LOW".into()
}

fn default_stuck() -> u64 {
    10_000
}

fn default_playlist_limit() -> u32 {
    6
}

fn default_update_interval() -> u64 {
    5
}

fn enabled() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub struct SourcesToggle {
    #[serde(default = "enabled")]
    pub youtube:    bool,
    #[serde(default = "enabled")]
    pub bandcamp:   bool,
    #[serde(default = "enabled")]
    pub soundcloud: bool,
    #[serde(default = "enabled")]
    pub twitch:     bool,
    #[serde(default = "enabled")]
    pub vimeo:      bool,
    #[serde(default = "enabled")]
    pub nico:       bool,
    #[serde(default = "enabled")]
    pub http:       bool,
    #[serde(default)]
    pub local:      bool,
}

impl Default for SourcesToggle {
    fn default() -> Self {
        Self { youtube: true, bandcamp: true, soundcloud: true, twitch: true, vimeo: true, nico: true, http: true, local: false }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimit {
    #[serde(default)]
    pub ip_blocks:            Vec<String>,
    #[serde(default)]
    pub excluded_ips:         Vec<String>,
    pub strategy:             String,
    #[serde(default = "enabled")]
    pub search_triggers_fail: bool,
    #[serde(default = "default_retry")]
    pub retry_limit:          i32,
}

fn default_retry() -> i32 {
    -1
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpConfig {
    pub proxy_host:     Option<String>,
    pub proxy_port:     Option<u16>,
    pub proxy_user:     Option<String>,
    pub proxy_password: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Timeouts {
    #[serde(default = "default_timeout")]
    pub connect_timeout_ms: u64,
    #[serde(default = "default_timeout")]
    pub socket_timeout_ms:  u64,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self { connect_timeout_ms: default_timeout(), socket_timeout_ms: default_timeout() }
    }
}

fn default_timeout() -> u64 {
    10_000
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginsSection {
    pub youtube:      Option<YoutubePlugin>,
    pub lavasrc:      Option<LavaSrcPlugin>,
    pub lavalyrics:   Option<Toggle>,
    pub sponsorblock: Option<Toggle>,
    pub lavasearch:   Option<Toggle>,
    #[serde(flatten)]
    pub custom:       HashMap<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct Toggle {
    #[serde(default = "enabled")]
    pub enabled: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct YoutubePlugin {
    #[serde(default = "enabled")]
    pub enabled:               bool,
    #[serde(default = "default_clients")]
    pub clients:               Vec<String>,
    #[serde(default = "enabled")]
    pub allow_direct_video_ids: bool,
    pub po_token:              Option<String>,
    pub visitor_data:          Option<String>,
    pub pot_provider:          Option<String>,
    #[serde(default)]
    pub ytdlp:                 YtdlpPlugin,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct YtdlpPlugin {
    #[serde(default = "enabled")]
    pub enabled:    bool,
    #[serde(default = "default_ytdlp_path")]
    pub path:       String,
    #[serde(default)]
    pub extra_args: Vec<String>,
}

impl Default for YtdlpPlugin {
    fn default() -> Self {
        Self { enabled: true, path: default_ytdlp_path(), extra_args: Vec::new() }
    }
}

fn default_ytdlp_path() -> String {
    "yt-dlp".into()
}

pub fn default_clients() -> Vec<String> {
    vec!["IOS".into(), "ANDROID".into(), "ANDROID_VR".into()]
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LavaSrcPlugin {
    #[serde(default = "default_providers")]
    pub providers:    Vec<String>,
    #[serde(default)]
    pub sources:      LavaSrcSources,
    pub spotify:      Option<SpotifyPlugin>,
    pub applemusic:   Option<AppleMusicPlugin>,
    pub deezer:       Option<DeezerPlugin>,
    pub yandex_music: Option<YandexMusicPlugin>,
    pub vk_music:     Option<VkMusicPlugin>,
    pub tidal:        Option<TidalPlugin>,
    pub qobuz:        Option<QobuzPlugin>,
    pub flowerytts:   Option<FloweryTtsPlugin>,
}

pub fn default_providers() -> Vec<String> {
    vec!["ytsearch:\"%ISRC%\"".into(), "ytsearch:%QUERY%".into()]
}

#[derive(Debug, Default, Deserialize)]
pub struct LavaSrcSources {
    #[serde(default)]
    pub spotify:     bool,
    #[serde(default)]
    pub applemusic:  bool,
    #[serde(default)]
    pub deezer:      bool,
    #[serde(default)]
    pub jiosaavn:    bool,
    #[serde(default)]
    pub yandexmusic: bool,
    #[serde(default)]
    pub vkmusic:     bool,
    #[serde(default)]
    pub tidal:       bool,
    #[serde(default)]
    pub qobuz:       bool,
    #[serde(default)]
    pub flowerytts:  bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpotifyPlugin {
    pub client_id:      String,
    pub client_secret:  String,
    #[serde(default = "default_country")]
    pub country_code:   String,
    #[serde(default = "default_page_limit")]
    pub playlist_load_limit: u32,
    #[serde(default = "default_page_limit")]
    pub album_load_limit:    u32,
}

fn default_country() -> String {
    "US".into()
}

fn default_page_limit() -> u32 {
    6
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppleMusicPlugin {
    #[serde(default = "default_country_lower")]
    pub country_code:    String,
    pub media_api_token: Option<String>,
}

fn default_country_lower() -> String {
    "us".into()
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeezerPlugin {
    pub master_decryption_key: Option<String>,
    pub arl:                   Option<String>,
    #[serde(default)]
    pub formats:               Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct YandexMusicPlugin {
    pub access_token: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VkMusicPlugin {
    pub user_token: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TidalPlugin {
    #[serde(default = "default_country")]
    pub country_code: String,
    #[serde(default = "default_tidal_token")]
    pub token:        String,
}

fn default_tidal_token() -> String {
    "CzET4vdadNUFQ5JU".into()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QobuzPlugin {
    pub app_id:           String,
    pub user_oauth_token: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FloweryTtsPlugin {
    #[serde(default = "default_flowery_voice")]
    pub voice:        String,
    #[serde(default)]
    pub translate:    bool,
    #[serde(default)]
    pub silence:      u32,
    #[serde(default = "default_flowery_speed")]
    pub speed:        f32,
    #[serde(default = "default_flowery_format")]
    pub audio_format: String,
}

fn default_flowery_voice() -> String {
    "Salli".into()
}

fn default_flowery_speed() -> f32 {
    1.0
}

fn default_flowery_format() -> String {
    "mp3".into()
}

#[derive(Debug, Default, Deserialize)]
pub struct MetricsSection {
    pub prometheus: Option<Prometheus>,
}

#[derive(Debug, Deserialize)]
pub struct Prometheus {
    #[serde(default)]
    pub enabled:  bool,
    #[serde(default = "default_metrics_path")]
    pub endpoint: String,
}

fn default_metrics_path() -> String {
    "/metrics".into()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginDownloadConfig {
    pub url:      String,
    pub filename: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TlinkSection {
    #[serde(default)]
    pub voice_receive:       bool,
    pub send_threads:        Option<usize>,
    pub opus_bitrate:        Option<i32>,
    #[serde(default = "default_packet_loss")]
    pub packet_loss_percent: i32,
    #[serde(default = "default_plugins_dir")]
    pub plugins_dir:         String,
    #[serde(default)]
    pub plugins:             Vec<PluginDownloadConfig>,
}

impl Default for TlinkSection {
    fn default() -> Self {
        Self {
            voice_receive:       false,
            send_threads:        None,
            opus_bitrate:        None,
            packet_loss_percent: default_packet_loss(),
            plugins_dir:         default_plugins_dir(),
            plugins:             Vec::new(),
        }
    }
}

fn default_plugins_dir() -> String {
    "plugins".into()
}

fn default_packet_loss() -> i32 {
    5
}

#[derive(Debug, Default, Deserialize)]
pub struct LoggingSection {
    #[serde(default)]
    pub level:   HashMap<String, String>,
    #[serde(default)]
    pub file:    LoggingFile,
    #[serde(default)]
    pub request: LoggingRequest,
}

#[derive(Debug, Default, Deserialize)]
pub struct LoggingFile {
    pub path: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct LoggingRequest {
    #[serde(default)]
    pub enabled: bool,
}

pub fn load(path: &Path) -> Result<AppConfig, ConfigError> {
    let raw = std::fs::read_to_string(path).map_err(|source| ConfigError::Read { path: path.display().to_string(), source })?;
    let mut value: Value = serde_yaml_ng::from_str(&raw)?;

    if !value.is_mapping() {
        return Err(ConfigError::Invalid(format!("{} must contain a yaml mapping", path.display())));
    }

    for (key, raw_value) in std::env::vars() {
        let Some(prefix) = ["SERVER_", "LAVALINK_", "PLUGINS_", "METRICS_", "TLINK_", "LOGGING_"].iter().find(|prefix| key.starts_with(**prefix)) else {
            continue;
        };

        if key == "TLINK_CONFIG" {
            continue;
        }

        let root     = prefix.trim_end_matches('_').to_lowercase();
        let segments: Vec<String> = key[prefix.len()..].split('_').map(str::to_lowercase).collect();
        apply_override(&mut value, &root, &segments, &raw_value);
    }

    Ok(serde_yaml_ng::from_value(value)?)
}

fn normalize(key: &str) -> String {
    key.chars().filter(|character| character.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

fn camel(segments: &[String]) -> String {
    segments
        .iter()
        .enumerate()
        .map(|(index, segment)| match index {
            0 => segment.clone(),
            _ => {
                let mut characters = segment.chars();
                characters.next().map(|first| first.to_uppercase().chain(characters).collect()).unwrap_or_default()
            }
        })
        .collect()
}

fn apply_override(value: &mut Value, root: &str, segments: &[String], raw: &str) {
    let mapping = value.as_mapping_mut().expect("checked mapping at load");
    let entry   = mapping.entry(Value::from(root)).or_insert_with(|| Value::Mapping(Mapping::new()));
    set_path(entry, segments, raw);
}

fn set_path(node: &mut Value, segments: &[String], raw: &str) {
    if segments.is_empty() {
        *node = serde_yaml_ng::from_str(raw).unwrap_or_else(|_| Value::from(raw));
        return;
    }

    if !node.is_mapping() {
        *node = Value::Mapping(Mapping::new());
    }

    let mapping = node.as_mapping_mut().expect("just ensured mapping");

    for length in (1..=segments.len()).rev() {
        let wanted = segments[..length].concat();

        let existing = mapping.keys().find(|key| key.as_str().is_some_and(|key| normalize(key) == wanted)).cloned();

        if let Some(key) = existing {
            let child = mapping.get_mut(&key).expect("key was just found");
            set_path(child, &segments[length..], raw);
            return;
        }
    }

    let key   = camel(&segments[..1]);
    let child = mapping.entry(Value::from(key)).or_insert(Value::Null);
    set_path(child, &segments[1..], raw);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_style_override_matches_camel_case_keys() {
        let mut value: Value = serde_yaml_ng::from_str("lavalink:\n  server:\n    password: a\n    trackStuckThresholdMs: 400\n").unwrap();
        apply_override(&mut value, "lavalink", &["server".into(), "track".into(), "stuck".into(), "threshold".into(), "ms".into()], "800");
        apply_override(&mut value, "lavalink", &["server".into(), "password".into()], "secret");
        let config: LavalinkSection = serde_yaml_ng::from_value(value["lavalink"].clone()).unwrap();
        assert_eq!(config.server.track_stuck_threshold_ms, 800);
        assert_eq!(config.server.password, "secret");
    }
}
