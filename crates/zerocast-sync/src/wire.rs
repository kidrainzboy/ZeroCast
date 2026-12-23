use std::{sync::Arc, time::Duration};

use zerocast_net::BandwidthGovernor;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{DEFAULT_CHUNK_SIZE, FileManifest, SyncError};

/// First byte written on a QUIC bi-stream for ad-hoc resumable file transfers (`'F'`).
pub const TRANSFER_STREAM_MAGIC: u8 = 0x46;
/// First byte written on a QUIC bi-stream for folder sync sessions (`'S'`).
pub const SYNC_STREAM_MAGIC: u8 = 0x53;

const MAX_SYNC_FRAME_SIZE: usize = 16 * 1024 * 1024;
const SCRATCH_SHRINK_THRESHOLD: usize = 2 * 1024 * 1024;
const SCRATCH_TARGET_CAP: usize = DEFAULT_CHUNK_SIZE + 1024;

/// Per-frame I/O timeout for sync and transfer QUIC reads/writes.
pub const SYNC_FRAME_TIMEOUT: Duration = Duration::from_secs(60);
/// Target serialized byte budget per paginated `IndexSnapshotPage`.
pub const SNAPSHOT_PAGE_TARGET_BYTES: usize = 2 * 1024 * 1024;
/// Upper bound on total manifest entries accepted across a snapshot exchange.
pub const MAX_SNAPSHOT_ENTRIES: usize = 1_000_000;
/// Upper bound on pagination frames accepted across a snapshot exchange.
pub const MAX_SNAPSHOT_PAGES: usize = 1024;
/// Upper bound on total chunk descriptors accepted across a snapshot exchange.
pub const MAX_SNAPSHOT_CHUNKS: usize = 2_000_000;
/// Upper bound on estimated serialized bytes accepted across a snapshot exchange.
pub const MAX_SNAPSHOT_BYTES: usize = 128 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncMode {
    TwoWay,
    SendOnly,
    ReceiveOnly,
}

impl SyncMode {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "send-only" | "send_only" | "sendonly" => Self::SendOnly,
            "receive-only" | "receive_only" | "receiveonly" => Self::ReceiveOnly,
            _ => Self::TwoWay,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TwoWay => "two-way",
            Self::SendOnly => "send-only",
            Self::ReceiveOnly => "receive-only",
        }
    }
}

/// Normalized drop coordinates inside a remote monitor's video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDropTarget {
    pub monitor_index: u32,
    pub x_norm: u16,
    pub y_norm: u16,
}

/// Wire messages for Mode 1 (Ad-hoc Resumable Transfer).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TransferMessage {
    Offer {
        transfer_id: String,
        file_name: String,
        manifest: FileManifest,
    },
    ResumePlan {
        transfer_id: String,
        missing_chunk_indices: Vec<u32>,
    },
    ChunkData {
        transfer_id: String,
        chunk_index: u32,
        data: Vec<u8>,
    },
    Complete {
        transfer_id: String,
        verified: bool,
    },
    Error {
        transfer_id: String,
        reason: String,
    },
    OfferAtDrop {
        transfer_id: String,
        file_name: String,
        manifest: FileManifest,
        drop_target: RemoteDropTarget,
    },
}

/// Wire messages for Mode 2 (Continuous Background Folder Sync).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SyncMessage {
    Hello {
        folder_id: String,
        peer_name: String,
        mode: SyncMode,
    },
    IndexSnapshot {
        folder_id: String,
        entries: Vec<FileManifest>,
    },
    RequestChunks {
        folder_id: String,
        rel_path: String,
        chunk_indices: Vec<u32>,
    },
    ChunkResponse {
        folder_id: String,
        rel_path: String,
        chunk_index: u32,
        data: Vec<u8>,
    },
    ApplyComplete {
        converged: Vec<(String, [u8; 32])>,
    },
    Error {
        folder_id: String,
        reason: String,
    },
    ChunkUnavailable {
        folder_id: String,
        rel_path: String,
        reason: String,
    },
    /// Paginated index snapshot appended at the end to preserve postcard discriminants.
    IndexSnapshotPage {
        folder_id: String,
        entries: Vec<FileManifest>,
        has_more: bool,
    },
}

