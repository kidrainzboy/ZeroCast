use zerocast_net::NetError;
use zerocast_protocol::ProtocolError;
use thiserror::Error;

/// Errors returned by chunking, SQLite indexing, file transfer, and folder sync.
#[derive(Debug, Error)]
pub enum SyncError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("SQLite index error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("network error: {0}")]
    Net(#[from] NetError),

    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),

    #[error("integrity verification failed for {0}")]
    IntegrityMismatch(String),

    #[error("invalid path outside sync root: {0}")]
    InvalidPath(String),

    #[error("transfer failed: {0}")]
    TransferFailed(String),

    #[error("file is locked by another process: {path} ({reason})")]
    FileLocked { path: String, reason: String },

    #[error("file changed while being read: {0}")]
    FileChangedDuringRead(String),
}
