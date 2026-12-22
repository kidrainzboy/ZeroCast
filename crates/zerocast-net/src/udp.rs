use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering},
    },
};

use zerocast_protocol::{
    FeedbackPayload, ReplayWindow, UDP_HEADER_SIZE, UDP_MAX_PACKET_SIZE, UDP_MAX_PAYLOAD_SIZE,
    UdpCipher, UdpHeader, UdpPacketType, UdpSessionKeys, VideoCodec, VideoFramePacketizer,
    udp::peek_session_token,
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
        if *self.remote_addr.read() == Some(addr) {
            return;
        }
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
        let mut datagram = Vec::with_capacity(UDP_MAX_PACKET_SIZE);
        self.send_packet_with_buf(
            session_token,
            packet_type,
            flags,
            stream_id,
            payload,
            &mut datagram,
        )
        .await
    }

    /// Encrypts and transmits one UDP packet reusing a caller-provided scratch buffer.
    pub async fn send_packet_with_buf(
        &self,
        session_token: u32,
        packet_type: UdpPacketType,
        flags: u8,
        stream_id: u8,
        payload: &[u8],
        datagram: &mut Vec<u8>,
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

        datagram.clear();
        state.tx_cipher.seal_packet(&header, payload, datagram)?;
        self.socket.send_to(datagram, target).await?;
        Ok(())
    }

    /// Encrypts and transmits one UDP packet built from two payload slices reusing a caller scratch buffer.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_packet_parts_with_buf(
        &self,
        session_token: u32,
        packet_type: UdpPacketType,
        flags: u8,
        stream_id: u8,
        head: &[u8],
        body: &[u8],
        datagram: &mut Vec<u8>,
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

        datagram.clear();
        datagram.resize(UDP_HEADER_SIZE, 0);
        datagram.extend_from_slice(head);
        datagram.extend_from_slice(body);
        state.tx_cipher.seal_in_place(&header, datagram)?;
        self.socket.send_to(datagram, target).await?;
        Ok(())
    }

    /// Serializes, encrypts, and sends a [`FeedbackPayload`].
    pub async fn send_feedback(
        &self,
        session_token: u32,
        feedback: &FeedbackPayload,
    ) -> Result<(), NetError> {
        let mut datagram = Vec::with_capacity(UDP_MAX_PACKET_SIZE);
        self.send_feedback_with_buf(session_token, feedback, &mut datagram)
            .await
    }

    /// Serializes, encrypts, and sends a [`FeedbackPayload`] reusing a caller-provided datagram buffer.
    pub async fn send_feedback_with_buf(
        &self,
        session_token: u32,
        feedback: &FeedbackPayload,
        datagram: &mut Vec<u8>,
    ) -> Result<(), NetError> {
        let mut stack_buf = [0u8; UDP_MAX_PAYLOAD_SIZE];
        let payload = postcard::to_slice(feedback, &mut stack_buf)
            .map_err(|e| zerocast_protocol::ProtocolError::Serialization(e.to_string()))?;
        self.send_packet_with_buf(
            session_token,
            UdpPacketType::Feedback,
            0,
            0,
            payload,
            datagram,
        )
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
        let mut datagram = Vec::with_capacity(UDP_MAX_PACKET_SIZE);
        self.send_video_frame_with_buf(
            session_token,
            stream_id,
            frame_id,
            pts_us,
            is_keyframe,
            codec,
            frame_bytes,
            fec_parity_count,
            &mut datagram,
        )
        .await
    }

    /// Packetizes and sends a video frame in-place using a caller-provided scratch datagram buffer.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_video_frame_with_buf(
        &self,
        session_token: u32,
        stream_id: u8,
        frame_id: u32,
        pts_us: u64,
        is_keyframe: bool,
        codec: VideoCodec,
        frame_bytes: &[u8],
        fec_parity_count: u8,
        datagram: &mut Vec<u8>,
    ) -> Result<usize, NetError> {
        let state = self
            .get_session(session_token)
            .ok_or(NetError::UnknownSession(session_token))?;
        let target = state.remote_addr().ok_or(NetError::NoRemoteAddress)?;

        let effective_fec = if is_keyframe && fec_parity_count == 1 {
            2
        } else {
            fec_parity_count.min(2)
        };
        let mut packetizer = VideoFramePacketizer::new(
            frame_id,
            pts_us,
            is_keyframe,
            codec,
            frame_bytes,
            effective_fec,
        )?;
        let count = packetizer.total_chunks();

        for idx in 0..count {
            if idx > 0 && idx % 8 == 0 {
                tokio::task::yield_now().await;
            }
            datagram.clear();
            datagram.resize(UDP_HEADER_SIZE, 0);
            let Some(is_parity) = packetizer.next_into(datagram) else {
                break;
            };
            let ptype = if is_parity {
                UdpPacketType::VideoFecParity
            } else {
                UdpPacketType::VideoData
            };
            let nonce_counter = state.tx_nonce.fetch_add(1, Ordering::Relaxed);
            let seq_num = state.tx_seq.fetch_add(1, Ordering::Relaxed);
            let header = UdpHeader {
                session_token,
                packet_type: ptype,
                flags: 0,
                stream_id,
                seq_num,
                nonce_counter,
            };
            state.tx_cipher.seal_in_place(&header, datagram)?;
            self.socket.send_to(datagram, target).await?;
        }
        Ok(count)
    }

    /// Receives, authenticates, replay-checks, and decrypts the next UDP packet.
    ///
    /// Automatically skips unauthenticated/stale/unknown-session packets and only
    /// updates `remote_addr` AFTER AEAD verification + replay protection succeed.
    pub async fn recv_packet(&self) -> Result<(UdpHeader, Vec<u8>, SocketAddr), NetError> {
        let mut buf = [0u8; 2048];
        let mut plaintext = Vec::with_capacity(UDP_MAX_PACKET_SIZE);
        let (header, src_addr) = self.recv_packet_into(&mut buf, &mut plaintext).await?;
        Ok((header, plaintext, src_addr))
    }

    /// Receives, authenticates, replay-checks, and decrypts the next UDP packet into caller-provided buffers.
    pub async fn recv_packet_into(
        &self,
        rx_buf: &mut [u8],
        plaintext: &mut Vec<u8>,
    ) -> Result<(UdpHeader, SocketAddr), NetError> {
        loop {
            let (n, src_addr) = match self.socket.recv_from(rx_buf).await {
                Ok(pair) => pair,
                // Windows Winsock emits WSAECONNRESET (10054) on UDP sockets after ICMP Port Unreachable.
                Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => continue,
                // Windows Winsock emits WSAEMSGSIZE (10040) when a datagram exceeds rx_buf.len().
                Err(err) if err.raw_os_error() == Some(10040) => continue,
                Err(err) => return Err(err.into()),
            };
            let datagram = &rx_buf[..n];

            let Ok(token) = peek_session_token(datagram) else {
                continue;
            };
            let Some(state) = self.get_session(token) else {
                continue;
            };

            let Ok(header) = state.rx_cipher.open_packet(datagram, plaintext) else {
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
            return Ok((header, src_addr));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recv_packet_ignores_oversized_udp_datagram() {
        let keys = UdpSessionKeys {
            server_to_client_key: [0x11u8; 32],
            client_to_server_key: [0x22u8; 32],
        };
        let token = 42u32;
        let server_udp = UdpTransport::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let server_addr = server_udp.local_addr().unwrap();
        server_udp.register_session(Arc::new(UdpSessionState::new_server(token, &keys, None)));

        let client_udp = UdpTransport::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        client_udp.register_session(Arc::new(UdpSessionState::new_client(
            token,
            &keys,
            server_addr,
        )));

        let raw_sender = tokio::net::UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let oversized = vec![0xABu8; 2500];
        let _ = raw_sender.send_to(&oversized, server_addr).await.unwrap();
        client_udp
            .send_feedback(token, &FeedbackPayload::ClientHelloHolePunch)
            .await
            .unwrap();

        let (hdr, _payload, _src) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            server_udp.recv_packet(),
        )
        .await
        .expect("timed out waiting for valid UDP packet after oversized datagram")
        .expect("recv_packet must not fail on WSAEMSGSIZE");
        assert_eq!(hdr.packet_type, UdpPacketType::Feedback);
        assert_eq!(hdr.session_token, token);
    }
}
