use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use opus_pure::{Application, MAX_PACKET_BYTES, OpusDecoder, OpusEncoder};
use tracing::{debug, warn};
use windows::Win32::{
    Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient,
        IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
        WAVEFORMATEXTENSIBLE, eConsole, eRender,
    },
    System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree},
};

const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: windows_core::GUID =
    windows_core::GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

use crate::{AudioDecoder, AudioEncoder, EncodedAudioPacket, MediaError};

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u8 = 2;
/// 10ms frame size at 48kHz (480 samples/channel = 960 interleaved f32 values).
pub const AUDIO_FRAME_SAMPLES: usize = 480;

/// Pure-Rust low-delay Opus encoder (48kHz stereo, 10ms frames).
pub struct OpusAudioEncoder {
    encoder: OpusEncoder,
    seq: u32,
    scratch: Vec<u8>,
}

impl OpusAudioEncoder {
    pub fn new(bitrate_bps: i32) -> Result<Self, MediaError> {
        let mut encoder = OpusEncoder::new(
            AUDIO_SAMPLE_RATE as i32,
            AUDIO_CHANNELS as usize,
            Application::RestrictedLowDelay,
        )
        .map_err(|e| MediaError::AudioError(format!("OpusEncoder init failed: {e}")))?;
        encoder.bitrate_bps = bitrate_bps;
        Ok(Self {
            encoder,
            seq: 0,
            scratch: vec![0u8; MAX_PACKET_BYTES],
        })
    }

    pub fn encode_frame(&mut self, pcm: &[f32], pts_us: u64) -> Result<EncodedAudioPacket, MediaError> {
        let expected = AUDIO_FRAME_SAMPLES * AUDIO_CHANNELS as usize;
        if pcm.len() != expected {
            return Err(MediaError::AudioError(format!(
                "expected {expected} f32 samples, got {}",
                pcm.len()
            )));
        }
        let n = self
            .encoder
            .encode(pcm, AUDIO_FRAME_SAMPLES, &mut self.scratch)
            .map_err(|e| MediaError::AudioError(format!("opus encode failed: {e}")))?;
        self.seq = self.seq.wrapping_add(1);
        Ok(EncodedAudioPacket {
            seq: self.seq,
            pts_us,
            sample_rate: AUDIO_SAMPLE_RATE,
            channels: AUDIO_CHANNELS,
            data: Bytes::copy_from_slice(&self.scratch[..n]),
        })
    }
}

impl AudioEncoder for OpusAudioEncoder {
    fn encode_f32(&mut self, pcm: &[f32], pts_us: u64) -> Result<EncodedAudioPacket, MediaError> {
        self.encode_frame(pcm, pts_us)
    }
}

/// Pure-Rust low-delay Opus decoder (48kHz stereo).
pub struct OpusAudioDecoder {
    decoder: OpusDecoder,
}

impl OpusAudioDecoder {
    pub fn new() -> Result<Self, MediaError> {
        let decoder = OpusDecoder::new(AUDIO_SAMPLE_RATE as i32, AUDIO_CHANNELS as usize)
            .map_err(|e| MediaError::AudioError(format!("OpusDecoder init failed: {e}")))?;
        Ok(Self { decoder })
    }

    pub fn decode_frame(&mut self, packet: &[u8]) -> Result<Vec<f32>, MediaError> {
        let mut out = vec![0.0f32; AUDIO_FRAME_SAMPLES * AUDIO_CHANNELS as usize * 2];
        let samples_per_ch = self
            .decoder
            .decode(packet, AUDIO_FRAME_SAMPLES * 2, &mut out)
            .map_err(|e| MediaError::AudioError(format!("opus decode failed: {e}")))?;
        out.truncate(samples_per_ch * AUDIO_CHANNELS as usize);
        Ok(out)
    }
}

impl AudioDecoder for OpusAudioDecoder {
    fn decode_f32(&mut self, packet: &[u8]) -> Result<Vec<f32>, MediaError> {
        self.decode_frame(packet)
    }
}

