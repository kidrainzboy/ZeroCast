use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering},
    },
};

use zerocast_protocol::{
    FeedbackPayload, ReplayWindow, UDP_MAX_PACKET_SIZE, UdpCipher, UdpHeader, UdpPacketType,
    UdpSessionKeys, VideoCodec, packetize_video_frame, udp::peek_session_token,
};
use parking_lot::{Mutex, RwLock};
use tokio::net::UdpSocket;

use crate::NetError;

/// Per-session cryptographic state, replay protection, and learned UDP peer address.
pub struct UdpSessionState {
    pub session_token: u32,
    tx_cipher: UdpCipher,
    rx_cipher: UdpCipher,
    tx_nonce: AtomicU64,
    tx_seq: AtomicU16,
    replay_window: Mutex<ReplayWindow>,
    remote_addr: RwLock<Option<SocketAddr>>,
    rtt_us: AtomicU64,
    loss_ppm: AtomicU32,
}

impl UdpSessionState {
    pub fn new_server(
        session_token: u32,
        keys: &UdpSessionKeys,
        remote_addr: Option<SocketAddr>,
    ) -> Self {
        Self {
            session_token,
            tx_cipher: UdpCipher::new(&keys.server_to_client_key),
            rx_cipher: UdpCipher::new(&keys.client_to_server_key),
            tx_nonce: AtomicU64::new(1),
            tx_seq: AtomicU16::new(1),
            replay_window: Mutex::new(ReplayWindow::new()),
            remote_addr: RwLock::new(remote_addr),
            rtt_us: AtomicU64::new(0),
            loss_ppm: AtomicU32::new(0),
        }
    }

    pub fn new_client(
        session_token: u32,
        keys: &UdpSessionKeys,
        remote_addr: SocketAddr,
    ) -> Self {
        Self {
            session_token,
            tx_cipher: UdpCipher::new(&keys.client_to_server_key),
            rx_cipher: UdpCipher::new(&keys.server_to_client_key),
            tx_nonce: AtomicU64::new(1),
            tx_seq: AtomicU16::new(1),
            replay_window: Mutex::new(ReplayWindow::new()),
            remote_addr: RwLock::new(Some(remote_addr)),
            rtt_us: AtomicU64::new(0),
            loss_ppm: AtomicU32::new(0),
        }
    }

    pub fn remote_addr(&self) -> Option<SocketAddr> {
        *self.remote_addr.read()
    }

    pub fn set_remote_addr(&self, addr: SocketAddr) {
        *self.remote_addr.write() = Some(addr);
    }

    pub fn rtt_us(&self) -> u64 {
        self.rtt_us.load(Ordering::Relaxed)
    }

    pub fn set_rtt_us(&self, rtt_us: u64) {
        self.rtt_us.store(rtt_us, Ordering::Relaxed);
    }

    pub fn loss_ppm(&self) -> u32 {
        self.loss_ppm.load(Ordering::Relaxed)
    }

    pub fn set_loss_ppm(&self, loss_ppm: u32) {
        self.loss_ppm.store(loss_ppm, Ordering::Relaxed);
    }
}

/// Encrypted raw UDP transport supporting multi-session fan-out on a single bound socket.
pub struct UdpTransport {
    socket: Arc<UdpSocket>,
    sessions: RwLock<HashMap<u32, Arc<UdpSessionState>>>,
}

