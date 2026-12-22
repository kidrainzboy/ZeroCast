use serde::{Deserialize, Serialize};

use crate::{MAX_CONTROL_FRAME_SIZE, ProtocolError};

/// Windows Named Pipe endpoint for GUI <-> background daemon IPC.
pub const IPC_PIPE_NAME: &str = r"\\.\pipe\zerocast-ipc";

/// Configured remote peer for a registered sync folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncPeerConfig {
    pub addr: String,
    pub password: String,
    pub display_name: String,
}

/// Live per-peer sync status reported by `zerocast-daemon`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncPeerState {
    pub addr: String,
    pub display_name: String,
    /// One of `"idle"`, `"syncing"`, `"synced"`, `"error"`.
    pub state: String,
    pub last_sync_unix: Option<u64>,
    pub last_error: Option<String>,
    pub last_downloaded: usize,
    pub last_uploaded: usize,
}

/// Summary of a registered background sync folder returned over IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncFolderSummary {
    pub folder_id: String,
    pub root_dir: String,
    pub mode: String,
    pub paused: bool,
    pub peers: Vec<SyncPeerState>,
    pub peer_configs: Vec<SyncPeerConfig>,
    pub file_count: usize,
    pub syncing: bool,
    pub last_sync_unix: Option<u64>,
    pub last_error: Option<String>,
}

/// Active or recent daemon file transfer summary returned over IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonTransferSummary {
    pub transfer_id: String,
    pub peer_addr: String,
    pub file_name: String,
    /// `"send"` or `"recv"`.
    pub direction: String,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    pub done: bool,
    pub error: Option<String>,
}

/// Request sent from `zerocast-app` or CLI to `zerocast-daemon` over Named Pipe IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcRequest {
    GetStatus,
    SetCapabilities {
        screen_sharing_enabled: bool,
        file_sync_enabled: bool,
    },
    SetPasswords {
        screen_password: Option<String>,
        sync_password: Option<String>,
    },
    SetRecvDir {
        recv_dir: String,
    },
    ListSyncFolders,
    UpsertSyncFolder {
        folder_id: String,
        root_dir: String,
        mode: String,
        paused: bool,
        peers: Vec<SyncPeerConfig>,
    },
    RemoveSyncFolder {
        folder_id: String,
    },
    SetSyncFolderPaused {
        folder_id: String,
        paused: bool,
    },
    TriggerSyncNow {
        folder_id: Option<String>,
    },
    ListTransfers,
    ClearTransfers,
    TriggerAdHocSend {
        peer_addr: String,
        password: String,
        file_path: String,
    },
    ShutdownDaemon,
}

/// Response returned by `zerocast-daemon` over Named Pipe IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcResponse {
    Status {
        server_name: String,
        quic_port: u16,
        udp_port: u16,
        screen_sharing_enabled: bool,
        file_sync_enabled: bool,
        recv_dir: String,
        active_streams: u32,
        qos_limit_bps: Option<u64>,
        sync_folders: usize,
        elevated: bool,
        running_as_service: bool,
    },
    SyncFolders(Vec<SyncFolderSummary>),
    Transfers(Vec<DaemonTransferSummary>),
    Ok {
        message: String,
    },
    Error {
        message: String,
    },
}

pub fn encode_ipc_request(req: &IpcRequest) -> Result<Vec<u8>, ProtocolError> {
    let bytes =
        postcard::to_allocvec(req).map_err(|e| ProtocolError::Serialization(e.to_string()))?;
    if bytes.len() > MAX_CONTROL_FRAME_SIZE {
        return Err(ProtocolError::FrameTooLarge(bytes.len()));
    }
    Ok(bytes)
}

pub fn decode_ipc_request(bytes: &[u8]) -> Result<IpcRequest, ProtocolError> {
    if bytes.len() > MAX_CONTROL_FRAME_SIZE {
        return Err(ProtocolError::FrameTooLarge(bytes.len()));
    }
    postcard::from_bytes(bytes).map_err(|e| ProtocolError::Serialization(e.to_string()))
}

pub fn encode_ipc_response(resp: &IpcResponse) -> Result<Vec<u8>, ProtocolError> {
    let bytes =
        postcard::to_allocvec(resp).map_err(|e| ProtocolError::Serialization(e.to_string()))?;
    if bytes.len() > MAX_CONTROL_FRAME_SIZE {
        return Err(ProtocolError::FrameTooLarge(bytes.len()));
    }
    Ok(bytes)
}

pub fn decode_ipc_response(bytes: &[u8]) -> Result<IpcResponse, ProtocolError> {
    if bytes.len() > MAX_CONTROL_FRAME_SIZE {
        return Err(ProtocolError::FrameTooLarge(bytes.len()));
    }
    postcard::from_bytes(bytes).map_err(|e| ProtocolError::Serialization(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_passwords_ipc_roundtrip() {
        let full = IpcRequest::SetPasswords {
            screen_password: Some("screen-123".to_string()),
            sync_password: Some("sync-456".to_string()),
        };
        let decoded = decode_ipc_request(&encode_ipc_request(&full).unwrap()).unwrap();
        assert_eq!(decoded, full);

        let partial = IpcRequest::SetPasswords {
            screen_password: None,
            sync_password: Some("only-sync".to_string()),
        };
        let decoded_partial = decode_ipc_request(&encode_ipc_request(&partial).unwrap()).unwrap();
        assert_eq!(decoded_partial, partial);
    }

    #[test]
    fn clear_transfers_ipc_roundtrip() {
        let req = IpcRequest::ClearTransfers;
        let decoded = decode_ipc_request(&encode_ipc_request(&req).unwrap()).unwrap();
        assert_eq!(decoded, req);
    }
}