/// Encodes `msg` into `[u32_be_len][postcard_payload]` inside `scratch` for single-write framing.
fn encode_sync_frame_into<T: Serialize>(msg: &T, scratch: &mut Vec<u8>) -> Result<(), SyncError> {
    scratch.clear();
    scratch.extend_from_slice(&[0u8; 4]);
    let buf = std::mem::take(scratch);
    *scratch = postcard::to_extend(msg, buf).map_err(|e| SyncError::Serialization(e.to_string()))?;
    let payload_len = scratch.len() - 4;
    if payload_len > MAX_SYNC_FRAME_SIZE {
        return Err(SyncError::TransferFailed(format!(
            "frame size {payload_len} exceeds max"
        )));
    }
    scratch[..4].copy_from_slice(&(payload_len as u32).to_be_bytes());
    Ok(())
}

/// Serializes and sends one sync/transfer frame over QUIC using a reusable `scratch` buffer, throttled by [`BandwidthGovernor`].
pub async fn send_sync_frame_with_buf<T: Serialize>(
    send: &mut quinn::SendStream,
    msg: &T,
    governor: &Arc<BandwidthGovernor>,
    scratch: &mut Vec<u8>,
) -> Result<(), SyncError> {
    encode_sync_frame_into(msg, scratch)?;

    // Dynamic QoS Yield: throttle background transfer/sync when video/OBS streams are active.
    governor.acquire(scratch.len()).await;

    tokio::time::timeout(SYNC_FRAME_TIMEOUT, send.write_all(scratch))
        .await
        .map_err(|_| SyncError::TransferFailed("sync frame write timed out".into()))?
        .map_err(|e| zerocast_net::NetError::QuicTransport(e.to_string()))?;

    if scratch.capacity() > SCRATCH_SHRINK_THRESHOLD {
        scratch.clear();
        scratch.shrink_to(SCRATCH_TARGET_CAP);
    }
    Ok(())
}

/// Serializes and sends one sync/transfer frame over QUIC, throttled by [`BandwidthGovernor`].
pub async fn send_sync_frame<T: Serialize>(
    send: &mut quinn::SendStream,
    msg: &T,
    governor: &Arc<BandwidthGovernor>,
) -> Result<(), SyncError> {
    let mut scratch = Vec::new();
    send_sync_frame_with_buf(send, msg, governor, &mut scratch).await
}

/// Reads one length-prefixed sync/transfer frame from a QUIC stream into a reusable `scratch` buffer.
pub async fn recv_sync_frame_with_buf<T: DeserializeOwned>(
    recv: &mut quinn::RecvStream,
    scratch: &mut Vec<u8>,
) -> Result<T, SyncError> {
    let mut len_buf = [0u8; 4];
    tokio::time::timeout(SYNC_FRAME_TIMEOUT, recv.read_exact(&mut len_buf))
        .await
        .map_err(|_| SyncError::TransferFailed("sync frame header read timed out".into()))?
        .map_err(|e| zerocast_net::NetError::QuicTransport(e.to_string()))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_SYNC_FRAME_SIZE {
        return Err(SyncError::TransferFailed(format!(
            "incoming frame size {len} exceeds max"
        )));
    }
    scratch.resize(len, 0);
    tokio::time::timeout(SYNC_FRAME_TIMEOUT, recv.read_exact(scratch))
        .await
        .map_err(|_| SyncError::TransferFailed("sync frame body read timed out".into()))?
        .map_err(|e| zerocast_net::NetError::QuicTransport(e.to_string()))?;
    let decoded =
        postcard::from_bytes(scratch).map_err(|e| SyncError::Serialization(e.to_string()))?;
    if scratch.capacity() > SCRATCH_SHRINK_THRESHOLD {
        scratch.clear();
        scratch.shrink_to(SCRATCH_TARGET_CAP);
    }
    Ok(decoded)
}

/// Reads one length-prefixed sync/transfer frame from a QUIC stream.
pub async fn recv_sync_frame<T: DeserializeOwned>(
    recv: &mut quinn::RecvStream,
) -> Result<T, SyncError> {
    let mut scratch = Vec::new();
    recv_sync_frame_with_buf(recv, &mut scratch).await
}

