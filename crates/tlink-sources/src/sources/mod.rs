mod applemusic;
mod bandcamp;
mod deezer;
mod http;
mod local;
mod mirror;
mod soundcloud;
mod spotify;
mod twitch;
mod vimeo;
pub mod youtube;

pub use applemusic::AppleMusicSource;
pub use bandcamp::BandcampSource;
pub use deezer::DeezerSource;
pub use http::HttpSource;
pub use local::LocalSource;
pub use soundcloud::SoundCloudSource;
pub use spotify::{SpotifyConfig, SpotifySource};
pub use twitch::TwitchSource;
pub use vimeo::VimeoSource;
pub use youtube::{YoutubeConfig, YoutubeSource, YtdlpConfig};

use std::path::Path;

use tlink_audio::{Decoder, MediaInput};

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
