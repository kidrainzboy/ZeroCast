use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit, Nonce,
    aead::{AeadInPlace, Buffer},
};
use serde::{Deserialize, Serialize};

use crate::{AEAD_TAG_SIZE, ProtocolError, UDP_HEADER_SIZE, UDP_MAX_PACKET_SIZE};

pub const VIDEO_FLAG_KEYFRAME: u8 = 0x01;
pub const VIDEO_FLAG_H264: u8 = 0x02;
pub const VIDEO_FLAG_HEVC: u8 = 0x04;

/// Discriminator stored in the high nibble of byte 4 of [`UdpHeader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum UdpPacketType {
    VideoData = 0x1,
    VideoFecParity = 0x2,
    AudioOpus = 0x3,
    InputEvent = 0x4,
    Feedback = 0x5,
}

impl TryFrom<u8> for UdpPacketType {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x1 => Ok(Self::VideoData),
            0x2 => Ok(Self::VideoFecParity),
            0x3 => Ok(Self::AudioOpus),
            0x4 => Ok(Self::InputEvent),
            0x5 => Ok(Self::Feedback),
            other => Err(ProtocolError::InvalidPacketType(other)),
        }
    }
}

/// 16-byte plaintext UDP header authenticated as AEAD AAD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpHeader {
    pub session_token: u32,
    pub packet_type: UdpPacketType,
    pub flags: u8,
    pub stream_id: u8,
    pub seq_num: u16,
    pub nonce_counter: u64,
}

impl UdpHeader {
    /// Serializes this header into the canonical 16-byte big-endian wire representation.
    pub fn encode(&self) -> [u8; UDP_HEADER_SIZE] {
        let mut buf = [0u8; UDP_HEADER_SIZE];
        buf[0..4].copy_from_slice(&self.session_token.to_be_bytes());
        buf[4] = ((self.packet_type as u8) << 4) | (self.flags & 0x0F);
        buf[5] = self.stream_id;
        buf[6..8].copy_from_slice(&self.seq_num.to_be_bytes());
        buf[8..16].copy_from_slice(&self.nonce_counter.to_be_bytes());
        buf
    }

    /// Parses a 16-byte big-endian wire header.
    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() < UDP_HEADER_SIZE {
            return Err(ProtocolError::PacketTooShort {
                len: bytes.len(),
                min: UDP_HEADER_SIZE,
            });
        }
        let session_token = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let packet_type = UdpPacketType::try_from(bytes[4] >> 4)?;
        let flags = bytes[4] & 0x0F;
        let stream_id = bytes[5];
        let seq_num = u16::from_be_bytes([bytes[6], bytes[7]]);
        let nonce_counter = u64::from_be_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]);
        Ok(Self {
            session_token,
            packet_type,
            flags,
            stream_id,
            seq_num,
            nonce_counter,
        })
    }

    /// Derives the 12-byte ChaCha20-Poly1305 nonce (`session_token || nonce_counter`).
    #[inline]
    pub fn aead_nonce(&self) -> [u8; 12] {
        let mut nonce = [0u8; 12];
        nonce[0..4].copy_from_slice(&self.session_token.to_be_bytes());
        nonce[4..12].copy_from_slice(&self.nonce_counter.to_be_bytes());
        nonce
    }
}

/// Extracts the 4-byte session token from an unparsed UDP datagram before decryption.
pub fn peek_session_token(datagram: &[u8]) -> Result<u32, ProtocolError> {
    let min = UDP_HEADER_SIZE + AEAD_TAG_SIZE;
    if datagram.len() < min {
        return Err(ProtocolError::PacketTooShort {
            len: datagram.len(),
            min,
        });
    }
    Ok(u32::from_be_bytes([
        datagram[0],
        datagram[1],
        datagram[2],
        datagram[3],
    ]))
}

/// ChaCha20-Poly1305 packet cipher binding the 16-byte header as AAD.
#[derive(Clone)]
pub struct UdpCipher {
    cipher: ChaCha20Poly1305,
}

