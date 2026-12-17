use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::Duration,
};

use zerocast_protocol::VideoCodec;
use parking_lot::Mutex;
use tokio::sync::broadcast;
use tracing::{error, info, warn};

use crate::{
    BgraToNv12Converter, CaptureOutcome, DxgiCapturer, EncodedAudioPacket, EncodedVideoFrame,
    MediaError, MfEncoderConfig, MfVideoEncoder, OpusAudioEncoder, WasapiLoopbackCapture,
};

/// Active subscriber handle from [`MediaFanoutBroker`].
///
/// Automatically decrements the monitor's subscriber refcount on drop and shuts down
/// the capture+encode pipeline once the last subscriber leaves.
pub struct MediaSubscription {
    pub monitor_index: u32,
    pub video_rx: broadcast::Receiver<EncodedVideoFrame>,
    pub audio_rx: Option<broadcast::Receiver<EncodedAudioPacket>>,
    broker: Arc<MediaFanoutBroker>,
    audio_enabled: bool,
}

impl Drop for MediaSubscription {
    fn drop(&mut self) {
        self.broker
            .release_subscription(self.monitor_index, self.audio_enabled);
    }
}

struct MonitorPipeline {
    video_tx: broadcast::Sender<EncodedVideoFrame>,
    subscribers: AtomicUsize,
    idr_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    _codec: VideoCodec,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

struct AudioPipeline {
    audio_tx: broadcast::Sender<EncodedAudioPacket>,
    subscribers: AtomicUsize,
    capture: Mutex<Option<WasapiLoopbackCapture>>,
}

/// 1-Encode-to-N-Subscribers Host media fan-out broker.
///
/// Multiple Clients and/or standalone OBS plugins watching the same monitor share
/// a single DXGI capture + D3D11 NV12 conversion + Media Foundation HW MFT encode pipeline.
pub struct MediaFanoutBroker {
    pipelines: Mutex<HashMap<u32, Arc<MonitorPipeline>>>,
    audio_pipeline: Mutex<Option<Arc<AudioPipeline>>>,
    pub active_encoder_starts: AtomicU32,
    test_mode: bool,
}

impl MediaFanoutBroker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            pipelines: Mutex::new(HashMap::new()),
            audio_pipeline: Mutex::new(None),
            active_encoder_starts: AtomicU32::new(0),
            test_mode: false,
        })
    }

    /// Creates a broker wired for deterministic unit tests without DXGI/WASAPI hardware.
    pub fn new_synthetic_for_test() -> Arc<Self> {
        Arc::new(Self {
            pipelines: Mutex::new(HashMap::new()),
            audio_pipeline: Mutex::new(None),
            active_encoder_starts: AtomicU32::new(0),
            test_mode: true,
        })
    }

    /// Subscribes a peer to `monitor_index` (+ optional system audio), starting the pipeline if needed
    /// and forcing an immediate IDR keyframe when joining an already-running stream.
    pub fn subscribe(
        self: &Arc<Self>,
        monitor_index: u32,
        codec: VideoCodec,
        fps: u32,
        bitrate_kbps: u32,
        audio_enabled: bool,
    ) -> Result<MediaSubscription, MediaError> {
        let pipeline = {
            let mut map = self.pipelines.lock();
            if let Some(existing) = map.get(&monitor_index).cloned() {
                existing.subscribers.fetch_add(1, Ordering::SeqCst);
                existing.idr_flag.store(true, Ordering::Release);
                existing
            } else {
                let created = self.spawn_monitor_pipeline(
                    monitor_index,
                    codec,
                    fps.max(15),
                    bitrate_kbps.max(500) * 1_000,
                )?;
                created.subscribers.store(1, Ordering::SeqCst);
                map.insert(monitor_index, created.clone());
                created
            }
        };

        let audio_rx = if audio_enabled {
            Some(self.subscribe_audio()?)
        } else {
            None
        };

        Ok(MediaSubscription {
            monitor_index,
            video_rx: pipeline.video_tx.subscribe(),
            audio_rx,
            broker: self.clone(),
            audio_enabled,
        })
    }

    /// Triggers an immediate keyframe on the pipeline encoding `monitor_index`.
    pub fn request_idr(&self, monitor_index: u32) {
        if let Some(p) = self.pipelines.lock().get(&monitor_index) {
            p.idr_flag.store(true, Ordering::Release);
        }
    }

    /// Returns whether an IDR is currently pending for `monitor_index` (diagnostic / testing).
    pub fn is_idr_pending(&self, monitor_index: u32) -> bool {
        self.pipelines
            .lock()
            .get(&monitor_index)
            .is_some_and(|p| p.idr_flag.load(Ordering::Acquire))
    }

    pub fn subscriber_count(&self, monitor_index: u32) -> usize {
        self.pipelines
            .lock()
            .get(&monitor_index)
            .map_or(0, |p| p.subscribers.load(Ordering::Acquire))
    }

    fn release_subscription(&self, monitor_index: u32, audio_enabled: bool) {
        let remove_pipeline = {
            let mut map = self.pipelines.lock();
            if let Some(p) = map.get(&monitor_index) {
                let prev = p.subscribers.fetch_sub(1, Ordering::SeqCst);
                if prev <= 1 {
                    map.remove(&monitor_index)
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some(p) = remove_pipeline {
            p.stop_flag.store(true, Ordering::Release);
            if let Some(h) = p.handle.lock().take() {
                let _ = h.join();
            }
            info!(monitor_index, "stopped idle monitor encode pipeline");
        }

        if audio_enabled {
            let remove_audio = {
                let mut guard = self.audio_pipeline.lock();
                if let Some(a) = guard.as_ref() {
                    let prev = a.subscribers.fetch_sub(1, Ordering::SeqCst);
                    if prev <= 1 {
                        guard.take()
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(a) = remove_audio
                && let Some(mut cap) = a.capture.lock().take()
            {
                cap.stop();
            }
        }
    }

    fn subscribe_audio(&self) -> Result<broadcast::Receiver<EncodedAudioPacket>, MediaError> {
        let mut guard = self.audio_pipeline.lock();
        if let Some(existing) = guard.as_ref() {
            existing.subscribers.fetch_add(1, Ordering::SeqCst);
            return Ok(existing.audio_tx.subscribe());
        }

        let (audio_tx, _) = broadcast::channel(64);
        let capture = if self.test_mode {
            None
        } else {
            let tx = audio_tx.clone();
            let mut opus = OpusAudioEncoder::new(128_000)?;
            match WasapiLoopbackCapture::spawn(move |pcm, pts_us| {
                if let Ok(pkt) = opus.encode_frame(pcm, pts_us) {
                    let _ = tx.send(pkt);
                }
            }) {
                Ok(cap) => Some(cap),
                Err(err) => {
                    warn!(?err, "WASAPI loopback unavailable; audio disabled for session");
                    None
                }
            }
        };

        let pipeline = Arc::new(AudioPipeline {
            audio_tx,
            subscribers: AtomicUsize::new(1),
            capture: Mutex::new(capture),
        });
        let rx = pipeline.audio_tx.subscribe();
        *guard = Some(pipeline);
        Ok(rx)
    }

    fn spawn_monitor_pipeline(
        &self,
        monitor_index: u32,
        codec: VideoCodec,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<Arc<MonitorPipeline>, MediaError> {
        self.active_encoder_starts.fetch_add(1, Ordering::SeqCst);
        let (video_tx, _) = broadcast::channel(32);
        let idr_flag = Arc::new(AtomicBool::new(true));
        let stop_flag = Arc::new(AtomicBool::new(false));

        if self.test_mode {
            let pipeline = Arc::new(MonitorPipeline {
                video_tx,
                subscribers: AtomicUsize::new(0),
                idr_flag,
                stop_flag,
                _codec: codec,
                handle: Mutex::new(None),
            });
            return Ok(pipeline);
        }

        let tx_worker = video_tx.clone();
        let idr_worker = idr_flag.clone();
        let stop_worker = stop_flag.clone();

        let handle = std::thread::Builder::new()
            .name(format!("zerocast-enc-{monitor_index}"))
            .spawn(move || {
                run_monitor_encode_loop(
                    monitor_index,
                    codec,
                    fps,
                    bitrate_bps,
                    tx_worker,
                    idr_worker,
                    stop_worker,
                );
            })
            .map_err(|e| MediaError::EncoderInit(format!("failed to spawn encoder thread: {e}")))?;

        Ok(Arc::new(MonitorPipeline {
            video_tx,
            subscribers: AtomicUsize::new(0),
            idr_flag,
            stop_flag,
            _codec: codec,
            handle: Mutex::new(Some(handle)),
        }))
    }
}

fn run_monitor_encode_loop(
    monitor_index: u32,
    codec: VideoCodec,
    fps: u32,
    bitrate_bps: u32,
    tx: broadcast::Sender<EncodedVideoFrame>,
    idr_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
) {
    let frame_interval = Duration::from_micros(1_000_000 / fps.max(1) as u64);
    let mut backoff_ms = 150u64;

    while !stop_flag.load(Ordering::Acquire) {
        let (mut capturer, ctx) = match DxgiCapturer::open(monitor_index) {
            Ok(pair) => pair,
            Err(err) => {
                error!(?err, monitor_index, backoff_ms, "DXGI capture open failed; retrying");
                std::thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = (backoff_ms * 2).min(2000);
                continue;
            }
        };

        let w = capturer.width();
        let h = capturer.height();
        let mut converter = match BgraToNv12Converter::new(&ctx, w, h) {
            Ok(c) => c,
            Err(err) => {
                error!(?err, backoff_ms, "BgraToNv12Converter init failed");
                std::thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = (backoff_ms * 2).min(2000);
                continue;
            }
        };
        let mut encoder = match MfVideoEncoder::new(
            &ctx,
            MfEncoderConfig {
                width: w,
                height: h,
                fps,
                bitrate_bps,
                codec,
            },
        ) {
            Ok(e) => e,
            Err(err) => {
                error!(?err, backoff_ms, "MfVideoEncoder init failed");
                std::thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = (backoff_ms * 2).min(2000);
                continue;
            }
        };

        // Always force a clean IDR keyframe whenever capture/encoder initializes or recovers.
        idr_flag.store(true, Ordering::Release);
        info!(monitor_index, w, h, fps, ?codec, "started 1-to-N monitor encode pipeline");

        let mut consecutive_timeouts = 0u32;
        let mut has_sent_frame = false;
        let mut consecutive_encode_errors = 0u32;
        while !stop_flag.load(Ordering::Acquire) {
            let tick_start = std::time::Instant::now();
            match capturer.acquire_frame(16) {
                Ok(CaptureOutcome::Frame { texture, pts_us, .. }) => {
                    backoff_ms = 150;
                    consecutive_timeouts = 0;
                    let force_idr = idr_flag.swap(false, Ordering::AcqRel) || !has_sent_frame;
                    if encode_and_broadcast(
                        &mut converter,
                        &mut encoder,
                        &texture,
                        pts_us,
                        force_idr,
                        &tx,
                        &mut has_sent_frame,
                        &mut consecutive_encode_errors,
                    ) {
                        break;
                    }
                }
                Ok(CaptureOutcome::Timeout) => {
                    consecutive_timeouts = consecutive_timeouts.saturating_add(1);
                    if (idr_flag.load(Ordering::Acquire) || !has_sent_frame)
                        && let Some((tex, _, _, pts_us)) = capturer.last_frame()
                    {
                        idr_flag.store(false, Ordering::Release);
                        if encode_and_broadcast(
                            &mut converter,
                            &mut encoder,
                            &tex,
                            pts_us,
                            true,
                            &tx,
                            &mut has_sent_frame,
                            &mut consecutive_encode_errors,
                        ) {
                            break;
                        }
                    }
                    if consecutive_timeouts >= 30 {
                        consecutive_timeouts = 0;
                        if capturer.dimensions_changed(monitor_index) {
                            warn!(monitor_index, "display resolution changed; reopening capture pipeline");
                            break;
                        }
                    }
                }
                Ok(CaptureOutcome::AccessLost) => {
                    warn!(monitor_index, "DXGI_ERROR_ACCESS_LOST / device reset; reopening capture");
                    break;
                }
                Err(err) => {
                    warn!(?err, monitor_index, "DXGI capture error; reopening");
                    break;
                }
            }

            let elapsed = tick_start.elapsed();
            if elapsed < frame_interval {
                std::thread::sleep(frame_interval - elapsed);
            }
        }

        // Explicitly drop capture + converter + encoder before reopening on new mode/adapter.
        drop(encoder);
        drop(converter);
        drop(capturer);
        idr_flag.store(true, Ordering::Release);
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_and_broadcast(
    converter: &mut BgraToNv12Converter,
    encoder: &mut MfVideoEncoder,
    texture: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    pts_us: u64,
    force_idr: bool,
    tx: &broadcast::Sender<EncodedVideoFrame>,
    has_sent_frame: &mut bool,
    consecutive_encode_errors: &mut u32,
) -> bool {
    match converter.convert(texture) {
        Ok(nv12_tex) => match encoder.encode_nv12(nv12_tex, pts_us, force_idr) {
            Ok(Some(encoded)) => {
                *consecutive_encode_errors = 0;
                *has_sent_frame = true;
                let _ = tx.send(encoded);
            }
            Ok(None) => {
                *consecutive_encode_errors = 0;
            }
            Err(err) => {
                *consecutive_encode_errors += 1;
                warn!(?err, count = *consecutive_encode_errors, "MF encode error");
            }
        },
        Err(err) => {
            *consecutive_encode_errors += 1;
            warn!(?err, count = *consecutive_encode_errors, "BGRA->NV12 conversion error");
        }
    }
    if *consecutive_encode_errors >= 5 {
        warn!("consecutive encode errors reached threshold; recreating capture + encoder");
        return true;
    }
    false
}