fn make_f32_stereo_format() -> WAVEFORMATEXTENSIBLE {
    let block_align = AUDIO_CHANNELS as u16 * 4;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: 0xFFFE, // WAVE_FORMAT_EXTENSIBLE
            nChannels: AUDIO_CHANNELS as u16,
            nSamplesPerSec: AUDIO_SAMPLE_RATE,
            nAvgBytesPerSec: AUDIO_SAMPLE_RATE * block_align as u32,
            nBlockAlign: block_align,
            wBitsPerSample: 32,
            cbSize: (std::mem::size_of::<WAVEFORMATEXTENSIBLE>()
                - std::mem::size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 32,
        },
        dwChannelMask: 0x3, // SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

/// Captures system playback audio via WASAPI shared-mode loopback (48kHz stereo f32).
pub struct WasapiLoopbackCapture {
    stop_flag: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl WasapiLoopbackCapture {
    pub fn spawn<F>(mut on_chunk: F) -> Result<Self, MediaError>
    where
        F: FnMut(&[f32], u64) + Send + 'static,
    {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_worker = stop_flag.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), MediaError>>(1);

        let handle = std::thread::Builder::new()
            .name("zerocast-wasapi-loopback".into())
            .spawn(move || unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let init = (|| -> Result<(IAudioClient, IAudioCaptureClient), MediaError> {
                    let enumerator: IMMDeviceEnumerator =
                        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                    let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
                    let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;

                    let fmt = make_f32_stereo_format();
                    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                    // 30ms buffer in 100ns units
                    client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        flags,
                        300_000,
                        0,
                        &fmt.Format,
                        None,
                    )?;
                    let capture: IAudioCaptureClient = client.GetService()?;
                    client.Start()?;
                    Ok((client, capture))
                })();

                let (client, capture) = match init {
                    Ok(pair) => {
                        let _ = ready_tx.send(Ok(()));
                        pair
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };

                let frame_floats = AUDIO_FRAME_SAMPLES * AUDIO_CHANNELS as usize;
                let mut accum: Vec<f32> = Vec::with_capacity(frame_floats * 4);
                let epoch = Instant::now();

                while !stop_worker.load(Ordering::Relaxed) {
                    let mut packet_frames = capture.GetNextPacketSize().unwrap_or(0);
                    if packet_frames == 0 {
                        std::thread::sleep(Duration::from_millis(3));
                        continue;
                    }

                    while packet_frames > 0 && !stop_worker.load(Ordering::Relaxed) {
                        let mut data_ptr: *mut u8 = std::ptr::null_mut();
                        let mut num_frames = 0u32;
                        let mut flags = 0u32;
                        if capture
                            .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                            .is_err()
                        {
                            break;
                        }

                        let float_count = num_frames as usize * AUDIO_CHANNELS as usize;
                        if (flags & 0x2) != 0 || data_ptr.is_null() {
                            // AUDCLNT_BUFFERFLAGS_SILENT
                            accum.resize(accum.len() + float_count, 0.0);
                        } else {
                            let slice = std::slice::from_raw_parts(
                                data_ptr.cast::<f32>(),
                                float_count,
                            );
                            accum.extend_from_slice(slice);
                        }
                        let _ = capture.ReleaseBuffer(num_frames);

                        while accum.len() >= frame_floats {
                            let pts_us = epoch.elapsed().as_micros() as u64;
                            on_chunk(&accum[..frame_floats], pts_us);
                            accum.drain(..frame_floats);
                        }

                        packet_frames = capture.GetNextPacketSize().unwrap_or(0);
                    }
                }

                let _ = client.Stop();
                debug!("WASAPI loopback capture stopped");
            })
            .map_err(|e| MediaError::AudioError(format!("spawn failed: {e}")))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop_flag,
                handle: Some(handle),
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err(MediaError::AudioError(
                    "WASAPI loopback thread aborted during startup".into(),
                ))
            }
        }
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WasapiLoopbackCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Low-latency shared-mode WASAPI audio player consuming decoded 48kHz stereo f32 PCM.
pub struct WasapiAudioPlayer {
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
}

unsafe impl Send for WasapiAudioPlayer {}

impl WasapiAudioPlayer {
    pub fn new() -> Result<Self, MediaError> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;

            let fmt = make_f32_stereo_format();
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            // 40ms jitter cushion
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                400_000,
                0,
                &fmt.Format,
                None,
            )?;
            let buffer_frames = client.GetBufferSize()?;
            let render: IAudioRenderClient = client.GetService()?;
            client.Start()?;
            let _ = CoTaskMemFree;

            Ok(Self {
                client,
                render,
                buffer_frames,
            })
        }
    }

    pub fn write_f32(&self, pcm: &[f32]) {
        unsafe {
            let frames = (pcm.len() / AUDIO_CHANNELS as usize) as u32;
            if frames == 0 {
                return;
            }
            let padding = self.client.GetCurrentPadding().unwrap_or(0);
            let avail = self.buffer_frames.saturating_sub(padding);
            let to_write = frames.min(avail);
            if to_write == 0 {
                return;
            }
            match self.render.GetBuffer(to_write) {
                Ok(ptr) => {
                    let count = to_write as usize * AUDIO_CHANNELS as usize;
                    std::ptr::copy_nonoverlapping(pcm.as_ptr(), ptr.cast::<f32>(), count);
                    let _ = self.render.ReleaseBuffer(to_write, 0);
                }
                Err(err) => {
                    warn!(?err, "WASAPI GetBuffer failed");
                }
            }
        }
    }
}

impl Drop for WasapiAudioPlayer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}
