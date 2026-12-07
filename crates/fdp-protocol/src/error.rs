use thiserror::Error;

/// Errors returned during FDP framing, serialization, authentication, or tile decoding.
#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid FDP frame magic: expected {expected:?}, got {actual:?}")]
    InvalidMagic { expected: [u8; 4], actual: [u8; 4] },

    #[error("unsupported FDP message type: 0x{0:02x}")]
    UnknownMessageType(u8),

    #[error("frame payload too large: {size} bytes (max {max} bytes)")]
    FrameTooLarge { size: usize, max: usize },

    #[error("unexpected end of payload while decoding {context}")]
    TruncatedPayload { context: &'static str },

    #[error("unsupported codec id: {0}")]
    UnsupportedCodec(u8),

    #[error("incompatible protocol version: client={client_major}.{client_minor}, server={server_major}.{server_minor}")]
    IncompatibleVersion {
        client_major: u16,
        client_minor: u16,
        server_major: u16,
        server_minor: u16,
    },

    #[error("authentication failed: {0}")]
    AuthenticationFailed(String),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("codec error ({codec}): {detail}")]
    Codec { codec: &'static str, detail: String },

    #[error("invalid protocol parameter: {0}")]
    InvalidParameter(String),

    #[error("connection closed cleanly")]
    ConnectionClosed,
}

pub type Result<T> = std::result::Result<T, ProtocolError>;
