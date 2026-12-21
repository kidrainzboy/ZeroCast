use std::collections::BTreeMap;

use crate::{
    ProtocolError, UDP_MAX_PAYLOAD_SIZE, VIDEO_FLAG_H264, VIDEO_FLAG_HEVC, VIDEO_FLAG_KEYFRAME,
    VideoChunkHeader, VideoCodec,
};

/// Size of [`VideoChunkHeader`] in bytes.
pub const VIDEO_CHUNK_HEADER_SIZE: usize = VideoChunkHeader::SIZE;
/// 2-byte big-endian length prefix inside each parity-protected block so variable tail lengths recover losslessly.
const LENGTH_PREFIX_SIZE: usize = 2;
/// Maximum raw video slice per UDP fragment.
pub const VIDEO_MAX_FRAG_PAYLOAD: usize =
    UDP_MAX_PAYLOAD_SIZE - VIDEO_CHUNK_HEADER_SIZE - LENGTH_PREFIX_SIZE;

const MAX_INFLIGHT_FRAMES: usize = 16;

/// One packetized data or XOR-parity chunk belonging to a single video frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PacketizedChunk {
    pub is_parity: bool,
    pub header: VideoChunkHeader,
    /// Wire payload immediately following [`VideoChunkHeader`].
    pub payload: Vec<u8>,
}

/// Complete reassembled video frame ready for hardware decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReassembledFrame {
    pub frame_id: u32,
    pub pts_us: u64,
    pub is_keyframe: bool,
    pub codec: VideoCodec,
    pub data: Vec<u8>,
}

/// Result returned by [`VideoReassembler::push_chunk`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReassemblyOutput {
    pub completed: Option<ReassembledFrame>,
    /// Set to `Some(last_good_frame)` when an incomplete older frame is evicted due to unrecoverable loss.
    pub unrecoverable_loss: Option<u32>,
}

#[inline]
fn xor_slice_into(acc: &mut [u8], len_prefix: [u8; 2], slice: &[u8]) {
    acc[0] ^= len_prefix[0];
    acc[1] ^= len_prefix[1];
    for (dst, src) in acc[LENGTH_PREFIX_SIZE..].iter_mut().zip(slice.iter()) {
        *dst ^= *src;
    }
}

/// Zero-copy streaming packetizer that writes each `VideoChunkHeader` + payload directly into a caller buffer.
pub struct VideoFramePacketizer<'a> {
    frame_id: u32,
    pts_us: u64,
    frag_total: u16,
    fec_parity_count: u8,
    flags: u8,
    max_block_len: usize,
    data: &'a [u8],
    next_data_idx: usize,
    next_parity_idx: u8,
    parity_even: [u8; VIDEO_MAX_FRAG_PAYLOAD + LENGTH_PREFIX_SIZE],
    parity_odd: [u8; VIDEO_MAX_FRAG_PAYLOAD + LENGTH_PREFIX_SIZE],
}

impl<'a> VideoFramePacketizer<'a> {
    pub fn new(
        frame_id: u32,
        pts_us: u64,
        is_keyframe: bool,
        codec: VideoCodec,
        data: &'a [u8],
        fec_parity_count: u8,
    ) -> Result<Self, ProtocolError> {
        if fec_parity_count > 2 {
            return Err(ProtocolError::FecError(format!(
                "fec_parity_count must be <= 2, got {fec_parity_count}"
            )));
        }
        if data.is_empty() {
            return Err(ProtocolError::FecError(
                "cannot packetize empty video frame".into(),
            ));
        }

        let frag_count = data.len().div_ceil(VIDEO_MAX_FRAG_PAYLOAD);
        if frag_count > u16::MAX as usize {
            return Err(ProtocolError::FrameTooLarge(data.len()));
        }
        let frag_total = frag_count as u16;

        let mut flags = match codec {
            VideoCodec::H264 => VIDEO_FLAG_H264,
            VideoCodec::Hevc => VIDEO_FLAG_HEVC,
        };
        if is_keyframe {
            flags |= VIDEO_FLAG_KEYFRAME;
        }

        let max_block_len = LENGTH_PREFIX_SIZE + data.len().min(VIDEO_MAX_FRAG_PAYLOAD);
        Ok(Self {
            frame_id,
            pts_us,
            frag_total,
            fec_parity_count,
            flags,
            max_block_len,
            data,
            next_data_idx: 0,
            next_parity_idx: 0,
            parity_even: [0u8; VIDEO_MAX_FRAG_PAYLOAD + LENGTH_PREFIX_SIZE],
            parity_odd: [0u8; VIDEO_MAX_FRAG_PAYLOAD + LENGTH_PREFIX_SIZE],
        })
    }

