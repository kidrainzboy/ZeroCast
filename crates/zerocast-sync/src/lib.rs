//! Ad-hoc resumable file transfers and continuous background folder sync
//! with BLAKE3 chunk delta diffing, SQLite indexing, conflict copies, and Dynamic QoS Yield.

pub mod chunker;
pub mod error;
pub mod folder_sync;
pub mod ignore_rules;
pub mod index;
pub mod transfer;
pub mod wire;

pub use chunker::{
    ChunkInfo, DEFAULT_CHUNK_SIZE, FileManifest, atomic_replace_file, conflict_copy_path,
    diff_missing_chunks, hash_file_chunks, is_file_locked_for_replace,
    is_sharing_or_lock_io_error, open_shared_read,
};
pub use error::SyncError;
pub use folder_sync::{
    FolderSyncEngine, InFlightGuard, InFlightWrites, SyncFolderConfig, SyncStats,
};
pub use ignore_rules::FolderIgnoreMatcher;
pub use index::{IndexBatchOp, IndexedFile, SyncIndex};
pub use transfer::{
    TransferProgress, receive_file_resumable, receive_file_resumable_with_progress,
    receive_file_resumable_with_resolver, send_file_resumable, send_file_resumable_at,
};
pub use wire::{
    RemoteDropTarget, SYNC_STREAM_MAGIC, SyncMessage, SyncMode, TRANSFER_STREAM_MAGIC,
    TransferMessage,
};
