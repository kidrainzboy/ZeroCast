//! Wire protocol, cryptographic auth, UDP AEAD framing, and XOR FEC for ZeroCast.

pub mod auth;
pub mod control;
pub mod error;
pub mod fec;
pub mod ipc;
pub mod udp;

pub use auth::{
    AUTH_BINDING_EXPORTER_LABEL, AUTH_DOMAIN_SEP, AUTH_SERVER_DOMAIN_SEP, EXPORTER_LABEL,
    UdpSessionKeys, cert_fingerprint_prefix_hex, cert_fingerprint_sha256, compute_auth_hmac,
    compute_server_auth_hmac, derive_psk_key, verify_auth_hmac, verify_server_auth_hmac,
};
pub use control::{
    ClientRole, ControlMessage, MonitorInfo, StreamConfig, VideoCodec, decode_control_message,
    encode_control_message,
};
pub use error::ProtocolError;
pub use fec::{
    ReassembledFrame, ReassemblyOutput, VIDEO_CHUNK_HEADER_SIZE, VIDEO_MAX_FRAG_PAYLOAD,
    VideoFramePacketizer, VideoReassembler,
};
pub use ipc::{
    DaemonTransferSummary, IPC_PIPE_NAME, IpcRequest, IpcResponse, SyncFolderSummary,
    SyncPeerConfig, SyncPeerState, decode_ipc_request, decode_ipc_response, encode_ipc_request,
    encode_ipc_response,
};
pub use udp::{
    AudioOpusHeader, FeedbackPayload, InputEventPayload, ReplayWindow, UdpCipher, UdpHeader,
    UdpPacketType, VIDEO_FLAG_H264, VIDEO_FLAG_HEVC, VIDEO_FLAG_KEYFRAME, VideoChunkHeader,
};

/// Wire protocol version.
pub const PROTOCOL_VERSION: u16 = 2;
/// Default QUIC control/file-transfer port.
pub const DEFAULT_QUIC_PORT: u16 = 27800;
/// Default raw UDP media/input port.
pub const DEFAULT_UDP_PORT: u16 = 27801;
/// mDNS-SD service type for LAN discovery.
pub const MDNS_SERVICE_TYPE: &str = "_zerocast._udp.local.";
/// ALPN protocol identifier for QUIC TLS 1.3 negotiation.
pub const ALPN_PROTOCOL: &[u8] = b"zerocast/1";
/// Maximum total UDP datagram size (MTU-safe).
pub const UDP_MAX_PACKET_SIZE: usize = 1200;
/// Fixed UDP header size in bytes.
pub const UDP_HEADER_SIZE: usize = 16;
/// ChaCha20-Poly1305 authentication tag size in bytes.
pub const AEAD_TAG_SIZE: usize = 16;
/// Maximum encrypted plaintext payload inside a single UDP packet.
pub const UDP_MAX_PAYLOAD_SIZE: usize = UDP_MAX_PACKET_SIZE - UDP_HEADER_SIZE - AEAD_TAG_SIZE;
/// Maximum length of a single control frame over QUIC (1 MiB).
pub const MAX_CONTROL_FRAME_SIZE: usize = 1024 * 1024;
