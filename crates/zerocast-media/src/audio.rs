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
    Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient,
        IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
        WAVEFORMATEXTENSIBLE, eConsole, eRender,
    },
    System::{
        Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree},
        Threading::{CreateEventW, SetEvent, WaitForSingleObject},
    },
};

const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: windows_core::GUID =
    windows_core::GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

use crate::{EncodedAudioPacket, MediaError};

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

/// Pure-Rust low-delay Opus decoder (48kHz stereo).
pub struct OpusAudioDecoder {
    decoder: OpusDecoder,
    scratch: Vec<f32>,
}

impl OpusAudioDecoder {
    pub fn new() -> Result<Self, MediaError> {
        let decoder = OpusDecoder::new(AUDIO_SAMPLE_RATE as i32, AUDIO_CHANNELS as usize)
            .map_err(|e| MediaError::AudioError(format!("OpusDecoder init failed: {e}")))?;
        Ok(Self {
            decoder,
            scratch: vec![0.0f32; AUDIO_FRAME_SAMPLES * AUDIO_CHANNELS as usize * 2],
        })
    }

    pub fn decode_frame(&mut self, packet: &[u8]) -> Result<Vec<f32>, MediaError> {
        self.decode_frame_ref(packet).map(|pcm| pcm.to_vec())
    }

    /// Decodes `packet` into the internal reusable scratch buffer and returns the decoded slice.
    pub fn decode_frame_ref(&mut self, packet: &[u8]) -> Result<&[f32], MediaError> {
        let max_samples = AUDIO_FRAME_SAMPLES * AUDIO_CHANNELS as usize * 2;
        if self.scratch.len() < max_samples {
            self.scratch.resize(max_samples, 0.0);
        }
        let samples_per_ch = self
            .decoder
            .decode(packet, AUDIO_FRAME_SAMPLES * 2, &mut self.scratch)
            .map_err(|e| MediaError::AudioError(format!("opus decode failed: {e}")))?;
        Ok(&self.scratch[..samples_per_ch * AUDIO_CHANNELS as usize])
    }

    /// Decodes `packet` directly into a caller-provided reusable buffer.
    pub fn decode_frame_into(
        &mut self,
        packet: &[u8],
        out: &mut Vec<f32>,
    ) -> Result<(), MediaError> {
        let max_samples = AUDIO_FRAME_SAMPLES * AUDIO_CHANNELS as usize * 2;
        out.resize(max_samples, 0.0);
        let samples_per_ch = self
            .decoder
            .decode(packet, AUDIO_FRAME_SAMPLES * 2, out)
            .map_err(|e| MediaError::AudioError(format!("opus decode failed: {e}")))?;
        out.truncate(samples_per_ch * AUDIO_CHANNELS as usize);
        Ok(())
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

const SILENCE_HANGOVER_FRAMES: u32 = 20;
const SILENCE_THRESHOLD: f32 = 1e-5;

#[inline]
fn is_silent_pcm(pcm: &[f32]) -> bool {
    pcm.iter().all(|&s| s.abs() < SILENCE_THRESHOLD)
}

struct WinEvent(HANDLE);

unsafe impl Send for WinEvent {}
unsafe impl Sync for WinEvent {}

impl WinEvent {
    fn new() -> Result<Self, MediaError> {
        unsafe {
            let h = CreateEventW(None, false, false, None)?;
            Ok(Self(h))
        }
    }

    fn handle(&self) -> HANDLE {
        self.0
    }

    fn signal(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }

    fn wait(&self, timeout_ms: u32) -> u32 {
        unsafe { WaitForSingleObject(self.0, timeout_ms).0 }
    }
}

impl Drop for WinEvent {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

unsafe fn init_loopback_device(
    event_handle: HANDLE,
) -> Result<(IAudioClient, IAudioCaptureClient, bool), MediaError> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;

        let fmt = make_f32_stereo_format();
        let base_flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

        let ev_client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        // 30ms buffer in 100ns units; prefer event-driven callback, fall back to polling if driver rejects it.
        let (client, event_driven) = if ev_client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                base_flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                300_000,
                0,
                &fmt.Format,
                None,
            )
            .is_ok()
            && ev_client.SetEventHandle(event_handle).is_ok()
        {
            (ev_client, true)
        } else {
            drop(ev_client);
            let poll_client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            poll_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                base_flags,
                300_000,
                0,
                &fmt.Format,
                None,
            )?;
            (poll_client, false)
        };
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        Ok((client, capture, event_driven))
    }
}

fn sleep_stop_aware(stop: &AtomicBool, total: Duration) -> bool {
    let deadline = Instant::now() + total;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
    false
}

