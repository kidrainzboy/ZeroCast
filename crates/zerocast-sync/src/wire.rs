use std::sync::Arc;

use zerocast_net::BandwidthGovernor;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{DEFAULT_CHUNK_SIZE, FileManifest, SyncError};

/// First byte written on a QUIC bi-stream for ad-hoc resumable file transfers (`'F'`).
pub const TRANSFER_STREAM_MAGIC: u8 = 0x46;
/// First byte written on a QUIC bi-stream for folder sync sessions (`'S'`).
pub const SYNC_STREAM_MAGIC: u8 = 0x53;

const MAX_SYNC_FRAME_SIZE: usize = 8 * 1024 * 1024;
const SCRATCH_SHRINK_THRESHOLD: usize = 2 * 1024 * 1024;
const SCRATCH_TARGET_CAP: usize = DEFAULT_CHUNK_SIZE + 1024;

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

    send.write_all(scratch)
        .await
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
    recv.read_exact(&mut len_buf)
        .await
        .map_err(|e| zerocast_net::NetError::QuicTransport(e.to_string()))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_SYNC_FRAME_SIZE {
        return Err(SyncError::TransferFailed(format!(
            "incoming frame size {len} exceeds max"
        )));
    }
    scratch.resize(len, 0);
    recv.read_exact(scratch)
        .await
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
}
