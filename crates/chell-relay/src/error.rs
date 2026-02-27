#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    #[error("authentication failed: {0}")]
    AuthFailed(String),

    #[error("socket.io error: {0}")]
    SocketIo(String),

    #[error("crypto error: {0}")]
    Crypto(#[from] chell_crypto::CryptoError),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("session not found: {0}")]
    SessionNotFound(String),

    #[error("connection timeout")]
    ConnectionTimeout,

    #[error("version mismatch")]
    VersionMismatch,

    #[error("{0}")]
    Other(String),
}