    pub fn total_chunks(&self) -> usize {
        self.frag_total as usize + self.fec_parity_count as usize
    }

    /// Appends the next chunk's `VideoChunkHeader` + payload onto `out`.
    /// Returns `Some(false)` for a data chunk, `Some(true)` for a parity chunk, or `None` when finished.
    pub fn next_into(&mut self, out: &mut Vec<u8>) -> Option<bool> {
        if self.next_data_idx < self.frag_total as usize {
            let idx = self.next_data_idx;
            let start = idx * VIDEO_MAX_FRAG_PAYLOAD;
            let end = (start + VIDEO_MAX_FRAG_PAYLOAD).min(self.data.len());
            let slice = &self.data[start..end];
            let len_prefix = (slice.len() as u16).to_be_bytes();

            let hdr = VideoChunkHeader {
                frame_id: self.frame_id,
                pts_us: self.pts_us,
                frag_idx: idx as u16,
                frag_total: self.frag_total,
                fec_total: self.fec_parity_count,
                flags: self.flags,
            };
            out.extend_from_slice(&hdr.encode());
            out.extend_from_slice(&len_prefix);
            out.extend_from_slice(slice);

            match self.fec_parity_count {
                1 => xor_slice_into(
                    &mut self.parity_even[..self.max_block_len],
                    len_prefix,
                    slice,
                ),
                2 => {
                    if idx % 2 == 0 {
                        xor_slice_into(
                            &mut self.parity_even[..self.max_block_len],
                            len_prefix,
                            slice,
                        );
                    } else {
                        xor_slice_into(
                            &mut self.parity_odd[..self.max_block_len],
                            len_prefix,
                            slice,
                        );
                    }
                }
                _ => {}
            }

            self.next_data_idx += 1;
            return Some(false);
        }

        if self.next_parity_idx < self.fec_parity_count {
            let p_idx = self.next_parity_idx;
            let hdr = VideoChunkHeader {
                frame_id: self.frame_id,
                pts_us: self.pts_us,
                frag_idx: p_idx as u16,
                frag_total: self.frag_total,
                fec_total: self.fec_parity_count,
                flags: self.flags,
            };
            out.extend_from_slice(&hdr.encode());
            let parity_slice =
                if p_idx == 0 || (self.fec_parity_count == 2 && self.frag_total == 1) {
                    &self.parity_even[..self.max_block_len]
                } else {
                    &self.parity_odd[..self.max_block_len]
                };
            out.extend_from_slice(parity_slice);
            self.next_parity_idx += 1;
            return Some(true);
        }

        None
    }
}

