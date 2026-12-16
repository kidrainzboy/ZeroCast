use std::{net::SocketAddr, sync::Arc};

use zerocast_protocol::{
    ClientRole, ControlMessage, EXPORTER_LABEL, MAX_CONTROL_FRAME_SIZE, MonitorInfo,
    PROTOCOL_VERSION, ProtocolError, UdpSessionKeys, VideoCodec, compute_auth_hmac,
    decode_control_message, derive_psk_key, encode_control_message, verify_auth_hmac,
};
use rand::RngCore;
use tracing::{debug, warn};

use crate::{
    NetError,
    tls::{
        CertRejectReason, HostIdentity, TofuCertVerifier, TofuStore, build_client_config,
        build_server_config,
    },
};

/// Result of a completed QUIC PSK handshake on either peer.
#[derive(Debug, Clone)]
pub struct AuthenticatedSession {
    pub session_token: u32,
    pub session_id: [u8; 16],
    pub role: ClientRole,
    pub peer_name: String,
    pub udp_keys: UdpSessionKeys,
    pub host_udp_port: u16,
    pub monitors: Vec<MonitorInfo>,
    pub codecs: Vec<VideoCodec>,
}

/// Active authenticated QUIC connection held by the Host.
pub struct HostConnection {
    pub connection: quinn::Connection,
    pub control_send: quinn::SendStream,
    pub control_recv: quinn::RecvStream,
    pub session: AuthenticatedSession,
}

/// Active authenticated QUIC connection held by the Client or OBS plugin.
pub struct ClientConnection {
    pub endpoint: quinn::Endpoint,
    pub connection: quinn::Connection,
    pub control_send: quinn::SendStream,
    pub control_recv: quinn::RecvStream,
    pub session: AuthenticatedSession,
}

/// Writes a length-prefixed `ControlMessage` frame to a QUIC stream.
pub async fn send_control_frame(
    send: &mut quinn::SendStream,
    msg: &ControlMessage,
) -> Result<(), NetError> {
    let payload = encode_control_message(msg)?;
    let len = u32::try_from(payload.len())
        .map_err(|_| ProtocolError::FrameTooLarge(payload.len()))?;
    send.write_all(&len.to_be_bytes())
        .await
        .map_err(|e| NetError::QuicTransport(e.to_string()))?;
    send.write_all(&payload)
        .await
        .map_err(|e| NetError::QuicTransport(e.to_string()))?;
    Ok(())
}

/// Reads a length-prefixed `ControlMessage` frame from a QUIC stream.
pub async fn recv_control_frame(recv: &mut quinn::RecvStream) -> Result<ControlMessage, NetError> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf)
        .await
        .map_err(|e| NetError::QuicTransport(e.to_string()))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_CONTROL_FRAME_SIZE {
        return Err(ProtocolError::FrameTooLarge(len).into());
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf)
        .await
        .map_err(|e| NetError::QuicTransport(e.to_string()))?;
    Ok(decode_control_message(&buf)?)
}

/// QUIC Host listener accepting TLS 1.3 + Argon2id PSK authenticated peers.
pub struct QuicHost {
    endpoint: quinn::Endpoint,
    host_name: String,
    password: String,
    host_udp_port: u16,
    monitors: Vec<MonitorInfo>,
    codecs: Vec<VideoCodec>,
}