/// Captures system playback audio via WASAPI shared-mode loopback (48kHz stereo f32).
pub struct WasapiLoopbackCapture {
    stop_flag: Arc<AtomicBool>,
    event: Arc<WinEvent>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl WasapiLoopbackCapture {
    pub fn spawn<F>(mut on_chunk: F) -> Result<Self, MediaError>
    where
        F: FnMut(&[f32], u64) + Send + 'static,
    {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_worker = stop_flag.clone();
        let event = Arc::new(WinEvent::new()?);
        let event_worker = event.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), MediaError>>(1);

        let handle = std::thread::Builder::new()
            .name("zerocast-wasapi-loopback".into())
            .spawn(move || unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let (mut client, mut capture, mut event_driven) =
                    match init_loopback_device(event_worker.handle()) {
                        Ok(triple) => {
                            let _ = ready_tx.send(Ok(()));
                            triple
                        }
                        Err(err) => {
                            let _ = ready_tx.send(Err(err));
                            return;
                        }
                    };

                let frame_floats = AUDIO_FRAME_SAMPLES * AUDIO_CHANNELS as usize;
                let mut accum: Vec<f32> = Vec::with_capacity(frame_floats * 4);
                let mut consecutive_silent_frames = 0u32;
                let mut consecutive_empty_wakes = 0u32;
                let epoch = Instant::now();

                while !stop_worker.load(Ordering::Relaxed) {
                    let mut device_err = false;
                    let mut packet_frames = match capture.GetNextPacketSize() {
                        Ok(n) => n,
                        Err(err) => {
                            warn!(?err, "WASAPI loopback GetNextPacketSize failed; reinitializing");
                            device_err = true;
                            0
                        }
                    };

                    if !device_err && packet_frames == 0 {
                        if event_driven {
                            let wait_res = event_worker.wait(100);
                            if wait_res == WAIT_TIMEOUT.0 {
                                consecutive_empty_wakes = 0;
                                if consecutive_silent_frames >= SILENCE_HANGOVER_FRAMES {
                                    accum.clear();
                                }
                            } else if wait_res == WAIT_OBJECT_0.0 {
                                consecutive_empty_wakes = consecutive_empty_wakes.saturating_add(1);
                                if consecutive_empty_wakes >= 8 {
                                    // Avoid spinning at 100% CPU when a driver leaves the event signaled with 0 frames.
                                    std::thread::sleep(Duration::from_millis(5));
                                }
                            } else {
                                std::thread::sleep(Duration::from_millis(5));
                            }
                        } else {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        continue;
                    }

                    if !device_err {
                        consecutive_empty_wakes = 0;
                    }

                    while !device_err && packet_frames > 0 && !stop_worker.load(Ordering::Relaxed) {
                        let mut data_ptr: *mut u8 = std::ptr::null_mut();
                        let mut num_frames = 0u32;
                        let mut flags = 0u32;
                        if let Err(err) =
                            capture.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                        {
                            warn!(?err, "WASAPI loopback GetBuffer failed; reinitializing");
                            device_err = true;
                            break;
                        }

                        let is_silent_flag = (flags & 0x2) != 0 || data_ptr.is_null();
                        if is_silent_flag
                            && consecutive_silent_frames >= SILENCE_HANGOVER_FRAMES
                            && accum.is_empty()
                        {
                            let _ = capture.ReleaseBuffer(num_frames);
                            packet_frames = match capture.GetNextPacketSize() {
                                Ok(n) => n,
                                Err(_) => {
                                    device_err = true;
                                    0
                                }
                            };
                            continue;
                        }

                        let float_count = num_frames as usize * AUDIO_CHANNELS as usize;
                        if is_silent_flag {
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
                            let chunk = &accum[..frame_floats];
                            if is_silent_pcm(chunk) {
                                consecutive_silent_frames =
                                    consecutive_silent_frames.saturating_add(1);
                                if consecutive_silent_frames <= SILENCE_HANGOVER_FRAMES {
                                    let pts_us = epoch.elapsed().as_micros() as u64;
                                    on_chunk(chunk, pts_us);
                                }
                            } else {
                                consecutive_silent_frames = 0;
                                let pts_us = epoch.elapsed().as_micros() as u64;
                                on_chunk(chunk, pts_us);
                            }
                            accum.drain(..frame_floats);
                        }

                        packet_frames = match capture.GetNextPacketSize() {
                            Ok(n) => n,
                            Err(err) => {
                                warn!(?err, "WASAPI loopback GetNextPacketSize failed; reinitializing");
                                device_err = true;
                                0
                            }
                        };
                    }

                    if device_err {
                        let _ = client.Stop();
                        accum.clear();
                        consecutive_empty_wakes = 0;
                        let mut backoff = Duration::from_millis(500);
                        while sleep_stop_aware(&stop_worker, backoff) {
                            match init_loopback_device(event_worker.handle()) {
                                Ok((new_c, new_cap, new_ev)) => {
                                    client = new_c;
                                    capture = new_cap;
                                    event_driven = new_ev;
                                    debug!(event_driven, "WASAPI loopback device recovered");
                                    break;
                                }
                                Err(err) => {
                                    debug!(?err, "WASAPI loopback reinit retry failed");
                                    backoff = (backoff * 2).min(Duration::from_secs(2));
                                }
                            }
                        }
                    }
                }

                let _ = client.Stop();
                debug!(event_driven, "WASAPI loopback capture stopped");
            })
            .map_err(|e| MediaError::AudioError(format!("spawn failed: {e}")))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop_flag,
                event,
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
        self.event.signal();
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

unsafe fn open_render_device() -> Result<(IAudioClient, IAudioRenderClient, u32), MediaError> {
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

        Ok((client, render, buffer_frames))
    }
}

/// Low-latency shared-mode WASAPI audio player consuming decoded 48kHz stereo f32 PCM.
pub struct WasapiAudioPlayer {
    device: Option<(IAudioClient, IAudioRenderClient, u32)>,
    last_reinit_attempt: Option<Instant>,
}

unsafe impl Send for WasapiAudioPlayer {}

impl WasapiAudioPlayer {
    pub fn new() -> Result<Self, MediaError> {
        let dev = unsafe { open_render_device()? };
        Ok(Self {
            device: Some(dev),
            last_reinit_attempt: None,
        })
    }