fn estimate_manifest_wire_bytes(entry: &FileManifest) -> usize {
    entry.rel_path.len() + 96 + entry.chunks.len().saturating_mul(48)
}

/// Sends a folder's manifest snapshot using the default page byte budget.
pub async fn send_index_snapshot(
    send: &mut quinn::SendStream,
    folder_id: &str,
    entries: &[FileManifest],
    governor: &Arc<BandwidthGovernor>,
    scratch: &mut Vec<u8>,
) -> Result<(), SyncError> {
    send_index_snapshot_with_limit(
        send,
        folder_id,
        entries,
        SNAPSHOT_PAGE_TARGET_BYTES,
        governor,
        scratch,
    )
    .await
}

/// Sends a folder's manifest snapshot as a single `IndexSnapshot` or paginated `IndexSnapshotPage` frames.
pub async fn send_index_snapshot_with_limit(
    send: &mut quinn::SendStream,
    folder_id: &str,
    entries: &[FileManifest],
    max_page_bytes: usize,
    governor: &Arc<BandwidthGovernor>,
    scratch: &mut Vec<u8>,
) -> Result<(), SyncError> {
    let budget = max_page_bytes.max(1);
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    let mut page_bytes = 0usize;
    for (i, entry) in entries.iter().enumerate() {
        let est = estimate_manifest_wire_bytes(entry);
        if i > start && page_bytes.saturating_add(est) > budget {
            ranges.push((start, i));
            start = i;
            page_bytes = 0;
        }
        page_bytes = page_bytes.saturating_add(est);
    }
    if start < entries.len() || ranges.is_empty() {
        ranges.push((start, entries.len()));
    }

    if ranges.len() == 1 {
        let (s, e) = ranges[0];
        send_sync_frame_with_buf(
            send,
            &SyncMessage::IndexSnapshot {
                folder_id: folder_id.to_string(),
                entries: entries[s..e].to_vec(),
            },
            governor,
            scratch,
        )
        .await?;
    } else {
        let last_idx = ranges.len() - 1;
        for (idx, (s, e)) in ranges.into_iter().enumerate() {
            send_sync_frame_with_buf(
                send,
                &SyncMessage::IndexSnapshotPage {
                    folder_id: folder_id.to_string(),
                    entries: entries[s..e].to_vec(),
                    has_more: idx < last_idx,
                },
                governor,
                scratch,
            )
            .await?;
        }
    }
    Ok(())
}

struct SnapshotAccumulator {
    entries: Vec<FileManifest>,
    pages: usize,
    total_chunks: usize,
    total_bytes: usize,
}

impl SnapshotAccumulator {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            pages: 0,
            total_chunks: 0,
            total_bytes: 0,
        }
    }

    fn append_entries(&mut self, entries: Vec<FileManifest>) -> Result<(), SyncError> {
        if self.entries.len().saturating_add(entries.len()) > MAX_SNAPSHOT_ENTRIES {
            return Err(SyncError::TransferFailed(format!(
                "snapshot exceeds max entry limit ({MAX_SNAPSHOT_ENTRIES})"
            )));
        }
        let mut added_chunks = 0usize;
        let mut added_bytes = 0usize;
        for entry in &entries {
            added_chunks = added_chunks.saturating_add(entry.chunks.len());
            added_bytes = added_bytes.saturating_add(estimate_manifest_wire_bytes(entry));
        }
        if self.total_chunks.saturating_add(added_chunks) > MAX_SNAPSHOT_CHUNKS {
            return Err(SyncError::TransferFailed(format!(
                "snapshot exceeds max chunk limit ({MAX_SNAPSHOT_CHUNKS})"
            )));
        }
        if self.total_bytes.saturating_add(added_bytes) > MAX_SNAPSHOT_BYTES {
            return Err(SyncError::TransferFailed(format!(
                "snapshot exceeds max byte budget ({MAX_SNAPSHOT_BYTES})"
            )));
        }
        self.total_chunks += added_chunks;
        self.total_bytes += added_bytes;
        self.entries.extend(entries);
        Ok(())
    }

    /// Returns `Ok(true)` when the snapshot is complete, `Ok(false)` when more pages are expected.
    fn push_frame(&mut self, msg: SyncMessage) -> Result<bool, SyncError> {
        match msg {
            SyncMessage::IndexSnapshot { entries, .. } => {
                self.append_entries(entries)?;
                Ok(true)
            }
            SyncMessage::IndexSnapshotPage {
                entries, has_more, ..
            } => {
                self.pages = self.pages.saturating_add(1);
                if self.pages > MAX_SNAPSHOT_PAGES {
                    return Err(SyncError::TransferFailed(format!(
                        "snapshot exceeds max page limit ({MAX_SNAPSHOT_PAGES})"
                    )));
                }
                if entries.is_empty() && has_more {
                    return Err(SyncError::TransferFailed(
                        "empty snapshot page with has_more=true".into(),
                    ));
                }
                self.append_entries(entries)?;
                Ok(!has_more)
            }
            SyncMessage::Error { reason, .. } => Err(SyncError::TransferFailed(reason)),
            other => Err(SyncError::TransferFailed(format!(
                "expected IndexSnapshot, got {other:?}"
            ))),
        }
    }
}

