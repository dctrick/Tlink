use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::track::TrackInfo;

pub type JsonObject = Map<String, Value>;

pub fn double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Track {
    pub encoded:     String,
    pub info:        TrackInfo,
    pub plugin_info: JsonObject,
    pub user_data:   JsonObject,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistInfo {
    pub name:           String,
    pub selected_track: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Playlist {
    pub info:        PlaylistInfo,
    pub plugin_info: JsonObject,
    pub tracks:      Vec<Track>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Common,
    Suspicious,
    Fault,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Exception {
    pub message:           Option<String>,
    pub severity:          Severity,
    pub cause:             String,
    pub cause_stack_trace: String,
}

impl Exception {
    pub fn new(severity: Severity, message: impl Into<String>) -> Self {
        let message = message.into();

        Self {
            cause_stack_trace: message.clone(),
            cause:             message.clone(),
            message:           Some(message),
            severity,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "loadType", content = "data", rename_all = "lowercase")]
pub enum LoadResult {
    Track(Track),
    Playlist(Playlist),
    Search(Vec<Track>),
    Empty(Option<()>),
    Error(Exception),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerState {
    pub time:      u64,
    pub position:  u64,
    pub connected: bool,
    pub ping:      i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceState {
    pub token:      String,
    pub endpoint:   String,
    pub session_id: String,
    pub channel_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Player {
    pub guild_id: String,
    pub track:    Option<Track>,
    pub volume:   u16,
    pub paused:   bool,
    pub state:    PlayerState,
    pub voice:    VoiceState,
    pub filters:  Filters,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EqualizerBand {
    pub band: u8,
    pub gain: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Karaoke {
    pub level:        Option<f32>,
    pub mono_level:   Option<f32>,
    pub filter_band:  Option<f32>,
    pub filter_width: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Timescale {
    pub speed: Option<f64>,
    pub pitch: Option<f64>,
    pub rate:  Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Oscillation {
    pub frequency: Option<f32>,
    pub depth:     Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Rotation {
    pub rotation_hz: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Distortion {
    pub sin_offset: Option<f32>,
    pub sin_scale:  Option<f32>,
    pub cos_offset: Option<f32>,
    pub cos_scale:  Option<f32>,
    pub tan_offset: Option<f32>,
    pub tan_scale:  Option<f32>,
    pub offset:     Option<f32>,
    pub scale:      Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ChannelMix {
    pub left_to_left:   Option<f32>,
    pub left_to_right:  Option<f32>,
    pub right_to_left:  Option<f32>,
    pub right_to_right: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LowPass {
    pub smoothing: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Filters {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume:         Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub equalizer:      Option<Vec<EqualizerBand>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub karaoke:        Option<Karaoke>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timescale:      Option<Timescale>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tremolo:        Option<Oscillation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vibrato:        Option<Oscillation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotation:       Option<Rotation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distortion:     Option<Distortion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_mix:    Option<ChannelMix>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low_pass:       Option<LowPass>,
    #[serde(skip_serializing_if = "JsonObject::is_empty")]
    pub plugin_filters: JsonObject,
}

impl Filters {
    pub fn is_empty(&self) -> bool {
        *self == Filters::default()
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdatePlayerTrack {
    #[serde(default, deserialize_with = "double_option")]
    pub encoded:    Option<Option<String>>,
    pub identifier: Option<String>,
    pub user_data:  Option<JsonObject>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdatePlayer {
    pub track:         Option<UpdatePlayerTrack>,
    #[serde(default, deserialize_with = "double_option")]
    pub encoded_track: Option<Option<String>>,
    pub identifier:    Option<String>,
    pub position:      Option<u64>,
    #[serde(default, deserialize_with = "double_option")]
    pub end_time:      Option<Option<u64>>,
    pub volume:        Option<u16>,
    pub paused:        Option<bool>,
    pub filters:       Option<Filters>,
    pub voice:         Option<VoiceState>,
    #[serde(flatten)]
    pub tlink:         TlinkPlayerExtensions,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TlinkPlayerExtensions {
    #[serde(default, deserialize_with = "double_option")]
    pub next_track:   Option<Option<UpdatePlayerTrack>>,
    pub crossfade_ms: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSession {
    pub resuming: Option<bool>,
    pub timeout:  Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub resuming: bool,
    pub timeout:  u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Version {
    pub semver:      String,
    pub major:       u32,
    pub minor:       u32,
    pub patch:       u32,
    pub pre_release: Option<String>,
    pub build:       Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Git {
    pub branch:      String,
    pub commit:      String,
    pub commit_time: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginEntry {
    pub name:    String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Info {
    pub version:         Version,
    pub build_time:      i64,
    pub git:             Git,
    pub jvm:             String,
    pub lavaplayer:      String,
    pub source_managers: Vec<String>,
    pub filters:         Vec<String>,
    pub plugins:         Vec<PluginEntry>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Memory {
    pub free:       u64,
    pub used:       u64,
    pub allocated:  u64,
    pub reservable: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Cpu {
    pub cores:         u32,
    pub system_load:   f64,
    pub lavalink_load: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FrameStats {
    pub sent:    i64,
    pub nulled:  i64,
    pub deficit: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    pub players:         u32,
    pub playing_players: u32,
    pub uptime:          u64,
    pub memory:          Memory,
    pub cpu:             Cpu,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_stats:     Option<FrameStats>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TrackEndReason {
    Finished,
    LoadFailed,
    Stopped,
    Replaced,
    Cleanup,
}

impl TrackEndReason {
    pub fn may_start_next(self) -> bool {
        matches!(self, Self::Finished | Self::LoadFailed)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum Event {
    #[serde(rename_all = "camelCase")]
    TrackStartEvent { guild_id: String, track: Track },
    #[serde(rename_all = "camelCase")]
    TrackEndEvent { guild_id: String, track: Track, reason: TrackEndReason },
    #[serde(rename_all = "camelCase")]
    TrackExceptionEvent { guild_id: String, track: Track, exception: Exception },
    #[serde(rename_all = "camelCase")]
    TrackStuckEvent { guild_id: String, track: Track, threshold_ms: u64 },
    #[serde(rename_all = "camelCase")]
    WebSocketClosedEvent { guild_id: String, code: u16, reason: String, by_remote: bool },
    #[serde(rename_all = "camelCase")]
    VoiceReceiveStartEvent { guild_id: String, user_id: String, ssrc: u32 },
    #[serde(rename_all = "camelCase")]
    VoiceReceiveEndEvent { guild_id: String, user_id: String },
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum OutgoingMessage {
    #[serde(rename_all = "camelCase")]
    Ready { resumed: bool, session_id: String },
    #[serde(rename_all = "camelCase")]
    PlayerUpdate { guild_id: String, state: PlayerState },
    Stats(Box<Stats>),
    Event(Box<Event>),
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorResponse {
    pub timestamp: u64,
    pub status:    u16,
    pub error:     String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace:     Option<String>,
    pub message:   String,
    pub path:      String,
}

#[derive(Debug, Clone, Serialize)]
pub struct IpBlock {
    #[serde(rename = "type")]
    pub kind: String,
    pub size: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FailingAddress {
    pub failing_address:   String,
    pub failing_timestamp: u64,
    pub failing_time:      String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutePlannerDetails {
    pub ip_block:              IpBlock,
    pub failing_addresses:     Vec<FailingAddress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotate_index:          Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip_index:              Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_address:       Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_address_index: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_index:           Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoutePlannerStatus {
    pub class:   String,
    pub details: RoutePlannerDetails,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_load_result_has_null_data() {
        let json = serde_json::to_value(LoadResult::Empty(None)).unwrap();
        assert_eq!(json, serde_json::json!({ "loadType": "empty", "data": null }));
    }

    #[test]
    fn update_player_distinguishes_null_from_missing() {
        let stop: UpdatePlayer = serde_json::from_str(r#"{"track":{"encoded":null}}"#).unwrap();
        assert_eq!(stop.track.unwrap().encoded, Some(None));

        let untouched: UpdatePlayer = serde_json::from_str(r#"{"track":{"userData":{}}}"#).unwrap();
        assert_eq!(untouched.track.unwrap().encoded, None);

        let end: UpdatePlayer = serde_json::from_str(r#"{"endTime":null}"#).unwrap();
        assert_eq!(end.end_time, Some(None));
    }

    #[test]
    fn event_serializes_with_op_and_type() {
        let message = OutgoingMessage::Event(Box::new(Event::WebSocketClosedEvent {
            guild_id:  "1".into(),
            code:      4006,
            reason:    "Session invalid".into(),
            by_remote: true,
        }));
        let json = serde_json::to_value(message).unwrap();
        assert_eq!(json["op"], "event");
        assert_eq!(json["type"], "WebSocketClosedEvent");
        assert_eq!(json["guildId"], "1");
        assert_eq!(json["byRemote"], true);
    }

    #[test]
    fn empty_filters_serialize_to_empty_object() {
        assert_eq!(serde_json::to_string(&Filters::default()).unwrap(), "{}");
    }
}
