use thiserror::Error;

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("unsupported media: {0}")]
    Unsupported(String),
    #[error("decode: {0}")]
    Decode(String),
    #[error("opus: {0}")]
    Opus(#[from] opus::Error),
    #[error("seek failed: {0}")]
    Seek(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl From<symphonia::core::errors::Error> for AudioError {
    fn from(error: symphonia::core::errors::Error) -> Self {
        match error {
            symphonia::core::errors::Error::IoError(io) => Self::Io(io),
            symphonia::core::errors::Error::Unsupported(what) => Self::Unsupported(what.to_owned()),
            other => Self::Decode(other.to_string()),
        }
    }
}