    pub fn write_f32(&mut self, pcm: &[f32]) {
        if self.device.is_none() {
            let can_retry = self
                .last_reinit_attempt
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
            if !can_retry {
                return;
            }
            self.last_reinit_attempt = Some(Instant::now());
            match unsafe { open_render_device() } {
                Ok(dev) => {
                    debug!("WASAPI audio player recovered");
                    self.device = Some(dev);
                }
                Err(err) => {
                    debug!(?err, "WASAPI audio player reinit failed");
                    return;
                }
            }
        }

        let frames = (pcm.len() / AUDIO_CHANNELS as usize) as u32;
        if frames == 0 {
            return;
        }
        let mut failed = false;
        if let Some((client, render, buffer_frames)) = &self.device {
            unsafe {
                let padding = match client.GetCurrentPadding() {
                    Ok(p) => p,
                    Err(err) => {
                        warn!(?err, "WASAPI GetCurrentPadding failed; resetting player");
                        failed = true;
                        0
                    }
                };
                if !failed {
                    let avail = buffer_frames.saturating_sub(padding);
                    let to_write = frames.min(avail);
                    if to_write > 0 {
                        match render.GetBuffer(to_write) {
                            Ok(ptr) => {
                                let count = to_write as usize * AUDIO_CHANNELS as usize;
                                std::ptr::copy_nonoverlapping(
                                    pcm.as_ptr(),
                                    ptr.cast::<f32>(),
                                    count,
                                );
                                if let Err(err) = render.ReleaseBuffer(to_write, 0) {
                                    warn!(?err, "WASAPI ReleaseBuffer failed; resetting player");
                                    failed = true;
                                }
                            }
                            Err(err) => {
                                warn!(?err, "WASAPI GetBuffer failed; resetting player");
                                failed = true;
                            }
                        }
                    }
                }
            }
        }
        if failed
            && let Some((client, _, _)) = self.device.take()
        {
            unsafe {
                let _ = client.Stop();
            }
        }
    }
}

impl Drop for WasapiAudioPlayer {
    fn drop(&mut self) {
        if let Some((client, _, _)) = self.device.take() {
            unsafe {
                let _ = client.Stop();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_detector_and_reusable_opus_decode() {
        assert!(is_silent_pcm(&[0.0, 1e-7, -5e-6]));
        assert!(!is_silent_pcm(&[0.0, 0.01, -0.02]));

        let mut enc = OpusAudioEncoder::new(64_000).unwrap();
        let mut dec = OpusAudioDecoder::new().unwrap();
        let pcm = vec![0.15f32; AUDIO_FRAME_SAMPLES * AUDIO_CHANNELS as usize];
        let pkt = enc.encode_frame(&pcm, 10_000).unwrap();
        let decoded = dec.decode_frame_ref(&pkt.data).unwrap();
        assert_eq!(decoded.len(), AUDIO_FRAME_SAMPLES * AUDIO_CHANNELS as usize);
    }
}