/// Splits an encoded video frame into MTU-safe chunks plus 0..=2 XOR FEC parity packets.
pub fn packetize_video_frame(
    frame_id: u32,
    pts_us: u64,
    is_keyframe: bool,
    codec: VideoCodec,
    data: &[u8],
    fec_parity_count: u8,
) -> Result<Vec<PacketizedChunk>, ProtocolError> {
    if fec_parity_count > 2 {
        return Err(ProtocolError::FecError(format!(
            "fec_parity_count must be <= 2, got {fec_parity_count}"
        )));
    }
    if data.is_empty() {
        return Err(ProtocolError::FecError(
            "cannot packetize empty video frame".into(),
        ));
    }

    let frag_count = data.len().div_ceil(VIDEO_MAX_FRAG_PAYLOAD);
    if frag_count > u16::MAX as usize {
        return Err(ProtocolError::FrameTooLarge(data.len()));
    }
    let frag_total = frag_count as u16;

    let mut flags = match codec {
        VideoCodec::H264 => VIDEO_FLAG_H264,
        VideoCodec::Hevc => VIDEO_FLAG_HEVC,
    };
    if is_keyframe {
        flags |= VIDEO_FLAG_KEYFRAME;
    }

    let max_block_len = LENGTH_PREFIX_SIZE + data.len().min(VIDEO_MAX_FRAG_PAYLOAD);
    let mut chunks = Vec::with_capacity(frag_count + fec_parity_count as usize);
    let mut parity_even = if fec_parity_count >= 1 {
        vec![0u8; max_block_len]
    } else {
        Vec::new()
    };
    let mut parity_odd = if fec_parity_count == 2 && frag_total > 1 {
        vec![0u8; max_block_len]
    } else {
        Vec::new()
    };

    for (idx, slice) in data.chunks(VIDEO_MAX_FRAG_PAYLOAD).enumerate() {
        let len_prefix = (slice.len() as u16).to_be_bytes();
        let mut block = Vec::with_capacity(LENGTH_PREFIX_SIZE + slice.len());
        block.extend_from_slice(&len_prefix);
        block.extend_from_slice(slice);

        match fec_parity_count {
            1 => xor_slice_into(&mut parity_even, len_prefix, slice),
            2 => {
                if idx % 2 == 0 {
                    xor_slice_into(&mut parity_even, len_prefix, slice);
                } else {
                    xor_slice_into(&mut parity_odd, len_prefix, slice);
                }
            }
            _ => {}
        }

        chunks.push(PacketizedChunk {
            is_parity: false,
            header: VideoChunkHeader {
                frame_id,
                pts_us,
                frag_idx: idx as u16,
                frag_total,
                fec_total: fec_parity_count,
                flags,
            },
            payload: block,
        });
    }

    match fec_parity_count {
        0 => {}
        1 => {
            chunks.push(PacketizedChunk {
                is_parity: true,
                header: VideoChunkHeader {
                    frame_id,
                    pts_us,
                    frag_idx: 0,
                    frag_total,
                    fec_total: 1,
                    flags,
                },
                payload: parity_even,
            });
        }
        2 => {
            // When frag_total == 1, odd group has 0 members; duplicate block 0 so either parity recovers it.
            let odd_parity = if frag_total == 1 {
                parity_even.clone()
            } else {
                parity_odd
            };
            chunks.push(PacketizedChunk {
                is_parity: true,
                header: VideoChunkHeader {
                    frame_id,
                    pts_us,
                    frag_idx: 0,
                    frag_total,
                    fec_total: 2,
                    flags,
                },
                payload: parity_even,
            });
            chunks.push(PacketizedChunk {
                is_parity: true,
                header: VideoChunkHeader {
                    frame_id,
                    pts_us,
                    frag_idx: 1,
                    frag_total,
                    fec_total: 2,
                    flags,
                },
                payload: odd_parity,
            });
        }
        _ => unreachable!(),
    }

    Ok(chunks)
}

struct InFlightFrame {
    pts_us: u64,
    frag_total: u16,
    fec_total: u8,
    flags: u8,
    received_data_frags: u16,
    data_frags: Vec<Option<Vec<u8>>>,
    parity_frags: [Option<Vec<u8>>; 2],
}

impl InFlightFrame {
    fn new(header: &VideoChunkHeader) -> Self {
        Self {
            pts_us: header.pts_us,
            frag_total: header.frag_total,
            fec_total: header.fec_total,
            flags: header.flags,
            received_data_frags: 0,
            data_frags: vec![None; header.frag_total as usize],
            parity_frags: [None, None],
        }
    }

    fn is_complete(&self) -> bool {
        self.received_data_frags == self.frag_total
    }

    fn try_recover(&mut self) -> Result<(), ProtocolError> {
        if self.is_complete() || (self.parity_frags[0].is_none() && self.parity_frags[1].is_none()) {
            return Ok(());
        }

        let k = self.frag_total as usize;
        if k == 0 {
            return Ok(());
        }

        match self.fec_total {
            1 => {
                self.recover_strided(0, 0, 1)?;
            }
            2 => {
                self.recover_strided(0, 0, 2)?;
                if k == 1 {
                    self.recover_strided(1, 0, 1)?;
                } else {
                    self.recover_strided(1, 1, 2)?;
                }
            }
            _ => {}
        }

        Ok(())
    }