impl QuicHost {
    pub fn bind(
        bind_addr: SocketAddr,
        identity: &HostIdentity,
        host_name: impl Into<String>,
        password: impl Into<String>,
        host_udp_port: u16,
        monitors: Vec<MonitorInfo>,
    ) -> Result<Self, NetError> {
        let server_config = build_server_config(identity)?;
        let endpoint = quinn::Endpoint::server(server_config, bind_addr)?;
        Ok(Self {
            endpoint,
            host_name: host_name.into(),
            password: password.into(),
            host_udp_port,
            monitors,
            codecs: vec![VideoCodec::H264, VideoCodec::Hevc],
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, NetError> {
        Ok(self.endpoint.local_addr()?)
    }

    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"host shutdown");
    }

    /// Accepts one incoming QUIC connection and runs the PSK challenge-response handshake.
    pub async fn accept_authenticated(&self) -> Result<HostConnection, NetError> {
        let incoming = self
            .endpoint
            .accept()
            .await
            .ok_or_else(|| NetError::QuicTransport("endpoint closed".into()))?;
        let connection = incoming
            .await
            .map_err(|e| NetError::QuicConnect(e.to_string()))?;

        let (mut send, mut recv) = connection
            .accept_bi()
            .await
            .map_err(|e| NetError::QuicTransport(e.to_string()))?;

        let hello = recv_control_frame(&mut recv).await?;
        let (role, client_nonce, client_name) = match hello {
            ControlMessage::AuthHello {
                protocol_ver,
                role,
                client_nonce,
                client_name,
            } => {
                if protocol_ver != PROTOCOL_VERSION {
                    let _ = send_control_frame(
                        &mut send,
                        &ControlMessage::AuthError {
                            reason: format!("unsupported protocol version {protocol_ver}"),
                        },
                    )
                    .await;
                    let _ = send.finish();
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_millis(200),
                        connection.closed(),
                    )
                    .await;
                    return Err(ProtocolError::InvalidVersion(protocol_ver).into());
                }
                (role, client_nonce, client_name)
            }
            other => {
                return Err(NetError::AuthRejected(format!(
                    "expected AuthHello, got {other:?}"
                )));
            }
        };

        let mut server_nonce = [0u8; 32];
        let mut salt = [0u8; 16];
        let mut session_id = [0u8; 16];
        let session_token = {
            let mut rng = rand::thread_rng();
            rng.fill_bytes(&mut server_nonce);
            rng.fill_bytes(&mut salt);
            rng.fill_bytes(&mut session_id);
            loop {
                let tok = rng.next_u32();
                if tok != 0 {
                    break tok;
                }
            }
        };

        send_control_frame(
            &mut send,
            &ControlMessage::AuthChallenge {
                server_nonce,
                salt,
                host_name: self.host_name.clone(),
                monitors: self.monitors.clone(),
            },
        )
        .await?;

        let proof_msg = recv_control_frame(&mut recv).await?;
        let proof = match proof_msg {
            ControlMessage::AuthProof { hmac } => hmac,
            other => {
                return Err(NetError::AuthRejected(format!(
                    "expected AuthProof, got {other:?}"
                )));
            }
        };

        let password = self.password.clone();
        let psk_key = tokio::task::spawn_blocking(move || derive_psk_key(&password, &salt))
            .await
            .map_err(|e| NetError::AuthRejected(format!("argon2 task failed: {e}")))??;

        if !verify_auth_hmac(&psk_key, &client_nonce, &server_nonce, role, &proof) {
            warn!(%client_name, ?role, "PSK authentication rejected");
            let _ = send_control_frame(
                &mut send,
                &ControlMessage::AuthError {
                    reason: "invalid host password".into(),
                },
            )
            .await;
            let _ = send.finish();
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(200),
                connection.closed(),
            )
            .await;
            return Err(NetError::AuthRejected("invalid host password".into()));
        }

        let mut exporter = [0u8; 64];
        connection
            .export_keying_material(&mut exporter, EXPORTER_LABEL, &session_id)
            .map_err(|e| NetError::Tls(format!("TLS exporter failed: {e:?}")))?;
        let udp_keys = UdpSessionKeys::from_exporter_material(&exporter);

        send_control_frame(
            &mut send,
            &ControlMessage::AuthOk {
                udp_port: self.host_udp_port,
                session_token,
                session_id,
                active_monitors: self.monitors.clone(),
                codecs: self.codecs.clone(),
            },
        )
        .await?;

        debug!(
            %client_name,
            ?role,
            session_token,
            "authenticated QUIC control session established"
        );

        Ok(HostConnection {
            connection,
            control_send: send,
            control_recv: recv,
            session: AuthenticatedSession {
                session_token,
                session_id,
                role,
                peer_name: client_name,
                udp_keys,
                host_udp_port: self.host_udp_port,
                monitors: self.monitors.clone(),
                codecs: self.codecs.clone(),
            },
        })
    }
}

/// QUIC client helper for connecting and authenticating with a ZeroCast Host.
pub struct QuicClient;

