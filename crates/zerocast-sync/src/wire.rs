use std::sync::Arc;

use zerocast_net::BandwidthGovernor;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{FileManifest, SyncError};

/// First byte written on a QUIC bi-stream for ad-hoc resumable file transfers (`'F'`).
pub const TRANSFER_STREAM_MAGIC: u8 = 0x46;
/// First byte written on a QUIC bi-stream for folder sync sessions (`'S'`).
pub const SYNC_STREAM_MAGIC: u8 = 0x53;

const MAX_SYNC_FRAME_SIZE: usize = 8 * 1024 * 1024;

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
}

/// Serializes and sends one sync/transfer frame over QUIC, throttled by [`BandwidthGovernor`].
pub async fn send_sync_frame<T: Serialize>(
    send: &mut quinn::SendStream,
    msg: &T,
    governor: &Arc<BandwidthGovernor>,
) -> Result<(), SyncError> {
    let payload =
        postcard::to_allocvec(msg).map_err(|e| SyncError::Serialization(e.to_string()))?;
    if payload.len() > MAX_SYNC_FRAME_SIZE {
        return Err(SyncError::TransferFailed(format!(
            "frame size {} exceeds max",
            payload.len()
        )));
    }

    // Dynamic QoS Yield: throttle background transfer/sync when video/OBS streams are active.
    governor.acquire(payload.len() + 4).await;

    let len = payload.len() as u32;
    send.write_all(&len.to_be_bytes())
        .await
        .map_err(|e| zerocast_net::NetError::QuicTransport(e.to_string()))?;
    send.write_all(&payload)
        .await
        .map_err(|e| zerocast_net::NetError::QuicTransport(e.to_string()))?;
    Ok(())
}

/// Reads one length-prefixed sync/transfer frame from a QUIC stream.
pub async fn recv_sync_frame<T: DeserializeOwned>(
    recv: &mut quinn::RecvStream,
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
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf)
        .await
        .map_err(|e| zerocast_net::NetError::QuicTransport(e.to_string()))?;
    postcard::from_bytes(&buf).map_err(|e| SyncError::Serialization(e.to_string()))
}