/// Receives either a single `IndexSnapshot` or a sequence of `IndexSnapshotPage` frames.
pub async fn recv_index_snapshot(
    recv: &mut quinn::RecvStream,
    scratch: &mut Vec<u8>,
) -> Result<Vec<FileManifest>, SyncError> {
    let mut acc = SnapshotAccumulator::new();
    loop {
        let msg = recv_sync_frame_with_buf::<SyncMessage>(recv, scratch).await?;
        if acc.push_frame(msg)? {
            return Ok(acc.entries);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_encoding_matches_length_prefixed_postcard() {
        let msg = SyncMessage::ChunkResponse {
            folder_id: "docs".into(),
            rel_path: "a/b.txt".into(),
            chunk_index: 3,
            data: vec![1, 2, 3, 4],
        };
        let mut scratch = Vec::new();
        encode_sync_frame_into(&msg, &mut scratch).unwrap();
        let expected_payload = postcard::to_allocvec(&msg).unwrap();
        let len = u32::from_be_bytes(scratch[..4].try_into().unwrap()) as usize;
        assert_eq!(len, expected_payload.len());
        assert_eq!(&scratch[4..], expected_payload.as_slice());

        let decoded: SyncMessage = postcard::from_bytes(&scratch[4..]).unwrap();
        match decoded {
            SyncMessage::ChunkResponse {
                folder_id,
                rel_path,
                chunk_index,
                data,
            } => {
                assert_eq!(folder_id, "docs");
                assert_eq!(rel_path, "a/b.txt");
                assert_eq!(chunk_index, 3);
                assert_eq!(data, vec![1, 2, 3, 4]);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn chunk_unavailable_roundtrip() {
        let msg = SyncMessage::ChunkUnavailable {
            folder_id: "docs".into(),
            rel_path: "deck.pptx".into(),
            reason: "file locked".into(),
        };
        let mut scratch = Vec::new();
        encode_sync_frame_into(&msg, &mut scratch).unwrap();
        let decoded: SyncMessage = postcard::from_bytes(&scratch[4..]).unwrap();
        match decoded {
            SyncMessage::ChunkUnavailable {
                folder_id,
                rel_path,
                reason,
            } => {
                assert_eq!(folder_id, "docs");
                assert_eq!(rel_path, "deck.pptx");
                assert_eq!(reason, "file locked");
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn offer_at_drop_roundtrip() {
        let msg = TransferMessage::OfferAtDrop {
            transfer_id: "drop-1-1".into(),
            file_name: "video.mp4".into(),
            manifest: FileManifest {
                rel_path: "video.mp4".into(),
                size: 1234,
                mtime_unix_ms: 99,
                blake3_root: [0u8; 32],
                revision: 1,
                deleted: false,
                chunks: vec![],
            },
            drop_target: RemoteDropTarget {
                monitor_index: 1,
                x_norm: 32768,
                y_norm: 16384,
            },
        };
        let mut scratch = Vec::new();
        encode_sync_frame_into(&msg, &mut scratch).unwrap();
        let decoded: TransferMessage = postcard::from_bytes(&scratch[4..]).unwrap();
        match decoded {
            TransferMessage::OfferAtDrop {
                transfer_id,
                file_name,
                drop_target,
                ..
            } => {
                assert_eq!(transfer_id, "drop-1-1");
                assert_eq!(file_name, "video.mp4");
                assert_eq!(
                    drop_target,
                    RemoteDropTarget {
                        monitor_index: 1,
                        x_norm: 32768,
                        y_norm: 16384,
                    }
                );
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn index_snapshot_page_roundtrip() {
        let msg = SyncMessage::IndexSnapshotPage {
            folder_id: "docs".into(),
            entries: vec![FileManifest {
                rel_path: "a.txt".into(),
                size: 12,
                mtime_unix_ms: 1234,
                blake3_root: [0x55; 32],
                revision: 3,
                deleted: false,
                chunks: vec![],
            }],
            has_more: true,
        };
        let mut scratch = Vec::new();
        encode_sync_frame_into(&msg, &mut scratch).unwrap();
        let decoded: SyncMessage = postcard::from_bytes(&scratch[4..]).unwrap();
        match decoded {
            SyncMessage::IndexSnapshotPage {
                folder_id,
                entries,
                has_more,
            } => {
                assert_eq!(folder_id, "docs");
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].rel_path, "a.txt");
                assert!(has_more);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn snapshot_accumulator_rejects_empty_more_pages_and_enforces_budgets() {
        let sample = || FileManifest {
            rel_path: "a.txt".into(),
            size: 12,
            mtime_unix_ms: 1234,
            blake3_root: [0x55; 32],
            revision: 1,
            deleted: false,
            chunks: vec![],
        };

        // Empty page with has_more = true is rejected (prevents infinite loop).
        let mut acc = SnapshotAccumulator::new();
        assert!(
            acc.push_frame(SyncMessage::IndexSnapshotPage {
                folder_id: "docs".into(),
                entries: vec![],
                has_more: true,
            })
            .is_err()
        );

        // Empty final page is allowed.
        let mut acc = SnapshotAccumulator::new();
        assert!(
            acc.push_frame(SyncMessage::IndexSnapshotPage {
                folder_id: "docs".into(),
                entries: vec![],
                has_more: false,
            })
            .unwrap()
        );

        // Exceeding MAX_SNAPSHOT_PAGES is rejected.
        let mut acc = SnapshotAccumulator::new();
        for _ in 0..MAX_SNAPSHOT_PAGES {
            assert!(
                !acc.push_frame(SyncMessage::IndexSnapshotPage {
                    folder_id: "docs".into(),
                    entries: vec![sample()],
                    has_more: true,
                })
                .unwrap()
            );
        }
        assert!(
            acc.push_frame(SyncMessage::IndexSnapshotPage {
                folder_id: "docs".into(),
                entries: vec![sample()],
                has_more: false,
            })
            .is_err()
        );

        // Exceeding MAX_SNAPSHOT_CHUNKS is rejected.
        let mut acc = SnapshotAccumulator::new();
        acc.total_chunks = MAX_SNAPSHOT_CHUNKS;
        let mut one_chunk = sample();
        one_chunk.chunks.push(crate::ChunkInfo {
            index: 0,
            offset: 0,
            len: 1,
            blake3_hash: [0u8; 32],
        });
        assert!(
            acc.push_frame(SyncMessage::IndexSnapshot {
                folder_id: "docs".into(),
                entries: vec![one_chunk],
            })
            .is_err()
        );

        // Exceeding MAX_SNAPSHOT_BYTES is rejected.
        let mut acc = SnapshotAccumulator::new();
        acc.total_bytes = MAX_SNAPSHOT_BYTES;
        assert!(
            acc.push_frame(SyncMessage::IndexSnapshot {
                folder_id: "docs".into(),
                entries: vec![sample()],
            })
            .is_err()
        );
    }
}
