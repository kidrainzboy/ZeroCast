//! Networking layer for ZeroCast: mDNS discovery, QUIC TLS 1.3 + PSK auth,
//! raw UDP AEAD media/input transport, and dynamic QoS bandwidth governance.

pub mod error;
pub mod ipc;
pub mod mdns;
pub mod qos;
pub mod quic;
pub mod tls;
pub mod udp;

pub use error::NetError;
pub use ipc::{IpcPipeServer, send_ipc_request};
pub use mdns::{DiscoveredServer, MdnsAdvertiser, MdnsBrowser};
pub use qos::BandwidthGovernor;
pub use quic::{
    AuthenticatedSession, ClientConnection, QuicClient, QuicServer, ServerConnection,
    recv_control_frame, send_control_frame,
};
pub use tls::{
    ServerIdentity, TofuCertVerifier, TofuStore, build_client_config, build_server_config,
};
pub use udp::{UdpSessionState, UdpTransport};
