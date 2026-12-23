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
const MAX_VIDEO_FRAGS: u16 = 8192;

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
        if frag_count > MAX_VIDEO_FRAGS as usize {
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
                    if idx.is_multiple_of(2) {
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
    last_completed_pts_us: Option<u64>,
    recent_keyframes: [Option<(u32, u64)>; 4],
    recent_kf_idx: usize,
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
            last_completed_pts_us: None,
            recent_keyframes: [None; 4],
            recent_kf_idx: 0,
        }
    }

    pub fn last_good_frame(&self) -> u32 {
        self.last_completed_frame.unwrap_or(0)
    }

    /// Clears all in-flight fragments and frame tracking (used on monitor switch or encoder reset).
    pub fn reset(&mut self) {
        self.inflight.clear();
        self.last_completed_frame = None;
        self.last_completed_pts_us = None;
        self.recent_keyframes = [None; 4];
        self.recent_kf_idx = 0;
    }

    /// Inserts one decrypted data or parity chunk and returns any completed frame or eviction loss.
    pub fn push_chunk(
        &mut self,
        is_parity: bool,
        header: VideoChunkHeader,
        payload: &[u8],
    ) -> Result<ReassemblyOutput, ProtocolError> {
        if header.frag_total == 0 || header.frag_total > MAX_VIDEO_FRAGS {
            return Err(ProtocolError::ReassemblyError(format!(
                "invalid frag_total {}",
                header.frag_total
            )));
        }
        if header.fec_total > 2 {
            return Err(ProtocolError::ReassemblyError(format!(
                "invalid fec_total {}",
                header.fec_total
            )));
        }
        let max_block_len = LENGTH_PREFIX_SIZE + VIDEO_MAX_FRAG_PAYLOAD;
        if is_parity {
            if (header.frag_idx as usize) >= (header.fec_total as usize) {
                return Err(ProtocolError::ReassemblyError(format!(
                    "parity frag_idx {} out of bounds for fec_total {}",
                    header.frag_idx, header.fec_total
                )));
            }
            if payload.len() < LENGTH_PREFIX_SIZE || payload.len() > max_block_len {
                return Err(ProtocolError::ReassemblyError(format!(
                    "invalid parity payload length {}",
                    payload.len()
                )));
            }
        } else {
            if header.frag_idx >= header.frag_total {
                return Err(ProtocolError::ReassemblyError(format!(
                    "frag_idx {} out of bounds for frag_total {}",
                    header.frag_idx, header.frag_total
                )));
            }
            if payload.len() < LENGTH_PREFIX_SIZE || payload.len() > max_block_len {
                return Err(ProtocolError::ReassemblyError(format!(
                    "invalid data payload length {}",
                    payload.len()
                )));
            }
            let declared = u16::from_be_bytes([payload[0], payload[1]]) as usize;
            if LENGTH_PREFIX_SIZE + declared != payload.len() {
                return Err(ProtocolError::ReassemblyError(format!(
                    "data fragment length mismatch: declared {}, got {}",
                    declared,
                    payload.len() - LENGTH_PREFIX_SIZE
                )));
            }
        }

        if let Some(last) = self.last_completed_frame
            && header.frame_id <= last
        {
            let is_fresh_keyframe = !is_parity
                && (header.flags & VIDEO_FLAG_KEYFRAME) != 0
                && !self
                    .recent_keyframes
                    .contains(&Some((header.frame_id, header.pts_us)));
            let looks_like_reset = header.frame_id == 1
                || self
                    .last_completed_pts_us
                    .is_some_and(|p| header.pts_us > p);
            if is_fresh_keyframe && looks_like_reset {
                self.inflight.clear();
                self.last_completed_frame = None;
                self.last_completed_pts_us = None;
            } else {
                return Ok(ReassemblyOutput::default());
            }
        }

        let mut output = ReassemblyOutput::default();

        // Enforce MAX_INFLIGHT_FRAMES strictly before inserting a new frame.
        if !self.inflight.contains_key(&header.frame_id) {
            while self.inflight.len() >= MAX_INFLIGHT_FRAMES {
                if let Some((&oldest_id, _)) = self.inflight.first_key_value() {
                    if oldest_id < header.frame_id {
                        self.inflight.remove(&oldest_id);
                        output.unrecoverable_loss = Some(self.last_good_frame());
                    } else {
                        return Ok(output);
                    }
                } else {
                    break;
                }
            }
        } else if let Some(existing) = self.inflight.get(&header.frame_id)
            && (existing.frag_total != header.frag_total || existing.fec_total != header.fec_total)
        {
            return Err(ProtocolError::ReassemblyError(
                "mismatched frag_total or fec_total for in-flight frame".into(),
            ));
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
            self.last_completed_pts_us = Some(frame.pts_us);
            if frame.is_keyframe {
                self.recent_keyframes[self.recent_kf_idx] = Some((frame.frame_id, frame.pts_us));
                self.recent_kf_idx = (self.recent_kf_idx + 1) % self.recent_keyframes.len();
            }
            output.completed = Some(frame);
        }

        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use rand::{Rng, SeedableRng, rngs::StdRng};

    use super::*;

    struct TestChunk {
        is_parity: bool,
        header: VideoChunkHeader,
        payload: Vec<u8>,
    }

    fn packetize_video_frame(
        frame_id: u32,
        pts_us: u64,
        is_keyframe: bool,
        codec: VideoCodec,
        data: &[u8],
        fec_parity_count: u8,
    ) -> Result<Vec<TestChunk>, ProtocolError> {
        let mut pkt = VideoFramePacketizer::new(
            frame_id,
            pts_us,
            is_keyframe,
            codec,
            data,
            fec_parity_count,
        )?;
        let mut out = Vec::with_capacity(pkt.total_chunks());
        let mut buf = Vec::with_capacity(UDP_MAX_PAYLOAD_SIZE);
        while let Some(is_parity) = pkt.next_into(&mut buf) {
            let header = VideoChunkHeader::decode(&buf[..VIDEO_CHUNK_HEADER_SIZE])?;
            out.push(TestChunk {
                is_parity,
                header,
                payload: buf[VIDEO_CHUNK_HEADER_SIZE..].to_vec(),
            });
            buf.clear();
        }
        Ok(out)
    }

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
    fn streaming_packetizer_roundtrips_all_fec_modes() {
        let mut rng = StdRng::seed_from_u64(99);
        for &(len, fec) in &[(17, 0u8), (17, 2), (5_000, 1), (12_345, 2)] {
            let data: Vec<u8> = (0..len).map(|_| rng.r#gen()).collect();
            let chunks =
                packetize_video_frame(11, 22_000, true, VideoCodec::Hevc, &data, fec).unwrap();
            let mut reassembler = VideoReassembler::new();
            let mut completed = None;
            for c in chunks {
                let out = reassembler
                    .push_chunk(c.is_parity, c.header, &c.payload)
                    .unwrap();
                if let Some(f) = out.completed {
                    completed = Some(f);
                }
            }
            assert_eq!(completed.expect("frame reassembled").data, data);
        }
    }

    #[test]
    fn reassembler_enforces_max_inflight_on_descending_frame_ids() {
        let mut reassembler = VideoReassembler::new();
        for fid in (1..=30u32).rev() {
            let hdr = VideoChunkHeader {
                frame_id: fid,
                pts_us: fid as u64 * 1000,
                frag_idx: 0,
                frag_total: 2,
                fec_total: 0,
                flags: VIDEO_FLAG_H264,
            };
            let payload = [0u8, 4, 1, 2, 3, 4];
            let _ = reassembler.push_chunk(false, hdr, &payload).unwrap();
            assert!(reassembler.inflight.len() <= MAX_INFLIGHT_FRAMES);
        }
    }

    #[test]
    fn reassembler_rejects_invalid_chunks_before_allocating() {
        let mut reassembler = VideoReassembler::new();
        let huge = VideoChunkHeader {
            frame_id: 1,
            pts_us: 100,
            frag_idx: 0,
            frag_total: u16::MAX,
            fec_total: 0,
            flags: VIDEO_FLAG_H264,
        };
        assert!(reassembler.push_chunk(false, huge, &[0, 1, 0xAA]).is_err());
        assert!(reassembler.inflight.is_empty());

        let bad_idx = VideoChunkHeader {
            frame_id: 2,
            pts_us: 200,
            frag_idx: 2,
            frag_total: 2,
            fec_total: 0,
            flags: VIDEO_FLAG_H264,
        };
        assert!(reassembler.push_chunk(false, bad_idx, &[0, 1, 0xAA]).is_err());
        assert!(reassembler.inflight.is_empty());

        let truncated = VideoChunkHeader {
            frame_id: 3,
            pts_us: 300,
            frag_idx: 0,
            frag_total: 1,
            fec_total: 0,
            flags: VIDEO_FLAG_H264,
        };
        assert!(reassembler.push_chunk(false, truncated, &[0]).is_err());
        assert!(reassembler.inflight.is_empty());
    }

    #[test]
    fn reassembler_handles_early_encoder_reset_and_ignores_dup_keyframe() {
        let mut reassembler = VideoReassembler::new();
        let frame4 = vec![0x44u8; 500];
        for c in packetize_video_frame(4, 4000, true, VideoCodec::H264, &frame4, 0).unwrap() {
            let _ = reassembler.push_chunk(c.is_parity, c.header, &c.payload).unwrap();
        }
        assert_eq!(reassembler.last_good_frame(), 4);

        // Duplicate chunk of the already-completed keyframe (same frame_id=4, pts=4000) must not reset.
        let dup = packetize_video_frame(4, 4000, true, VideoCodec::H264, &frame4, 0).unwrap();
        let out = reassembler.push_chunk(dup[0].is_parity, dup[0].header, &dup[0].payload).unwrap();
        assert!(out.completed.is_none());
        assert_eq!(reassembler.last_good_frame(), 4);

        // Early encoder reset (last=4 <= 16) with fresh keyframe frame_id=1, pts=5000 must succeed.
        let new_idr = vec![0x99u8; 600];
        let mut got = None;
        for c in packetize_video_frame(1, 5000, true, VideoCodec::H264, &new_idr, 0).unwrap() {
            if let Some(f) = reassembler.push_chunk(c.is_parity, c.header, &c.payload).unwrap().completed {
                got = Some(f);
            }
        }
        let recovered = got.expect("early encoder reset IDR should complete");
        assert_eq!(recovered.frame_id, 1);
        assert_eq!(recovered.data, new_idr);
    }

    #[test]
    fn reassembler_rejects_mismatched_fec_total_for_inflight_frame() {
        let mut reassembler = VideoReassembler::new();
        let h1 = VideoChunkHeader {
            frame_id: 7,
            pts_us: 7000,
            frag_idx: 0,
            frag_total: 2,
            fec_total: 1,
            flags: VIDEO_FLAG_H264,
        };
        let h2 = VideoChunkHeader {
            frame_id: 7,
            pts_us: 7000,
            frag_idx: 1,
            frag_total: 2,
            fec_total: 2,
            flags: VIDEO_FLAG_H264,
        };
        let payload = [0u8, 4, 1, 2, 3, 4];
        assert!(reassembler.push_chunk(false, h1, &payload).is_ok());
        assert!(reassembler.push_chunk(false, h2, &payload).is_err());
    }

    #[test]
    fn reassembler_accepts_frame0_pts0_and_ignores_stale_delayed_keyframe() {
        let mut reassembler = VideoReassembler::new();
        // Prime with frame 20 at pts 20000.
        let f20 = vec![0x20u8; 400];
        for c in packetize_video_frame(20, 20_000, true, VideoCodec::H264, &f20, 0).unwrap() {
            let _ = reassembler.push_chunk(c.is_parity, c.header, &c.payload).unwrap();
        }
        assert_eq!(reassembler.last_good_frame(), 20);

        // Stale delayed keyframe (frame_id=0, pts_us=0; last - frame_id > 16, pts <= 20000) must be ignored.
        let stale = packetize_video_frame(0, 0, true, VideoCodec::H264, &[0xAAu8; 200], 0).unwrap();
        let out = reassembler
            .push_chunk(stale[0].is_parity, stale[0].header, &stale[0].payload)
            .unwrap();
        assert!(out.completed.is_none());
        assert_eq!(reassembler.last_good_frame(), 20);

        // On a fresh reassembler, (frame_id=0, pts_us=0) keyframe must be accepted and not treated as seen.
        let mut fresh = VideoReassembler::new();
        let mut got = None;
        for c in stale {
            if let Some(f) = fresh.push_chunk(c.is_parity, c.header, &c.payload).unwrap().completed {
                got = Some(f);
            }
        }
        let completed = got.expect("frame 0 pts 0 keyframe should complete");
        assert_eq!(completed.frame_id, 0);
        assert_eq!(completed.pts_us, 0);
    }
}
