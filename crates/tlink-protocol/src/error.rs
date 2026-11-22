use thiserror::Error;

#[derive(Debug, Error)]
pub enum TrackCodecError {
    #[error("invalid base64: {0}")]
    Base64(#[from] base64::DecodeError),
    #[error("unexpected end of track data")]
    UnexpectedEnd,
    #[error("declared message size {declared} does not match actual size {actual}")]
    SizeMismatch { declared: usize, actual: usize },
    #[error("unsupported track info version {0}")]
    UnsupportedVersion(u8),
    #[error("invalid modified utf-8 string")]
    InvalidUtf,
}