    fn recover_strided(
        &mut self,
        parity_slot: usize,
        start: usize,
        step: usize,
    ) -> Result<(), ProtocolError> {
        if self.parity_frags[parity_slot].is_none() {
            return Ok(());
        }

        let k = self.frag_total as usize;
        let mut missing_idx = None;
        let mut idx = start;
        while idx < k {
            if self.data_frags[idx].is_none() {
                if missing_idx.is_some() {
                    return Ok(());
                }
                missing_idx = Some(idx);
            }
            idx += step;
        }
        let Some(target_idx) = missing_idx else {
            return Ok(());
        };

        let mut recovered = self.parity_frags[parity_slot]
            .take()
            .expect("checked above");
        let mut idx = start;
        while idx < k {
            if idx != target_idx
                && let Some(present) = &self.data_frags[idx]
            {
                if present.len() > recovered.len() {
                    recovered.resize(present.len(), 0);
                }
                for (dst, src) in recovered.iter_mut().zip(present.iter()) {
                    *dst ^= *src;
                }
            }
            idx += step;
        }

        if recovered.len() < LENGTH_PREFIX_SIZE {
            return Err(ProtocolError::ReassemblyError(
                "recovered FEC block shorter than length prefix".into(),
            ));
        }
        let raw_len = u16::from_be_bytes([recovered[0], recovered[1]]) as usize;
        let end = LENGTH_PREFIX_SIZE + raw_len;
        if end > recovered.len() || raw_len > VIDEO_MAX_FRAG_PAYLOAD {
            return Err(ProtocolError::ReassemblyError(format!(
                "invalid recovered fragment length {raw_len}"
            )));
        }
        recovered.truncate(end);
        self.data_frags[target_idx] = Some(recovered);
        self.received_data_frags += 1;
        Ok(())
    }

    fn assemble(&self, frame_id: u32) -> Result<ReassembledFrame, ProtocolError> {
        let mut total_len = 0usize;
        for frag in &self.data_frags {
            let block = frag
                .as_ref()
                .ok_or_else(|| ProtocolError::ReassemblyError("missing fragment".into()))?;
            if block.len() < LENGTH_PREFIX_SIZE {
                return Err(ProtocolError::ReassemblyError(
                    "fragment missing length prefix".into(),
                ));
            }
            let declared = u16::from_be_bytes([block[0], block[1]]) as usize;
            if block.len() != LENGTH_PREFIX_SIZE + declared {
                return Err(ProtocolError::ReassemblyError(format!(
                    "fragment length mismatch: expected {}, got {}",
                    declared,
                    block.len() - LENGTH_PREFIX_SIZE
                )));
            }
            total_len += declared;
        }

        let mut data = Vec::with_capacity(total_len);
        for frag in &self.data_frags {
            let block = frag.as_ref().expect("checked above");
            data.extend_from_slice(&block[LENGTH_PREFIX_SIZE..]);
        }

        let codec = if (self.flags & VIDEO_FLAG_HEVC) != 0 {
            VideoCodec::Hevc
        } else {
            VideoCodec::H264
        };
        let is_keyframe = (self.flags & VIDEO_FLAG_KEYFRAME) != 0;

        Ok(ReassembledFrame {
            frame_id,
            pts_us: self.pts_us,
            is_keyframe,
            codec,
            data,
        })
    }
}

/// Bounded sliding-window video reassembler with 0-RTT XOR FEC recovery.
pub struct VideoReassembler {
    inflight: BTreeMap<u32, InFlightFrame>,
    last_completed_frame: Option<u32>,
}

impl Default for VideoReassembler {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoReassembler {
    pub fn new() -> Self {
        Self {
            inflight: BTreeMap::new(),
            last_completed_frame: None,
        }
    }

    pub fn last_good_frame(&self) -> u32 {
        self.last_completed_frame.unwrap_or(0)
    }

    /// Clears all in-flight fragments and frame tracking (used on monitor switch or encoder reset).
    pub fn reset(&mut self) {
        self.inflight.clear();
        self.last_completed_frame = None;
    }

