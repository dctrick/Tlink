mod error;
mod model;
mod track;

pub use error::TrackCodecError;
pub use model::*;
pub use track::{DecodedTrack, Reader, TrackInfo, decode_track, encode_track, write_utf};
