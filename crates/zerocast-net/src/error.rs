use zerocast_protocol::ProtocolError;
use thiserror::Error;

/// Network, TLS, authentication, discovery, and transport errors.
#[derive(Debug, Error)]
pub enum NetError {
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("TLS/certificate error: {0}")]
    Tls(String),

    #[error("certificate fingerprint mismatch for {host_key}: expected {expected}, got {actual}")]
    CertFingerprintMismatch {
        host_key: String,
        expected: String,
        actual: String,
    },

    #[error("untrusted host certificate for {host_key} (fingerprint {actual})")]
    UntrustedHost { host_key: String, actual: String },

    #[error("QUIC connection error: {0}")]
    QuicConnect(String),

    #[error("QUIC transport error: {0}")]
    QuicTransport(String),

    #[error("authentication rejected: {0}")]
    AuthRejected(String),

    #[error("mDNS error: {0}")]
    Mdns(String),

    #[error("unknown UDP session token {0}")]
    UnknownSession(u32),

    #[error("session has no learned remote UDP address yet")]
    NoRemoteAddress,
}
