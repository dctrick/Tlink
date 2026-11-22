mod applemusic;
mod bandcamp;
mod deezer;
mod flowerytts;
mod http;
mod jiosaavn;
mod local;
mod mirror;
mod qobuz;
mod soundcloud;
mod spotify;
mod tidal;
mod twitch;
mod vimeo;
mod vkmusic;
mod yandexmusic;
pub mod youtube;

pub use applemusic::AppleMusicSource;
pub use bandcamp::BandcampSource;
pub use deezer::{DeezerConfig, DeezerSource};
pub use flowerytts::{FloweryTtsConfig, FloweryTtsSource};
pub use http::HttpSource;
pub use jiosaavn::JioSaavnSource;
pub use local::LocalSource;
pub use qobuz::QobuzSource;
pub use soundcloud::SoundCloudSource;
pub use spotify::{SpotifyConfig, SpotifySource};
pub use tidal::TidalSource;
pub use twitch::TwitchSource;
pub use vimeo::VimeoSource;
pub use vkmusic::VkMusicSource;
pub use yandexmusic::YandexMusicSource;
pub use youtube::{YoutubeConfig, YoutubeSource, YtdlpConfig};

use std::path::Path;

use serde_json::{Map, Value};
use tlink_audio::{Decoder, MediaInput};
use tlink_protocol::{Playlist, PlaylistInfo};

use crate::SourceError;

pub(crate) async fn probe_duration(input: MediaInput) -> Result<Option<u64>, SourceError> {
    let duration = tokio::task::spawn_blocking(move || Decoder::open(input).map(|decoder| decoder.duration_ms()))
        .await
        .map_err(|error| SourceError::Parse(format!("probe task failed: {error}")))??;
    Ok(duration)
}

pub(crate) fn extension_of(path: &str) -> Option<String> {
    let clean = path.split(['?', '#']).next()?;
    Path::new(clean).extension().and_then(|extension| extension.to_str()).map(str::to_ascii_lowercase)
}

pub(crate) fn file_name_of(path: &str) -> String {
    let clean = path.split(['?', '#']).next().unwrap_or(path);
    clean.rsplit(['/', std::path::MAIN_SEPARATOR]).find(|part| !part.is_empty()).unwrap_or(clean).to_owned()
}

pub(crate) fn source_data_utf(value: &str) -> Vec<u8> {
    let mut out = Vec::new();
    tlink_protocol::write_utf(&mut out, value);
    out
}

pub(crate) fn read_source_utf(data: &[u8]) -> Option<String> {
    let mut reader = tlink_protocol::Reader { bytes: data, pos: 0 };
    reader.utf().ok()
}

pub(crate) fn search_collection(name: String, kind: &str, url: Option<String>, artwork: Option<String>, author: Option<String>, total_tracks: u64) -> Playlist {
    let mut plugin_info = Map::new();
    plugin_info.insert("type".into(), kind.into());
    plugin_info.insert("url".into(), url.map(Value::from).unwrap_or(Value::Null));
    plugin_info.insert("artworkUrl".into(), artwork.map(Value::from).unwrap_or(Value::Null));
    plugin_info.insert("author".into(), author.map(Value::from).unwrap_or(Value::Null));
    plugin_info.insert("totalTracks".into(), total_tracks.into());

    Playlist { info: PlaylistInfo { name, selected_track: -1 }, plugin_info, tracks: Vec::new() }
}
