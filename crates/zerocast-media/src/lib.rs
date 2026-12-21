//! Native Windows GPU zero-copy media pipeline (DXGI, D3D11, Media Foundation HW MFT, WASAPI, Opus)
//! plus 1-Encode-to-N-Subscribers Server fan-out broker.

pub mod audio;
pub mod capture;
pub mod d3d11;
pub mod error;
pub mod fanout;
mod mf_async;
pub mod mf_decoder;
pub mod mf_encoder;

pub use audio::{
    AUDIO_CHANNELS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE, OpusAudioDecoder, OpusAudioEncoder,
    WasapiAudioPlayer, WasapiLoopbackCapture,
};
pub use capture::{CaptureOutcome, DxgiCapturer, GdiDesktopCapturer};
pub use d3d11::{
    BgraToNv12Converter, CpuNv12Frame, D3D11Context, GpuNv12Frame, Nv12StagingReader,
    SharedGpuTexture, convert_bgra_to_nv12_cpu, enable_per_monitor_dpi_awareness, ensure_com_mta,
    ensure_mf_started, enumerate_monitors, monitor_physical_dimensions,
};
pub use error::MediaError;
pub use fanout::{MediaFanoutBroker, MediaSubscription};
pub use mf_decoder::MfVideoDecoder;
pub use mf_encoder::{EncoderMode, MfEncoderConfig, MfVideoEncoder};

use bytes::Bytes;
use zerocast_protocol::VideoCodec;

/// Encoded H.264/HEVC Annex-B frame ready for packetization and fan-out.
#[derive(Debug, Clone)]
pub struct EncodedVideoFrame {
    pub frame_id: u32,
    pub pts_us: u64,
    pub is_keyframe: bool,
    pub codec: VideoCodec,
    pub data: Bytes,
}

/// Encoded Opus packet (10ms stereo 48kHz) ready for UDP transmission.
#[derive(Debug, Clone)]
pub struct EncodedAudioPacket {
    pub seq: u32,
    pub pts_us: u64,
    pub sample_rate: u32,
    pub channels: u8,
    pub data: Bytes,
}

/// Platform-agnostic video encoder trait.
pub trait VideoEncoder: Send {
    fn encode_gpu_nv12(
        &mut self,
        frame: &GpuNv12Frame,
        force_idr: bool,
    ) -> Result<Option<EncodedVideoFrame>, MediaError>;

    fn request_idr(&mut self);
}

/// Platform-agnostic video decoder trait.
pub trait VideoDecoder: Send {
    fn decode_frame(&mut self, frame: &EncodedVideoFrame) -> Result<Vec<GpuNv12Frame>, MediaError>;
}

/// Platform-agnostic audio encoder trait.
pub trait AudioEncoder: Send {
    fn encode_f32(&mut self, pcm: &[f32], pts_us: u64) -> Result<EncodedAudioPacket, MediaError>;
}

/// Platform-agnostic audio decoder trait.
pub trait AudioDecoder: Send {
    fn decode_f32(&mut self, packet: &[u8]) -> Result<Vec<f32>, MediaError>;
}
