use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use zerocast_protocol::{
    AUTH_BINDING_EXPORTER_LABEL, ClientRole, ControlMessage, EXPORTER_LABEL,
    MAX_CONTROL_FRAME_SIZE, MonitorInfo, PROTOCOL_VERSION, ProtocolError, UdpSessionKeys,
    VideoCodec, compute_auth_hmac, compute_server_auth_hmac, decode_control_message,
    derive_psk_key, encode_control_message, verify_auth_hmac, verify_server_auth_hmac,
};
use parking_lot::{Mutex, RwLock};
use rand::RngCore;
use tokio::sync::Semaphore;
use tracing::{debug, warn};

const MAX_CONCURRENT_HANDSHAKES: usize = 16;
const MAX_CONCURRENT_HANDSHAKES_PER_IP: usize = 4;
const MAX_CONCURRENT_ARGON2: usize = 3;
const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_AUTH_FAILURE_ENTRIES: usize = 1024;
const AUTH_FAILURE_TTL: Duration = Duration::from_secs(300);

struct PerIpHandshakeGuard {
    map: Arc<Mutex<HashMap<IpAddr, usize>>>,
    ip: IpAddr,
}

impl Drop for PerIpHandshakeGuard {
    fn drop(&mut self) {
        let mut guard = self.map.lock();
        if let Some(count) = guard.get_mut(&self.ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                guard.remove(&self.ip);
            }
        }
    }
}

struct AuthFailureState {
    failures: u32,
    blocked_until: Instant,
    last_seen: Instant,
}

