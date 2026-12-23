//! Networking layer for ZeroCast: mDNS discovery, QUIC TLS 1.3 + PSK auth,
//! raw UDP AEAD media/input transport, and dynamic QoS bandwidth governance.

pub mod error;
pub mod ipc;
pub mod mdns;
pub mod qos;
pub mod quic;
pub mod secrets;
pub mod tls;
pub mod udp;

pub use error::NetError;
pub use ipc::{IpcPipeServer, build_ipc_sddl, send_ipc_request};
pub use mdns::{DiscoveredServer, MdnsAdvertiser, MdnsBrowser};
pub use qos::{ActiveStreamGuard, BandwidthGovernor};
pub use quic::{
    AuthenticatedSession, ClientConnection, QuicClient, QuicServer, ServerConnection,
    recv_control_frame, send_control_frame,
};
pub use secrets::{
    DaemonSecrets, atomic_write_file, atomic_write_restricted_file, generate_random_secret,
    is_dpapi_protected, is_process_elevated, load_daemon_secrets, protect_secret_machine,
    protect_secret_user, quote_win32_arg, save_daemon_secrets, service_secrets_path,
    unprotect_secret,
};
pub use tls::{
    ServerIdentity, TofuCertVerifier, TofuStore, build_client_config, build_server_config,
};
pub use udp::{UdpSessionState, UdpTransport};
