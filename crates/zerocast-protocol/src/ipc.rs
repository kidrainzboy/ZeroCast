use serde::{Deserialize, Serialize};

use crate::{MAX_CONTROL_FRAME_SIZE, ProtocolError};

/// Windows Named Pipe endpoint for GUI <-> background daemon IPC.
pub const IPC_PIPE_NAME: &str = r"\\.\pipe\zerocast-ipc";
/// Windows Named Pipe endpoint for Session-0 Service <-> Session-1 Desktop Agent IPC.
pub const AGENT_PIPE_NAME: &str = r"\\.\pipe\zerocast-agent";

/// Summary of a registered background sync folder returned over IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncFolderSummary {
    pub folder_id: String,
    pub root_dir: String,
    pub mode: String,
    pub peer_addr: String,
    pub file_count: usize,
}

/// Request sent from `zerocast-app` or CLI to `zerocast-daemon` over Named Pipe IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcRequest {
    GetStatus,
    ListSyncFolders,
    AddSyncFolder {
        folder_id: String,
        root_dir: String,
        mode: String,
        peer_addr: String,
        password: String,
    },
    RemoveSyncFolder {
        folder_id: String,
    },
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
        host_name: String,
        quic_port: u16,
        active_streams: u32,
        qos_limit_bps: Option<u64>,
        sync_folders: usize,
    },
    SyncFolders(Vec<SyncFolderSummary>),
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