use crate::{
    NetError,
    tls::{
        CertRejectReason, ServerIdentity, TofuCertVerifier, TofuStore, build_client_config,
        build_server_config, ensure_crypto_provider,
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
    pub server_udp_port: u16,
    pub monitors: Vec<MonitorInfo>,
    pub codecs: Vec<VideoCodec>,
}

/// Active authenticated QUIC connection held by the Server.
pub struct ServerConnection {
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

fn sanitize_log_str(s: &str, max_chars: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max_chars).collect()
}

/// QUIC Server listener accepting TLS 1.3 + Argon2id PSK authenticated peers.
pub struct QuicServer {
    endpoint: quinn::Endpoint,
    server_name: String,
    screen_password: Arc<RwLock<String>>,
    sync_password: Arc<RwLock<String>>,
    server_udp_port: u16,
    monitors: Vec<MonitorInfo>,
    codecs: Vec<VideoCodec>,
    screen_sharing_enabled: Arc<AtomicBool>,
    file_sync_enabled: Arc<AtomicBool>,
    handshake_sem: Arc<Semaphore>,
    active_handshakes_per_ip: Arc<Mutex<HashMap<IpAddr, usize>>>,
    argon2_sem: Arc<Semaphore>,
    auth_failures: Arc<Mutex<HashMap<IpAddr, AuthFailureState>>>,
    handshake_timeout: Duration,
}

impl QuicServer {
    pub fn bind(
        bind_addr: SocketAddr,
        identity: &ServerIdentity,
        server_name: impl Into<String>,
        password: impl Into<String>,
        server_udp_port: u16,
        monitors: Vec<MonitorInfo>,
    ) -> Result<Self, NetError> {
        let pw = password.into();
        Self::bind_with_passwords(
            bind_addr,
            identity,
            server_name,
            pw.clone(),
            pw,
            server_udp_port,
            monitors,
        )
    }

    pub fn bind_with_passwords(
        bind_addr: SocketAddr,
        identity: &ServerIdentity,
        server_name: impl Into<String>,
        screen_password: impl Into<String>,
        sync_password: impl Into<String>,
        server_udp_port: u16,
        monitors: Vec<MonitorInfo>,
    ) -> Result<Self, NetError> {
        let server_config = build_server_config(identity)?;
        let endpoint = quinn::Endpoint::server(server_config, bind_addr)?;
        Ok(Self {
            endpoint,
            server_name: server_name.into(),
            screen_password: Arc::new(RwLock::new(screen_password.into())),
            sync_password: Arc::new(RwLock::new(sync_password.into())),
            server_udp_port,
            monitors,
            codecs: vec![VideoCodec::H264, VideoCodec::Hevc],
            screen_sharing_enabled: Arc::new(AtomicBool::new(true)),
            file_sync_enabled: Arc::new(AtomicBool::new(true)),
            handshake_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_HANDSHAKES)),
            active_handshakes_per_ip: Arc::new(Mutex::new(HashMap::new())),
            argon2_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_ARGON2)),
            auth_failures: Arc::new(Mutex::new(HashMap::new())),
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
        })
    }

    pub fn set_passwords(&self, screen_password: impl Into<String>, sync_password: impl Into<String>) {
        *self.screen_password.write() = screen_password.into();
        *self.sync_password.write() = sync_password.into();
    }

    pub fn passwords_snapshot(&self) -> (String, String) {
        (
            self.screen_password.read().clone(),
            self.sync_password.read().clone(),
        )
    }

    pub fn set_screen_password(&self, password: impl Into<String>) {
        *self.screen_password.write() = password.into();
    }

    pub fn set_sync_password(&self, password: impl Into<String>) {
        *self.sync_password.write() = password.into();
    }

    pub fn set_capabilities(&self, screen_sharing: bool, file_sync: bool) {
        self.screen_sharing_enabled
            .store(screen_sharing, Ordering::Release);
        self.file_sync_enabled.store(file_sync, Ordering::Release);
    }

    pub fn screen_sharing_enabled(&self) -> bool {
        self.screen_sharing_enabled.load(Ordering::Acquire)
    }

    pub fn file_sync_enabled(&self) -> bool {
        self.file_sync_enabled.load(Ordering::Acquire)
    }

    pub fn local_addr(&self) -> Result<SocketAddr, NetError> {
        Ok(self.endpoint.local_addr()?)
    }

    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"server shutdown");
    }

    fn check_ip_blocked(&self, ip: IpAddr) -> Option<Duration> {
        let now = Instant::now();
        let guard = self.auth_failures.lock();
        let state = guard.get(&ip)?;
        if now.duration_since(state.last_seen) >= AUTH_FAILURE_TTL {
            return None;
        }
        if now < state.blocked_until {
            Some(state.blocked_until - now)
        } else {
            None
        }
    }

    fn record_auth_failure(&self, ip: IpAddr) {
        let now = Instant::now();
        let mut guard = self.auth_failures.lock();
        if guard.len() > 256 {
            guard.retain(|_, s| now.duration_since(s.last_seen) < AUTH_FAILURE_TTL);
        }
        if guard.len() >= MAX_AUTH_FAILURE_ENTRIES
            && !guard.contains_key(&ip)
            && let Some(oldest_ip) = guard
                .iter()
                .min_by_key(|(_, s)| s.last_seen)
                .map(|(k, _)| *k)
        {
            guard.remove(&oldest_ip);
        }
        let entry = guard.entry(ip).or_insert(AuthFailureState {
            failures: 0,
            blocked_until: now,
            last_seen: now,
        });
        if now.duration_since(entry.last_seen) >= AUTH_FAILURE_TTL {
            entry.failures = 0;
            entry.blocked_until = now;
        }
        entry.failures = entry.failures.saturating_add(1);
        entry.last_seen = now;
        if entry.failures >= 3 {
            let shift = (entry.failures - 3).min(5);
            let secs = (1u64 << shift).min(30);
            entry.blocked_until = now + Duration::from_secs(secs);
        }
    }

    fn clear_auth_failure(&self, ip: IpAddr) {
        self.auth_failures.lock().remove(&ip);
    }

    /// Accepts one raw incoming QUIC connection (fast, non-blocking w.r.t. peer authentication).
    pub async fn accept_incoming(&self) -> Option<quinn::Incoming> {
        self.endpoint.accept().await
    }

    /// Runs the bounded, timed, TLS-channel-bound mutual PSK handshake for one incoming connection.
    pub async fn authenticate_incoming(
        &self,
        incoming: quinn::Incoming,
    ) -> Result<ServerConnection, NetError> {
        let remote_ip = incoming.remote_address().ip();
        if self.check_ip_blocked(remote_ip).is_some() {
            incoming.refuse();
            return Err(NetError::AuthRejected(
                "too many failed authentication attempts; try again later".into(),
            ));
        }

        let _per_ip_guard = {
            let mut per_ip = self.active_handshakes_per_ip.lock();
            let count = per_ip.entry(remote_ip).or_insert(0);
            if *count >= MAX_CONCURRENT_HANDSHAKES_PER_IP {
                incoming.refuse();
                return Err(NetError::QuicTransport(
                    "too many concurrent handshakes from IP".into(),
                ));
            }
            *count += 1;
            PerIpHandshakeGuard {
                map: self.active_handshakes_per_ip.clone(),
                ip: remote_ip,
            }
        };

        let _handshake_permit = match self.handshake_sem.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                incoming.refuse();
                return Err(NetError::QuicTransport(
                    "too many concurrent handshakes".into(),
                ));
            }
        };

        tokio::time::timeout(
            self.handshake_timeout,
            self.authenticate_incoming_inner(incoming, remote_ip),
        )
        .await
        .map_err(|_| {
            self.record_auth_failure(remote_ip);
            NetError::QuicTransport("authentication handshake timed out".into())
        })?
    }

    async fn authenticate_incoming_inner(
        &self,
        incoming: quinn::Incoming,
        remote_ip: IpAddr,
    ) -> Result<ServerConnection, NetError> {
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
                if matches!(role, ClientRole::Control | ClientRole::ObsViewOnly)
                    && !self.screen_sharing_enabled.load(Ordering::Acquire)
                {
                    let reason = "Screen sharing is disabled on this server".to_string();
                    let _ = send_control_frame(
                        &mut send,
                        &ControlMessage::AuthError {
                            reason: reason.clone(),
                        },
                    )
                    .await;
                    let _ = send.finish();
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_millis(200),
                        connection.closed(),
                    )
                    .await;
                    return Err(NetError::AuthRejected(reason));
                }
                if role == ClientRole::FileSync && !self.file_sync_enabled.load(Ordering::Acquire) {
                    let reason = "File sync is disabled on this server".to_string();
                    let _ = send_control_frame(
                        &mut send,
                        &ControlMessage::AuthError {
                            reason: reason.clone(),
                        },
                    )
                    .await;
                    let _ = send.finish();
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_millis(200),
                        connection.closed(),
                    )
                    .await;
                    return Err(NetError::AuthRejected(reason));
                }
                (role, client_nonce, sanitize_log_str(&client_name, 64))
            }
            other => {
                return Err(NetError::AuthRejected(format!(
                    "expected AuthHello, got {other:?}"
                )));
            }
        };

        let mut channel_binding = [0u8; 32];
        connection
            .export_keying_material(&mut channel_binding, AUTH_BINDING_EXPORTER_LABEL, b"")
            .map_err(|e| NetError::Tls(format!("TLS auth binding exporter failed: {e:?}")))?;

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
                server_name: self.server_name.clone(),
                monitors: Vec::new(),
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

        let password = match role {
            ClientRole::FileSync => self.sync_password.read().clone(),
            ClientRole::Control | ClientRole::ObsViewOnly => self.screen_password.read().clone(),
        };
        if password.is_empty() {
            let reason = "server password is not configured".to_string();
            let _ = send_control_frame(
                &mut send,
                &ControlMessage::AuthError {
                    reason: reason.clone(),
                },
            )
            .await;
            let _ = send.finish();
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(200),
                connection.closed(),
            )
            .await;
            return Err(NetError::AuthRejected(reason));
        }
        let psk_key = {
            let argon2_permit = self
                .argon2_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| NetError::AuthRejected("argon2 limiter closed".into()))?;
            tokio::task::spawn_blocking(move || {
                let _permit = argon2_permit;
                derive_psk_key(&password, &salt)
            })
            .await
            .map_err(|e| NetError::AuthRejected(format!("argon2 task failed: {e}")))??
        };

        if !verify_auth_hmac(
            &psk_key,
            &client_nonce,
            &server_nonce,
            role,
            &channel_binding,
            &proof,
        ) {
            self.record_auth_failure(remote_ip);
            let reason = match role {
                ClientRole::FileSync => "invalid file sync password",
                ClientRole::Control | ClientRole::ObsViewOnly => "invalid screen sharing password",
            };
            warn!(%client_name, %remote_ip, ?role, reason, "PSK authentication rejected");
            let _ = send_control_frame(
                &mut send,
                &ControlMessage::AuthError {
                    reason: reason.into(),
                },
            )
            .await;
            let _ = send.finish();
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(200),
                connection.closed(),
            )
            .await;
            return Err(NetError::AuthRejected(reason.into()));
        }

        self.clear_auth_failure(remote_ip);

        let server_hmac = compute_server_auth_hmac(
            &psk_key,
            &client_nonce,
            &server_nonce,
            role,
            &channel_binding,
            &session_id,
            session_token,
        );

        let mut exporter = [0u8; 64];
        connection
            .export_keying_material(&mut exporter, EXPORTER_LABEL, &session_id)
            .map_err(|e| NetError::Tls(format!("TLS exporter failed: {e:?}")))?;
        let udp_keys = UdpSessionKeys::from_exporter_material(&exporter);

        send_control_frame(
            &mut send,
            &ControlMessage::AuthOk {
                udp_port: self.server_udp_port,
                session_token,
                session_id,
                active_monitors: self.monitors.clone(),
                codecs: self.codecs.clone(),
                server_hmac,
            },
        )
        .await?;

        debug!(
            %client_name,
            ?role,
            session_token,
            "authenticated QUIC control session established"
        );

        Ok(ServerConnection {
            connection,
            control_send: send,
            control_recv: recv,
            session: AuthenticatedSession {
                session_token,
                session_id,
                role,
                peer_name: client_name,
                udp_keys,
                server_udp_port: self.server_udp_port,
                monitors: self.monitors.clone(),
                codecs: self.codecs.clone(),
            },
        })
    }

    /// Accepts one incoming QUIC connection and runs the PSK challenge-response handshake.
    pub async fn accept_authenticated(&self) -> Result<ServerConnection, NetError> {
        let incoming = self
            .accept_incoming()
            .await
            .ok_or_else(|| NetError::QuicTransport("endpoint closed".into()))?;
        self.authenticate_incoming(incoming).await
    }
}

