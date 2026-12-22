use serde::{Deserialize, Serialize};

use crate::{MAX_CONTROL_FRAME_SIZE, ProtocolError};

/// Role requested by a peer during the QUIC control handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum ClientRole {
    Control = 1,
    ObsViewOnly = 2,
    FileSync = 3,
}

impl ClientRole {
    /// Returns the canonical byte tag used in authentication HMAC transcripts.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Supported video codecs for remote desktop and OBS streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Hevc,
}

/// Server display output metadata advertised to connecting clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub is_primary: bool,
    pub origin_x: i32,
    pub origin_y: i32,
}

/// Stream parameters requested by a client or OBS source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamConfig {
    pub monitor_index: u32,
    pub codec: VideoCodec,
    pub target_bitrate_kbps: u32,
    pub target_fps: u32,
    pub fec_parity_packets: u8,
    pub audio_enabled: bool,
}

/// Control messages exchanged over QUIC `ControlStream(0)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlMessage {
    AuthHello {
        protocol_ver: u16,
        role: ClientRole,
        client_nonce: [u8; 32],
        client_name: String,
    },
    AuthChallenge {
        server_nonce: [u8; 32],
        salt: [u8; 16],
        server_name: String,
        monitors: Vec<MonitorInfo>,
    },
    AuthProof {
        hmac: [u8; 32],
    },
    AuthOk {
        udp_port: u16,
        session_token: u32,
        session_id: [u8; 16],
        active_monitors: Vec<MonitorInfo>,
        codecs: Vec<VideoCodec>,
        server_hmac: [u8; 32],
    },
    AuthError {
        reason: String,
    },
    StartStream(StreamConfig),
    StopStream,
    SwitchMonitor {
        monitor_index: u32,
    },
    RequestIdr {
        last_good_frame: u32,
    },
    ClipboardText {
        seq: u64,
        text: String,
    },
    KeepAlive {
        timestamp_us: u64,
    },
    KeepAliveAck {
        timestamp_us: u64,
    },
}

/// Serializes a control message with `postcard` and enforces the frame size limit.
pub fn encode_control_message(msg: &ControlMessage) -> Result<Vec<u8>, ProtocolError> {
    let bytes =
        postcard::to_allocvec(msg).map_err(|e| ProtocolError::Serialization(e.to_string()))?;
    if bytes.len() > MAX_CONTROL_FRAME_SIZE {
        return Err(ProtocolError::FrameTooLarge(bytes.len()));
    }
    Ok(bytes)
}

/// Deserializes a control message from `postcard` bytes.
pub fn decode_control_message(bytes: &[u8]) -> Result<ControlMessage, ProtocolError> {
    if bytes.len() > MAX_CONTROL_FRAME_SIZE {
        return Err(ProtocolError::FrameTooLarge(bytes.len()));
    }
    postcard::from_bytes(bytes).map_err(|e| ProtocolError::Serialization(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_message_roundtrip() {
        let msgs = vec![
            ControlMessage::AuthHello {
                protocol_ver: 1,
                role: ClientRole::Control,
                client_nonce: [0x11; 32],
                client_name: "laptop".into(),
            },
            ControlMessage::AuthChallenge {
                server_nonce: [0x22; 32],
                salt: [0x33; 16],
                server_name: "workstation".into(),
                monitors: vec![MonitorInfo {
                    index: 0,
                    name: "DISPLAY1".into(),
                    width: 2560,
                    height: 1440,
                    refresh_hz: 144,
                    is_primary: true,
                    origin_x: 0,
                    origin_y: 0,
                }],
            },
            ControlMessage::AuthProof { hmac: [0x44; 32] },
            ControlMessage::AuthOk {
                udp_port: 27801,
                session_token: 0xDEAD_BEEF,
                session_id: [0x55; 16],
                active_monitors: vec![],
                codecs: vec![VideoCodec::H264, VideoCodec::Hevc],
                server_hmac: [0x66; 32],
            },
            ControlMessage::StartStream(StreamConfig {
                monitor_index: 0,
                codec: VideoCodec::Hevc,
                target_bitrate_kbps: 40_000,
                target_fps: 144,
                fec_parity_packets: 1,
                audio_enabled: true,
            }),
            ControlMessage::ClipboardText {
                seq: 7,
                text: "hello world".into(),
            },
        ];

        for msg in msgs {
            let encoded = encode_control_message(&msg).expect("encode");
            let decoded = decode_control_message(&encoded).expect("decode");
            assert_eq!(msg, decoded);
        }
    }
}