impl UdpCipher {
    pub fn new(key: &[u8; 32]) -> Self {
        Self {
            cipher: ChaCha20Poly1305::new(key.into()),
        }
    }

    /// Encrypts `plaintext` with `header` as AAD and writes the full datagram into `out`.
    pub fn seal_packet(
        &self,
        header: &UdpHeader,
        plaintext: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), ProtocolError> {
        let total = UDP_HEADER_SIZE + plaintext.len() + AEAD_TAG_SIZE;
        if total > UDP_MAX_PACKET_SIZE {
            return Err(ProtocolError::FrameTooLarge(total));
        }

        out.clear();
        out.reserve(total);
        out.resize(UDP_HEADER_SIZE, 0);
        out.extend_from_slice(plaintext);
        self.seal_in_place(header, out)
    }

    /// Encrypts a datagram buffer in-place where plaintext already starts at `datagram[UDP_HEADER_SIZE..]`.
    pub fn seal_in_place(
        &self,
        header: &UdpHeader,
        datagram: &mut Vec<u8>,
    ) -> Result<(), ProtocolError> {
        if datagram.len() < UDP_HEADER_SIZE {
            return Err(ProtocolError::PacketTooShort {
                len: datagram.len(),
                min: UDP_HEADER_SIZE,
            });
        }
        let total = datagram.len() + AEAD_TAG_SIZE;
        if total > UDP_MAX_PACKET_SIZE {
            return Err(ProtocolError::FrameTooLarge(total));
        }

        let hdr_bytes = header.encode();
        datagram[..UDP_HEADER_SIZE].copy_from_slice(&hdr_bytes);
        datagram.reserve(AEAD_TAG_SIZE);

        let nonce_bytes = header.aead_nonce();
        let nonce = Nonce::from_slice(&nonce_bytes);
        let mut payload_buf = SliceTailBuffer {
            buf: datagram,
            offset: UDP_HEADER_SIZE,
        };
        self.cipher
            .encrypt_in_place(nonce, &hdr_bytes, &mut payload_buf)
            .map_err(|e| ProtocolError::CryptoError(e.to_string()))?;

        Ok(())
    }

    /// Authenticates and decrypts `datagram`, writing the plaintext into `out`.
    pub fn open_packet(
        &self,
        datagram: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<UdpHeader, ProtocolError> {
        let min = UDP_HEADER_SIZE + AEAD_TAG_SIZE;
        if datagram.len() < min {
            return Err(ProtocolError::PacketTooShort {
                len: datagram.len(),
                min,
            });
        }
        let header = UdpHeader::decode(&datagram[..UDP_HEADER_SIZE])?;
        let aad = &datagram[..UDP_HEADER_SIZE];
        let nonce_bytes = header.aead_nonce();
        let nonce = Nonce::from_slice(&nonce_bytes);

        out.clear();
        out.extend_from_slice(&datagram[UDP_HEADER_SIZE..]);

        self.cipher
            .decrypt_in_place(nonce, aad, out)
            .map_err(|_| ProtocolError::CryptoError("AEAD authentication failed".into()))?;

        Ok(header)
    }
}

struct SliceTailBuffer<'a> {
    buf: &'a mut Vec<u8>,
    offset: usize,
}

impl AsRef<[u8]> for SliceTailBuffer<'_> {
    fn as_ref(&self) -> &[u8] {
        &self.buf[self.offset..]
    }
}

impl AsMut<[u8]> for SliceTailBuffer<'_> {
    fn as_mut(&mut self) -> &mut [u8] {
        &mut self.buf[self.offset..]
    }
}

impl Buffer for SliceTailBuffer<'_> {
    fn len(&self) -> usize {
        self.buf.len() - self.offset
    }

    fn extend_from_slice(&mut self, other: &[u8]) -> chacha20poly1305::aead::Result<()> {
        self.buf.extend_from_slice(other);
        Ok(())
    }

    fn truncate(&mut self, len: usize) {
        self.buf.truncate(self.offset + len);
    }
}