impl QuicClient {
    #[allow(clippy::too_many_arguments)]
    pub async fn connect_and_authenticate(
        addr: SocketAddr,
        host_key: &str,
        password: &str,
        role: ClientRole,
        client_name: &str,
        tofu_store: TofuStore,
        auto_trust_on_first_use: bool,
    ) -> Result<ClientConnection, NetError> {
        let verifier = Arc::new(TofuCertVerifier::new(
            host_key,
            tofu_store,
            auto_trust_on_first_use,
        ));
        let client_config = build_client_config(verifier.clone())?;

        let bind_addr: SocketAddr = if addr.is_ipv6() {
            "[::]:0".parse().expect("valid v6 unspecified")
        } else {
            "0.0.0.0:0".parse().expect("valid v4 unspecified")
        };

        let mut endpoint = quinn::Endpoint::client(bind_addr)?;
        endpoint.set_default_client_config(client_config);

        let connecting = endpoint
            .connect(addr, "zerocast.local")
            .map_err(|e| NetError::QuicConnect(e.to_string()))?;

        let connection = match connecting.await {
            Ok(conn) => conn,
            Err(err) => {
                if let Some(rejection) = verifier.take_rejection() {
                    return Err(match rejection {
                        CertRejectReason::Mismatch { expected, actual } => {
                            NetError::CertFingerprintMismatch {
                                host_key: host_key.to_string(),
                                expected,
                                actual,
                            }
                        }
                        CertRejectReason::Untrusted { actual } => NetError::UntrustedHost {
                            host_key: host_key.to_string(),
                            actual,
                        },
                    });
                }
                return Err(NetError::QuicConnect(err.to_string()));
            }
        };

        let (mut send, mut recv) = connection
            .open_bi()
            .await
            .map_err(|e| NetError::QuicTransport(e.to_string()))?;

        let mut client_nonce = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut client_nonce);

        send_control_frame(
            &mut send,
            &ControlMessage::AuthHello {
                protocol_ver: PROTOCOL_VERSION,
                role,
                client_nonce,
                client_name: client_name.to_string(),
            },
        )
        .await?;

        let challenge = recv_control_frame(&mut recv).await?;
        let (server_nonce, salt, host_name, _monitors) = match challenge {
            ControlMessage::AuthChallenge {
                server_nonce,
                salt,
                host_name,
                monitors,
            } => (server_nonce, salt, host_name, monitors),
            ControlMessage::AuthError { reason } => return Err(NetError::AuthRejected(reason)),
            other => {
                return Err(NetError::AuthRejected(format!(
                    "expected AuthChallenge, got {other:?}"
                )));
            }
        };

        let pw = password.to_string();
        let psk_key = tokio::task::spawn_blocking(move || derive_psk_key(&pw, &salt))
            .await
            .map_err(|e| NetError::AuthRejected(format!("argon2 task failed: {e}")))??;
        let hmac = compute_auth_hmac(&psk_key, &client_nonce, &server_nonce, role);

        send_control_frame(&mut send, &ControlMessage::AuthProof { hmac }).await?;

        let ok_msg = recv_control_frame(&mut recv).await?;
        match ok_msg {
            ControlMessage::AuthOk {
                udp_port,
                session_token,
                session_id,
                active_monitors,
                codecs,
            } => {
                let mut exporter = [0u8; 64];
                connection
                    .export_keying_material(&mut exporter, EXPORTER_LABEL, &session_id)
                    .map_err(|e| NetError::Tls(format!("TLS exporter failed: {e:?}")))?;
                let udp_keys = UdpSessionKeys::from_exporter_material(&exporter);

                Ok(ClientConnection {
                    endpoint,
                    connection,
                    control_send: send,
                    control_recv: recv,
                    session: AuthenticatedSession {
                        session_token,
                        session_id,
                        role,
                        peer_name: host_name,
                        udp_keys,
                        host_udp_port: udp_port,
                        monitors: active_monitors,
                        codecs,
                    },
                })
            }
            ControlMessage::AuthError { reason } => Err(NetError::AuthRejected(reason)),
            other => Err(NetError::AuthRejected(format!(
                "expected AuthOk, got {other:?}"
            ))),
        }
    }
}