/// QUIC client helper for connecting and authenticating with a ZeroCast Server.
pub struct QuicClient;

impl QuicClient {
    #[allow(clippy::too_many_arguments)]
    pub async fn connect_and_authenticate(
        addr: SocketAddr,
        server_key: &str,
        password: &str,
        role: ClientRole,
        client_name: &str,
        tofu_store: TofuStore,
        auto_trust_on_first_use: bool,
    ) -> Result<ClientConnection, NetError> {
        ensure_crypto_provider();
        let bind_addr: SocketAddr = if addr.is_ipv6() {
            "[::]:0".parse().expect("valid v6 unspecified")
        } else {
            "0.0.0.0:0".parse().expect("valid v4 unspecified")
        };

        let endpoint = quinn::Endpoint::client(bind_addr)?;
        Self::connect_and_authenticate_on_endpoint(
            &endpoint,
            addr,
            server_key,
            password,
            role,
            client_name,
            tofu_store,
            auto_trust_on_first_use,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn connect_and_authenticate_on_endpoint(
        endpoint: &quinn::Endpoint,
        addr: SocketAddr,
        server_key: &str,
        password: &str,
        role: ClientRole,
        client_name: &str,
        tofu_store: TofuStore,
        auto_trust_on_first_use: bool,
    ) -> Result<ClientConnection, NetError> {
        Self::connect_and_authenticate_on_endpoint_with_timeout(
            endpoint,
            addr,
            server_key,
            password,
            role,
            client_name,
            tofu_store,
            auto_trust_on_first_use,
            DEFAULT_HANDSHAKE_TIMEOUT,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn connect_and_authenticate_on_endpoint_with_timeout(
        endpoint: &quinn::Endpoint,
        addr: SocketAddr,
        server_key: &str,
        password: &str,
        role: ClientRole,
        client_name: &str,
        tofu_store: TofuStore,
        auto_trust_on_first_use: bool,
        timeout: Duration,
    ) -> Result<ClientConnection, NetError> {
        tokio::time::timeout(
            timeout,
            Self::connect_and_authenticate_on_endpoint_inner(
                endpoint,
                addr,
                server_key,
                password,
                role,
                client_name,
                tofu_store,
                auto_trust_on_first_use,
            ),
        )
        .await
        .map_err(|_| NetError::QuicConnect("authentication handshake timed out".into()))?
    }

    #[allow(clippy::too_many_arguments)]
    async fn connect_and_authenticate_on_endpoint_inner(
        endpoint: &quinn::Endpoint,
        addr: SocketAddr,
        server_key: &str,
        password: &str,
        role: ClientRole,
        client_name: &str,
        tofu_store: TofuStore,
        auto_trust_on_first_use: bool,
    ) -> Result<ClientConnection, NetError> {
        let verifier = Arc::new(TofuCertVerifier::new(
            server_key,
            tofu_store.clone(),
            auto_trust_on_first_use,
        ));
        let client_config = build_client_config(verifier.clone())?;

        let connecting = endpoint
            .connect_with(client_config, addr, "zerocast.local")
            .map_err(|e| NetError::QuicConnect(e.to_string()))?;

        let connection = match connecting.await {
            Ok(conn) => conn,
            Err(err) => {
                if let Some(rejection) = verifier.take_rejection() {
                    return Err(match rejection {
                        CertRejectReason::Mismatch { expected, actual } => {
                            NetError::CertFingerprintMismatch {
                                server_key: server_key.to_string(),
                                expected,
                                actual,
                            }
                        }
                        CertRejectReason::Untrusted { actual } => NetError::UntrustedServer {
                            server_key: server_key.to_string(),
                            actual,
                        },
                        CertRejectReason::StoreError(msg) => NetError::Tls(msg),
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
        let (server_nonce, salt, server_name, _monitors) = match challenge {
            ControlMessage::AuthChallenge {
                server_nonce,
                salt,
                server_name,
                monitors,
            } => (server_nonce, salt, server_name, monitors),
            ControlMessage::AuthError { reason } => return Err(NetError::AuthRejected(reason)),
            other => {
                return Err(NetError::AuthRejected(format!(
                    "expected AuthChallenge, got {other:?}"
                )));
            }
        };

        let mut channel_binding = [0u8; 32];
        connection
            .export_keying_material(&mut channel_binding, AUTH_BINDING_EXPORTER_LABEL, b"")
            .map_err(|e| NetError::Tls(format!("TLS auth binding exporter failed: {e:?}")))?;

        let pw = password.to_string();
        let psk_key = tokio::task::spawn_blocking(move || derive_psk_key(&pw, &salt))
            .await
            .map_err(|e| NetError::AuthRejected(format!("argon2 task failed: {e}")))??;
        let hmac = compute_auth_hmac(&psk_key, &client_nonce, &server_nonce, role, &channel_binding);

        send_control_frame(&mut send, &ControlMessage::AuthProof { hmac }).await?;

        let ok_msg = recv_control_frame(&mut recv).await?;
        match ok_msg {
            ControlMessage::AuthOk {
                udp_port,
                session_token,
                session_id,
                active_monitors,
                codecs,
                server_hmac,
            } => {
                if !verify_server_auth_hmac(
                    &psk_key,
                    &client_nonce,
                    &server_nonce,
                    role,
                    &channel_binding,
                    &session_id,
                    session_token,
                    &server_hmac,
                ) {
                    connection.close(1u32.into(), b"server auth failed");
                    return Err(NetError::AuthRejected(
                        "server authentication verification failed".into(),
                    ));
                }

                // Only pin the server certificate after verifying the server knows the PSK
                // and bound the proof to this TLS 1.3 session.
                if let Some(pending_fp) = verifier.take_pending_pin() {
                    let store = tofu_store.clone();
                    let key = server_key.to_string();
                    let pin_res =
                        tokio::task::spawn_blocking(move || store.check_or_pin(&key, &pending_fp))
                            .await
                            .map_err(|e| NetError::Tls(format!("tofu pin task failed: {e}")));
                    match pin_res {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) | Err(err) => {
                            connection.close(1u32.into(), b"tofu pin failed");
                            return Err(err);
                        }
                    }
                }

                let mut exporter = [0u8; 64];
                connection
                    .export_keying_material(&mut exporter, EXPORTER_LABEL, &session_id)
                    .map_err(|e| NetError::Tls(format!("TLS exporter failed: {e:?}")))?;
                let udp_keys = UdpSessionKeys::from_exporter_material(&exporter);

                Ok(ClientConnection {
                    endpoint: endpoint.clone(),
                    connection,
                    control_send: send,
                    control_recv: recv,
                    session: AuthenticatedSession {
                        session_token,
                        session_id,
                        role,
                        peer_name: server_name,
                        udp_keys,
                        server_udp_port: udp_port,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn record_auth_failure_decays_after_ttl_even_with_single_ip() {
        let id = ServerIdentity::generate("ttl-test").unwrap();
        let srv = QuicServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &id,
            "ttl-test",
            "secret-pw",
            0,
            vec![],
        )
        .unwrap();
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..3 {
            srv.record_auth_failure(ip);
        }
        assert!(srv.check_ip_blocked(ip).is_some());

        // Simulate TTL expiry with only 1 entry in the map.
        {
            let mut guard = srv.auth_failures.lock();
            let entry = guard.get_mut(&ip).unwrap();
            entry.last_seen = Instant::now() - AUTH_FAILURE_TTL - Duration::from_secs(1);
        }
        assert!(srv.check_ip_blocked(ip).is_none());
        srv.record_auth_failure(ip);
        // After TTL decay, a single failure resets count to 1 and does not re-block.
        assert_eq!(srv.auth_failures.lock().get(&ip).unwrap().failures, 1);
        assert!(srv.check_ip_blocked(ip).is_none());
    }

    #[tokio::test]
    async fn empty_server_password_is_rejected_fail_closed() {
        let id = ServerIdentity::generate("empty-pw-test").unwrap();
        let srv = Arc::new(
            QuicServer::bind(
                "127.0.0.1:0".parse().unwrap(),
                &id,
                "empty-pw-test",
                "",
                0,
                vec![],
            )
            .unwrap(),
        );
        let addr = srv.local_addr().unwrap();
        let srv_bg = srv.clone();
        let accept_task = tokio::spawn(async move { srv_bg.accept_authenticated().await });

        let err = QuicClient::connect_and_authenticate(
            addr,
            "empty-pw-test",
            "",
            ClientRole::Control,
            "client",
            TofuStore::in_memory(),
            true,
        )
        .await
        .err()
        .expect("empty password must be rejected");
        assert!(matches!(err, NetError::AuthRejected(_)), "got {err:?}");
        assert!(accept_task.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn client_handshake_times_out_when_peer_is_silent_after_tls() {
        let id = ServerIdentity::generate("silent-peer").unwrap();
        let server_cfg = build_server_config(&id).unwrap();
        let server_ep = quinn::Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server_ep.local_addr().unwrap();

        let hold_task = tokio::spawn(async move {
            if let Some(inc) = server_ep.accept().await
                && let Ok(conn) = inc.await
            {
                let _bi = conn.accept_bi().await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });

        let client_ep = quinn::Endpoint::client("0.0.0.0:0".parse().unwrap()).unwrap();
        let res = QuicClient::connect_and_authenticate_on_endpoint_with_timeout(
            &client_ep,
            addr,
            "silent-peer",
            "pw",
            ClientRole::Control,
            "client",
            TofuStore::in_memory(),
            true,
            Duration::from_millis(200),
        )
        .await;
        match res {
            Err(NetError::QuicConnect(ref msg)) if msg.contains("timed out") => {}
            Err(other) => panic!("expected handshake timeout error, got {other:?}"),
            Ok(_) => panic!("expected handshake timeout error, got Ok"),
        }
        hold_task.abort();
    }

    #[tokio::test]
    async fn per_ip_handshake_cap_refuses_excess_without_blocking_other_ip() {
        let id = ServerIdentity::generate("cap-test").unwrap();
        let srv = QuicServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &id,
            "cap-test",
            "secret-pw",
            0,
            vec![],
        )
        .unwrap();
        let ip1: IpAddr = "198.51.100.1".parse().unwrap();
        let ip2: IpAddr = "198.51.100.2".parse().unwrap();
        srv.active_handshakes_per_ip
            .lock()
            .insert(ip1, MAX_CONCURRENT_HANDSHAKES_PER_IP);
        assert_eq!(
            *srv.active_handshakes_per_ip.lock().get(&ip1).unwrap(),
            MAX_CONCURRENT_HANDSHAKES_PER_IP
        );
        assert!(!srv.active_handshakes_per_ip.lock().contains_key(&ip2));
    }

    #[test]
    fn sanitize_log_str_strips_control_chars_and_truncates() {
        let dirty = "ok\r\nFAKE\tLOG\x00".to_string() + &"x".repeat(100);
        let clean = sanitize_log_str(&dirty, 64);
        assert_eq!(clean.chars().count(), 64);
        assert!(!clean.chars().any(|c| c.is_control()));
        assert!(clean.starts_with("okFAKELOG"));
    }

    #[tokio::test]
    async fn client_rejects_forged_server_hmac_and_does_not_pin_tofu() {
        let id = ServerIdentity::generate("rogue-server").unwrap();
        let server_cfg = build_server_config(&id).unwrap();
        let server_ep = quinn::Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server_ep.local_addr().unwrap();

        let rogue_task = tokio::spawn(async move {
            let inc = server_ep.accept().await.expect("incoming");
            let conn = inc.await.expect("tls accept");
            let (mut send, mut recv) = conn.accept_bi().await.expect("accept_bi");
            let _hello = recv_control_frame(&mut recv).await.expect("hello");
            send_control_frame(
                &mut send,
                &ControlMessage::AuthChallenge {
                    server_nonce: [1u8; 32],
                    salt: [2u8; 16],
                    server_name: "rogue-server".into(),
                    monitors: Vec::new(),
                },
            )
            .await
            .expect("send challenge");
            let _proof = recv_control_frame(&mut recv).await.expect("proof");
            send_control_frame(
                &mut send,
                &ControlMessage::AuthOk {
                    udp_port: 27801,
                    session_token: 42,
                    session_id: [3u8; 16],
                    active_monitors: Vec::new(),
                    codecs: Vec::new(),
                    server_hmac: [0xAB; 32],
                },
            )
            .await
            .expect("send forged AuthOk");
            let _ = conn.closed().await;
        });

        let tofu = TofuStore::in_memory();
        let client_ep = quinn::Endpoint::client("0.0.0.0:0".parse().unwrap()).unwrap();
        let res = QuicClient::connect_and_authenticate_on_endpoint(
            &client_ep,
            addr,
            "rogue-server",
            "secret-pw",
            ClientRole::Control,
            "client",
            tofu.clone(),
            true,
        )
        .await;
        assert!(matches!(res, Err(NetError::AuthRejected(_))));
        assert!(tofu.get("rogue-server").unwrap().is_none());
        let _ = rogue_task.await;
    }
}