/// 1024-packet sliding anti-replay window over monotonic `nonce_counter` values.
#[derive(Debug, Clone, Default)]
pub struct ReplayWindow {
    initialized: bool,
    max_seq: u64,
    bitmap: [u64; 16],
}

impl ReplayWindow {
    const WINDOW_SIZE: u64 = 1024;

    pub fn new() -> Self {
        Self::default()
    }

    fn test_bit(&self, diff: u64) -> bool {
        let word = (diff / 64) as usize;
        let bit = diff % 64;
        (self.bitmap[word] & (1u64 << bit)) != 0
    }

    fn set_bit(&mut self, diff: u64) {
        let word = (diff / 64) as usize;
        let bit = diff % 64;
        self.bitmap[word] |= 1u64 << bit;
    }

    fn shift_left(&mut self, shift: u64) {
        if shift >= Self::WINDOW_SIZE {
            self.bitmap = [0; 16];
            return;
        }
        let word_shift = (shift / 64) as usize;
        let bit_shift = (shift % 64) as u32;
        let mut next = [0u64; 16];
        for (i, slot) in next.iter_mut().enumerate().skip(word_shift) {
            let src = self.bitmap[i - word_shift];
            *slot |= src << bit_shift;
            if bit_shift > 0 && i > word_shift {
                *slot |= self.bitmap[i - word_shift - 1] >> (64 - bit_shift);
            }
        }
        self.bitmap = next;
    }

    /// Checks and records `seq`, returning `ReplayDetected` if duplicated or older than 1024 packets.
    pub fn check_and_accept(&mut self, seq: u64) -> Result<(), ProtocolError> {
        if !self.initialized {
            self.initialized = true;
            self.max_seq = seq;
            self.bitmap = [0; 16];
            self.bitmap[0] = 1;
            return Ok(());
        }

        if seq > self.max_seq {
            let shift = seq - self.max_seq;
            self.shift_left(shift);
            self.set_bit(0);
            self.max_seq = seq;
            return Ok(());
        }

        let diff = self.max_seq - seq;
        if diff >= Self::WINDOW_SIZE {
            return Err(ProtocolError::ReplayDetected(seq));
        }

        if self.test_bit(diff) {
            return Err(ProtocolError::ReplayDetected(seq));
        }

        self.set_bit(diff);
        Ok(())
    }
}

/// 18-byte sub-header carried at the start of decrypted `VideoData` and `VideoFecParity` payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoChunkHeader {
    pub frame_id: u32,
    pub pts_us: u64,
    pub frag_idx: u16,
    pub frag_total: u16,
    pub fec_total: u8,
    pub flags: u8,
}

impl VideoChunkHeader {
    pub const SIZE: usize = 18;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut buf = [0u8; Self::SIZE];
        buf[0..4].copy_from_slice(&self.frame_id.to_be_bytes());
        buf[4..12].copy_from_slice(&self.pts_us.to_be_bytes());
        buf[12..14].copy_from_slice(&self.frag_idx.to_be_bytes());
        buf[14..16].copy_from_slice(&self.frag_total.to_be_bytes());
        buf[16] = self.fec_total;
        buf[17] = self.flags;
        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() < Self::SIZE {
            return Err(ProtocolError::PacketTooShort {
                len: bytes.len(),
                min: Self::SIZE,
            });
        }
        Ok(Self {
            frame_id: u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            pts_us: u64::from_be_bytes([
                bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11],
            ]),
            frag_idx: u16::from_be_bytes([bytes[12], bytes[13]]),
            frag_total: u16::from_be_bytes([bytes[14], bytes[15]]),
            fec_total: bytes[16],
            flags: bytes[17],
        })
    }
}