    /// Inserts one decrypted data or parity chunk and returns any completed frame or eviction loss.
    pub fn push_chunk(
        &mut self,
        is_parity: bool,
        header: VideoChunkHeader,
        payload: &[u8],
    ) -> Result<ReassemblyOutput, ProtocolError> {
        if header.frag_total == 0 {
            return Err(ProtocolError::ReassemblyError(
                "frag_total cannot be 0".into(),
            ));
        }

        if let Some(last) = self.last_completed_frame
            && header.frame_id <= last
        {
            if (header.flags & VIDEO_FLAG_KEYFRAME) != 0 && last.saturating_sub(header.frame_id) > 16
            {
                self.reset();
            } else {
                return Ok(ReassemblyOutput::default());
            }
        }

        let mut output = ReassemblyOutput::default();

        // Evict oldest incomplete frames when window grows beyond MAX_INFLIGHT_FRAMES.
        while self.inflight.len() >= MAX_INFLIGHT_FRAMES
            && !self.inflight.contains_key(&header.frame_id)
        {
            if let Some((&oldest_id, _)) = self.inflight.first_key_value() {
                if oldest_id < header.frame_id {
                    self.inflight.remove(&oldest_id);
                    output.unrecoverable_loss = Some(self.last_good_frame());
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        let entry = self
            .inflight
            .entry(header.frame_id)
            .or_insert_with(|| InFlightFrame::new(&header));

        if is_parity {
            let p_idx = header.frag_idx as usize;
            if p_idx < 2 && entry.parity_frags[p_idx].is_none() {
                entry.parity_frags[p_idx] = Some(payload.to_vec());
            }
        } else {
            let idx = header.frag_idx as usize;
            if idx >= entry.frag_total as usize {
                return Err(ProtocolError::ReassemblyError(format!(
                    "frag_idx {} out of bounds for frag_total {}",
                    idx, entry.frag_total
                )));
            }
            if payload.len() < LENGTH_PREFIX_SIZE {
                return Err(ProtocolError::ReassemblyError(
                    "data chunk shorter than length prefix".into(),
                ));
            }
            if entry.data_frags[idx].is_none() {
                entry.data_frags[idx] = Some(payload.to_vec());
                entry.received_data_frags += 1;
            }
        }

        entry.try_recover()?;

        if entry.is_complete() {
            let finished = self
                .inflight
                .remove(&header.frame_id)
                .expect("just checked");
            let frame = finished.assemble(header.frame_id)?;

            // Discard older incomplete frames superseded by a newer completed frame.
            while let Some((&oldest_id, _)) = self.inflight.first_key_value() {
                if oldest_id < header.frame_id {
                    self.inflight.remove(&oldest_id);
                    output.unrecoverable_loss = Some(self.last_good_frame());
                } else {
                    break;
                }
            }

            self.last_completed_frame = Some(header.frame_id);
            output.completed = Some(frame);
        }

        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use rand::{Rng, SeedableRng, rngs::StdRng};

    use super::*;

    #[test]
    fn fec_recovers_single_and_two_consecutive_drops() {
        let mut rng = StdRng::seed_from_u64(42);
        let frame_data: Vec<u8> = (0..12_345).map(|_| rng.r#gen()).collect();
        let chunks = packetize_video_frame(
            1,
            1_000,
            true,
            VideoCodec::H264,
            &frame_data,
            2,
        )
        .unwrap();

        // Drop fragments 2 and 3 (one even, one odd -> consecutive drop).
        let mut reassembler = VideoReassembler::new();
        let mut completed = None;
        for c in chunks {
            if !c.is_parity && (c.header.frag_idx == 2 || c.header.frag_idx == 3) {
                continue;
            }
            let out = reassembler
                .push_chunk(c.is_parity, c.header, &c.payload)
                .unwrap();
            if let Some(frame) = out.completed {
                completed = Some(frame);
            }
        }

        let frame = completed.expect("frame should recover via 2-parity even/odd XOR");
        assert_eq!(frame.data, frame_data);
        assert!(frame.is_keyframe);
        assert_eq!(frame.codec, VideoCodec::H264);
    }

    #[test]
    fn fec_recovers_single_fragment_frame() {
        let frame_data = b"tiny-idr-nal".to_vec();
        let chunks =
            packetize_video_frame(7, 777, true, VideoCodec::Hevc, &frame_data, 2).unwrap();
        assert_eq!(chunks.len(), 3);

        // Drop the sole data packet; parity packet 0 should recover it.
        let mut reassembler = VideoReassembler::new();
        for c in chunks.into_iter().filter(|c| c.is_parity) {
            let out = reassembler
                .push_chunk(c.is_parity, c.header, &c.payload)
                .unwrap();
            if let Some(frame) = out.completed {
                assert_eq!(frame.data, frame_data);
                assert_eq!(frame.codec, VideoCodec::Hevc);
                return;
            }
        }
        panic!("expected recovery from parity");
    }

    #[test]
    fn unrecoverable_loss_triggers_idr_signal() {
        let data_a = vec![0xAA; 8_000];
        let data_b = vec![0xBB; 8_000];
        let chunks_a = packetize_video_frame(1, 100, true, VideoCodec::H264, &data_a, 1).unwrap();
        let chunks_b =
            packetize_video_frame(2, 200, false, VideoCodec::H264, &data_b, 1).unwrap();

        let mut reassembler = VideoReassembler::new();
        // Drop two data fragments in frame 1 (unrecoverable with fec=1).
        for c in chunks_a {
            if !c.is_parity && (c.header.frag_idx == 0 || c.header.frag_idx == 1) {
                continue;
            }
            reassembler
                .push_chunk(c.is_parity, c.header, &c.payload)
                .unwrap();
        }

        let mut saw_loss = false;
        let mut got_b = false;
        for c in chunks_b {
            let out = reassembler
                .push_chunk(c.is_parity, c.header, &c.payload)
                .unwrap();
            if out.unrecoverable_loss.is_some() {
                saw_loss = true;
            }
            if let Some(f) = out.completed {
                assert_eq!(f.data, data_b);
                got_b = true;
            }
        }
        assert!(saw_loss);
        assert!(got_b);
    }

    #[test]
    fn reassembler_recovers_after_encoder_frame_id_reset() {
        let mut reassembler = VideoReassembler::new();
        let old_frame = vec![0x11; 2_000];
        for c in packetize_video_frame(100, 1000, true, VideoCodec::H264, &old_frame, 1).unwrap() {
            let _ = reassembler
                .push_chunk(c.is_parity, c.header, &c.payload)
                .unwrap();
        }
        assert_eq!(reassembler.last_good_frame(), 100);

        // Host encoder restarts and resets frame_id back to 1 with a keyframe.
        let new_idr = vec![0x22; 2_000];
        let mut got_reset = None;
        for c in packetize_video_frame(1, 50, true, VideoCodec::H264, &new_idr, 1).unwrap() {
            let out = reassembler
                .push_chunk(c.is_parity, c.header, &c.payload)
                .unwrap();
            if let Some(f) = out.completed {
                got_reset = Some(f);
            }
        }
        let recovered = got_reset.expect("reassembler should reset on keyframe after frame_id jump");
        assert_eq!(recovered.frame_id, 1);
        assert_eq!(recovered.data, new_idr);
    }

    #[test]
    fn streaming_packetizer_matches_packetize_video_frame() {
        let mut rng = StdRng::seed_from_u64(99);
        for &(len, fec) in &[(17, 0u8), (17, 2), (5_000, 1), (12_345, 2)] {
            let data: Vec<u8> = (0..len).map(|_| rng.r#gen()).collect();
            let expected =
                packetize_video_frame(11, 22_000, true, VideoCodec::Hevc, &data, fec).unwrap();
            let mut pkt =
                VideoFramePacketizer::new(11, 22_000, true, VideoCodec::Hevc, &data, fec).unwrap();
            assert_eq!(pkt.total_chunks(), expected.len());

            let mut actual = Vec::new();
            let mut buf = Vec::with_capacity(UDP_MAX_PAYLOAD_SIZE);
            while let Some(is_parity) = pkt.next_into(&mut buf) {
                let hdr = VideoChunkHeader::decode(&buf[..VIDEO_CHUNK_HEADER_SIZE]).unwrap();
                actual.push(PacketizedChunk {
                    is_parity,
                    header: hdr,
                    payload: buf[VIDEO_CHUNK_HEADER_SIZE..].to_vec(),
                });
                buf.clear();
            }
            assert_eq!(actual, expected);
        }
    }
}
