use thiserror::Error;

/// Errors returned by protocol encoding, cryptography, framing, and FEC operations.
#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("unsupported protocol version {0}")]
    InvalidVersion(u16),

    #[error("control frame size {0} exceeds maximum")]
    FrameTooLarge(usize),

    #[error("control message serialization error: {0}")]
    Serialization(String),

    #[error("UDP packet too short: {len} bytes (minimum {min})")]
    PacketTooShort { len: usize, min: usize },

    #[error("invalid UDP packet type nibble: {0:#x}")]
    InvalidPacketType(u8),

    #[error("authentication failed")]
    AuthFailed,

    #[error("cryptographic error: {0}")]
    CryptoError(String),

    #[error("replayed or stale packet (nonce={0})")]
    ReplayDetected(u64),

    #[error("FEC error: {0}")]
    FecError(String),

    #[error("video frame reassembly error: {0}")]
    ReassemblyError(String),
}
