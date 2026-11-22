use thiserror::Error;

#[derive(Debug, Error)]
pub enum VoiceError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("websocket: {0}")]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("no supported encryption mode in {0:?}")]
    NoSupportedMode(Vec<String>),
    #[error("invalid secret key")]
    InvalidKey,
    #[error("transport encryption failed")]
    Encrypt,
    #[error("transport decryption failed")]
    Decrypt,
    #[error("ip discovery failed")]
    IpDiscovery,
    #[error("unexpected gateway payload: {0}")]
    UnexpectedPayload(String),
    #[error("dave: {0}")]
    Dave(String),
    #[error("voice gateway closed with code {code}: {reason}")]
    Closed { code: u16, reason: String },
    #[error("voice connection timed out during {0}")]
    Timeout(&'static str),
}