impl UdpTransport {
    pub async fn bind(addr: SocketAddr) -> Result<Self, NetError> {
        let domain = if addr.is_ipv6() {
            socket2::Domain::IPV6
        } else {
            socket2::Domain::IPV4
        };
        let sock = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
        sock.set_nonblocking(true)?;
        // Enlarge OS UDP buffers so large IDR keyframe bursts don't drop on default 64 KB Winsock queues.
        let _ = sock.set_recv_buffer_size(4 * 1024 * 1024);
        let _ = sock.set_send_buffer_size(4 * 1024 * 1024);
        sock.bind(&addr.into())?;
        let std_sock: std::net::UdpSocket = sock.into();
        let socket = UdpSocket::from_std(std_sock)?;
        Ok(Self {
            socket: Arc::new(socket),
            sessions: RwLock::new(HashMap::new()),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, NetError> {
        Ok(self.socket.local_addr()?)
    }

    pub fn register_session(&self, state: Arc<UdpSessionState>) {
        self.sessions.write().insert(state.session_token, state);
    }

    pub fn unregister_session(&self, session_token: u32) {
        self.sessions.write().remove(&session_token);
    }

    pub fn get_session(&self, session_token: u32) -> Option<Arc<UdpSessionState>> {
        self.sessions.read().get(&session_token).cloned()
    }

    /// Encrypts and transmits one UDP packet to the session's current `remote_addr`.
    pub async fn send_packet(
        &self,
        session_token: u32,
        packet_type: UdpPacketType,
        flags: u8,
        stream_id: u8,
        payload: &[u8],
    ) -> Result<(), NetError> {
        let state = self
            .get_session(session_token)
            .ok_or(NetError::UnknownSession(session_token))?;
        let target = state.remote_addr().ok_or(NetError::NoRemoteAddress)?;

        let nonce_counter = state.tx_nonce.fetch_add(1, Ordering::Relaxed);
        let seq_num = state.tx_seq.fetch_add(1, Ordering::Relaxed);
        let header = UdpHeader {
            session_token,
            packet_type,
            flags,
            stream_id,
            seq_num,
            nonce_counter,
        };

        let mut datagram = Vec::with_capacity(UDP_MAX_PACKET_SIZE);
        state.tx_cipher.seal_packet(&header, payload, &mut datagram)?;
        self.socket.send_to(&datagram, target).await?;
        Ok(())
    }

    /// Serializes, encrypts, and sends a [`FeedbackPayload`].
    pub async fn send_feedback(
        &self,
        session_token: u32,
        feedback: &FeedbackPayload,
    ) -> Result<(), NetError> {
        let payload = postcard::to_allocvec(feedback)
            .map_err(|e| zerocast_protocol::ProtocolError::Serialization(e.to_string()))?;
        self.send_packet(session_token, UdpPacketType::Feedback, 0, 0, &payload)
            .await
    }

    /// Packetizes a video frame with optional XOR FEC and sends all chunks encrypted over UDP.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_video_frame(
        &self,
        session_token: u32,
        stream_id: u8,
        frame_id: u32,
        pts_us: u64,
        is_keyframe: bool,
        codec: VideoCodec,
        frame_bytes: &[u8],
        fec_parity_count: u8,
    ) -> Result<usize, NetError> {
        let effective_fec = if is_keyframe && fec_parity_count == 1 {
            2
        } else {
            fec_parity_count.min(2)
        };
        let chunks = packetize_video_frame(
            frame_id,
            pts_us,
            is_keyframe,
            codec,
            frame_bytes,
            effective_fec,
        )?;
        let count = chunks.len();
        let pace_large_frame = count > 16;
        let frame_pace_start = std::time::Instant::now();

        let mut payload = Vec::with_capacity(UDP_MAX_PACKET_SIZE);
        for (idx, chunk) in chunks.into_iter().enumerate() {
            if idx > 0 && idx % 8 == 0 {
                if pace_large_frame
                    && frame_pace_start.elapsed() < std::time::Duration::from_millis(12)
                {
                    let burst_target =
                        std::time::Instant::now() + std::time::Duration::from_micros(100);
                    while std::time::Instant::now() < burst_target {
                        tokio::task::yield_now().await;
                    }
                } else {
                    tokio::task::yield_now().await;
                }
            }
            payload.clear();
            payload.extend_from_slice(&chunk.header.encode());
            payload.extend_from_slice(&chunk.payload);
            let ptype = if chunk.is_parity {
                UdpPacketType::VideoFecParity
            } else {
                UdpPacketType::VideoData
            };
            self.send_packet(session_token, ptype, 0, stream_id, &payload)
                .await?;
        }
        Ok(count)
    }

    /// Receives, authenticates, replay-checks, and decrypts the next UDP packet.
    ///
    /// Automatically skips unauthenticated/stale/unknown-session packets and only
    /// updates `remote_addr` AFTER AEAD verification + replay protection succeed.
    pub async fn recv_packet(&self) -> Result<(UdpHeader, Vec<u8>, SocketAddr), NetError> {
        let mut buf = vec![0u8; 2048];
        let mut plaintext = Vec::with_capacity(UDP_MAX_PACKET_SIZE);

        loop {
            let (n, src_addr) = match self.socket.recv_from(&mut buf).await {
                Ok(pair) => pair,
                // Windows Winsock emits WSAECONNRESET (10054) on UDP sockets after ICMP Port Unreachable.
                Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => continue,
                Err(err) => return Err(err.into()),
            };
            let datagram = &buf[..n];

            let Ok(token) = peek_session_token(datagram) else {
                continue;
            };
            let Some(state) = self.get_session(token) else {
                continue;
            };

            let Ok(header) = state.rx_cipher.open_packet(datagram, &mut plaintext) else {
                continue;
            };
            if state
                .replay_window
                .lock()
                .check_and_accept(header.nonce_counter)
                .is_err()
            {
                continue;
            }

            // Only update learned peer address after AEAD + anti-replay succeed.
            state.set_remote_addr(src_addr);
            return Ok((header, std::mem::take(&mut plaintext), src_addr));
        }
    }
}