/// Sub-header for `AudioOpus` UDP packets (17-byte big-endian).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioOpusHeader {
    pub seq: u32,
    pub pts_us: u64,
    pub sample_rate: u32,
    pub channels: u8,
}

impl AudioOpusHeader {
    pub const SIZE: usize = 17;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut buf = [0u8; Self::SIZE];
        buf[0..4].copy_from_slice(&self.seq.to_be_bytes());
        buf[4..12].copy_from_slice(&self.pts_us.to_be_bytes());
        buf[12..16].copy_from_slice(&self.sample_rate.to_be_bytes());
        buf[16] = self.channels;
        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() < Self::SIZE {
            return Err(ProtocolError::PacketTooShort {
                len: bytes.len(),
                min: Self::SIZE,
            });
        }
        Ok(Self {
            seq: u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            pts_us: u64::from_be_bytes([
                bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11],
            ]),
            sample_rate: u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            channels: bytes[16],
        })
    }
}

/// Low-latency feedback payloads exchanged over UDP `Feedback` packets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FeedbackPayload {
    ClientHelloHolePunch,
    Ping { sent_us: u64 },
    Pong { echoed_sent_us: u64, recv_us: u64 },
    RequestIdr { last_good_frame: u32 },
    Nack { frame_id: u32, missing_frags: Vec<u16> },
}

/// Low-latency raw input events sent immediately from Client to Host (Phase 2 wire contract).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEventPayload {
    MouseMoveRel { dx: i32, dy: i32 },
    MouseMoveAbs { x_norm: u16, y_norm: u16 },
    MouseButton { button: u8, pressed: bool },
    MouseWheel { delta_x: i16, delta_y: i16 },
    KeyScancode { scancode: u16, extended: bool, pressed: bool },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_header_and_aead_roundtrip() {
        let key = [0xAB; 32];
        let cipher = UdpCipher::new(&key);
        let header = UdpHeader {
            session_token: 0x1234_5678,
            packet_type: UdpPacketType::Feedback,
            flags: 0x05,
            stream_id: 2,
            seq_num: 99,
            nonce_counter: 42,
        };
        let payload = b"ping-payload";

        let mut datagram = Vec::new();
        cipher.seal_packet(&header, payload, &mut datagram).unwrap();
        assert_eq!(peek_session_token(&datagram).unwrap(), 0x1234_5678);

        let mut decrypted = Vec::new();
        let parsed = cipher.open_packet(&datagram, &mut decrypted).unwrap();
        assert_eq!(parsed, header);
        assert_eq!(decrypted, payload);

        // Tampering with AAD header byte must fail authentication.
        let mut tampered = datagram.clone();
        tampered[5] ^= 0x01;
        assert!(cipher.open_packet(&tampered, &mut decrypted).is_err());

        // seal_in_place produces an identical authenticated datagram.
        let mut in_place = Vec::with_capacity(UDP_MAX_PACKET_SIZE);
        in_place.resize(UDP_HEADER_SIZE, 0);
        in_place.extend_from_slice(payload);
        cipher.seal_in_place(&header, &mut in_place).unwrap();
        assert_eq!(in_place, datagram);
    }

    #[test]
    fn replay_window_accepts_ooo_and_rejects_duplicates() {
        let mut rw = ReplayWindow::new();
        assert!(rw.check_and_accept(10).is_ok());
        assert!(rw.check_and_accept(8).is_ok());
        assert!(rw.check_and_accept(9).is_ok());
        assert!(rw.check_and_accept(8).is_err());
        assert!(rw.check_and_accept(10).is_err());

        assert!(rw.check_and_accept(1200).is_ok());
        assert!(rw.check_and_accept(176).is_err()); // 1200 - 176 = 1024 >= window
        assert!(rw.check_and_accept(177).is_ok()); // 1200 - 177 = 1023 within window
        assert!(rw.check_and_accept(177).is_err()); // duplicate rejected
    }
}
