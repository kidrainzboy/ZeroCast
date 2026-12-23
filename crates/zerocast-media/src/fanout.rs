use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::Duration,
};

use zerocast_protocol::VideoCodec;
use parking_lot::{Condvar, Mutex};
use tokio::sync::broadcast;
use tracing::{error, info, warn};

use crate::{
    BgraToNv12Converter, CaptureOutcome, D3D11Context, DxgiCapturer, EncodedAudioPacket,
    EncodedVideoFrame, EncoderMode, GdiDesktopCapturer, MediaError, MfEncoderConfig, MfVideoEncoder,
    OpusAudioEncoder, WasapiLoopbackCapture, convert_bgra_to_nv12_cpu, ensure_com_mta,
};

/// Active subscriber handle from [`MediaFanoutBroker`].
///
/// Automatically decrements the monitor's subscriber refcount on drop and shuts down
/// the capture+encode pipeline once the last subscriber leaves.
pub struct MediaSubscription {
    pub monitor_index: u32,
    pub codec: VideoCodec,
    pub video_rx: broadcast::Receiver<EncodedVideoFrame>,
    pub audio_rx: Option<broadcast::Receiver<EncodedAudioPacket>>,
    broker: Arc<MediaFanoutBroker>,
    audio_enabled: bool,
}

impl Drop for MediaSubscription {
    fn drop(&mut self) {
        self.broker
            .release_subscription(self.monitor_index, self.codec, self.audio_enabled);
    }
}

struct StopSignal {
    flag: AtomicBool,
    lock: Mutex<()>,
    cvar: Condvar,
}

impl StopSignal {
    fn new() -> Self {
        Self {
            flag: AtomicBool::new(false),
            lock: Mutex::new(()),
            cvar: Condvar::new(),
        }
    }

    fn is_stopped(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    fn signal(&self) {
        self.flag.store(true, Ordering::Release);
        let _g = self.lock.lock();
        self.cvar.notify_all();
    }

    fn wait_timeout(&self, dur: Duration) -> bool {
        if self.is_stopped() {
            return true;
        }
        let mut g = self.lock.lock();
        if !self.is_stopped() {
            let _ = self.cvar.wait_for(&mut g, dur);
        }
        self.is_stopped()
    }
}

struct MonitorPipeline {
    video_tx: broadcast::Sender<EncodedVideoFrame>,
    subscribers: AtomicUsize,
    idr_flag: Arc<AtomicBool>,
    stop_signal: Arc<StopSignal>,
    _codec: VideoCodec,
    done_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

struct AudioPipeline {
    audio_tx: broadcast::Sender<EncodedAudioPacket>,
    subscribers: AtomicUsize,
    capture: Mutex<Option<WasapiLoopbackCapture>>,
}

/// 1-Encode-to-N-Subscribers Server media fan-out broker.
///
/// Multiple Clients and/or standalone OBS plugins watching the same monitor share
/// a single DXGI capture + D3D11 NV12 conversion + Media Foundation HW MFT encode pipeline.
pub struct MediaFanoutBroker {
    pipelines: Mutex<HashMap<(u32, VideoCodec), Arc<MonitorPipeline>>>,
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
        let key = (monitor_index, codec);
        let pipeline = {
            let mut map = self.pipelines.lock();
            if let Some(existing) = map.get(&key).cloned() {
                existing.subscribers.fetch_add(1, Ordering::SeqCst);
                existing.idr_flag.store(true, Ordering::Release);
                existing
            } else {
                let created = self.spawn_monitor_pipeline(
                    monitor_index,
                    codec,
                    fps.max(15),
                    bitrate_kbps.clamp(500, 200_000) * 1_000,
                )?;
                created.subscribers.store(1, Ordering::SeqCst);
                map.insert(key, created.clone());
                created
            }
        };

        let audio_rx = if audio_enabled {
            match self.subscribe_audio() {
                Ok(rx) => Some(rx),
                Err(err) => {
                    warn!(?err, "audio subscription failed; continuing with video-only stream");
                    None
                }
            }
        } else {
            None
        };
        let audio_subscribed = audio_rx.is_some();

        Ok(MediaSubscription {
            monitor_index,
            codec,
            video_rx: pipeline.video_tx.subscribe(),
            audio_rx,
            broker: self.clone(),
            audio_enabled: audio_subscribed,
        })
    }

    /// Triggers an immediate keyframe on all pipelines encoding `monitor_index`.
    pub fn request_idr(&self, monitor_index: u32) {
        for (&(mon, _), p) in self.pipelines.lock().iter() {
            if mon == monitor_index {
                p.idr_flag.store(true, Ordering::Release);
            }
        }
    }

    /// Returns whether an IDR is currently pending for `monitor_index` (diagnostic / testing).
    pub fn is_idr_pending(&self, monitor_index: u32) -> bool {
        self.pipelines
            .lock()
            .iter()
            .any(|(&(mon, _), p)| mon == monitor_index && p.idr_flag.load(Ordering::Acquire))
    }

    /// Atomically clears and returns whether an IDR was pending for `monitor_index` (testing).
    pub fn take_idr_pending(&self, monitor_index: u32) -> bool {
        self.pipelines
            .lock()
            .iter()
            .filter(|&(&(mon, _), _)| mon == monitor_index)
            .fold(false, |acc, (_, p)| p.idr_flag.swap(false, Ordering::AcqRel) || acc)
    }

    pub fn subscriber_count(&self, monitor_index: u32) -> usize {
        self.pipelines
            .lock()
            .iter()
            .filter(|&(&(mon, _), _)| mon == monitor_index)
            .map(|(_, p)| p.subscribers.load(Ordering::Acquire))
            .sum()
    }

    fn release_subscription(&self, monitor_index: u32, codec: VideoCodec, audio_enabled: bool) {
        let key = (monitor_index, codec);
        let remove_pipeline = {
            let mut map = self.pipelines.lock();
            if let Some(p) = map.get(&key) {
                let prev = p.subscribers.fetch_sub(1, Ordering::SeqCst);
                if prev <= 1 {
                    map.remove(&key)
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some(p) = remove_pipeline {
            p.stop_signal.signal();
            if let Some(rx) = p.done_rx.lock().take() {
                let _ = rx.recv_timeout(Duration::from_millis(250));
            }
            if let Some(h) = p.handle.lock().take()
                && h.is_finished()
            {
                let _ = h.join();
            }
            info!(monitor_index, ?codec, "stopped idle monitor encode pipeline");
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
            let cap = WasapiLoopbackCapture::spawn(move |pcm, pts_us| {
                if let Ok(pkt) = opus.encode_frame(pcm, pts_us) {
                    let _ = tx.send(pkt);
                }
            })?;
            Some(cap)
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
        let (video_tx, _) = broadcast::channel(8);
        let idr_flag = Arc::new(AtomicBool::new(true));
        let stop_signal = Arc::new(StopSignal::new());

        if self.test_mode {
            let pipeline = Arc::new(MonitorPipeline {
                video_tx,
                subscribers: AtomicUsize::new(0),
                idr_flag,
                stop_signal,
                _codec: codec,
                done_rx: Mutex::new(None),
                handle: Mutex::new(None),
            });
            return Ok(pipeline);
        }

        let tx_worker = video_tx.clone();
        let idr_worker = idr_flag.clone();
        let stop_worker = stop_signal.clone();
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(1);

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
                let _ = done_tx.send(());
            })
            .map_err(|e| MediaError::EncoderInit(format!("failed to spawn encoder thread: {e}")))?;

        Ok(Arc::new(MonitorPipeline {
            video_tx,
            subscribers: AtomicUsize::new(0),
            idr_flag,
            stop_signal,
            _codec: codec,
            done_rx: Mutex::new(Some(done_rx)),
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
    stop_signal: Arc<StopSignal>,
) {
    ensure_com_mta();
    const ENCODER_MODES: [EncoderMode; 3] = [
        EncoderMode::HardwareZeroCopy,
        EncoderMode::HardwareCpuStaged,
        EncoderMode::Software,
    ];
    let frame_interval = Duration::from_micros(1_000_000 / fps.max(1) as u64);
    let mut backoff_ms = 150u64;
    let mut encoder_mode_idx = 0usize;
    let mut dxgi_fail_count = 0u32;

    while !stop_signal.is_stopped() {
        if dxgi_fail_count >= 2 {
            let gdi_mode = ENCODER_MODES[encoder_mode_idx.min(2)];
            let (escalate, dxgi_ok) = run_gdi_fallback_loop(
                monitor_index,
                codec,
                fps,
                bitrate_bps,
                gdi_mode,
                &tx,
                &idr_flag,
                &stop_signal,
            );
            if escalate {
                encoder_mode_idx = (encoder_mode_idx + 1).min(2);
            }
            if dxgi_ok {
                dxgi_fail_count = 0;
            } else if stop_signal.wait_timeout(Duration::from_millis(250)) {
                break;
            }
            continue;
        }

        let (mut capturer, ctx) = match DxgiCapturer::open(monitor_index) {
            Ok(pair) => {
                dxgi_fail_count = 0;
                pair
            }
            Err(err) => {
                dxgi_fail_count = dxgi_fail_count.saturating_add(1);
                error!(
                    ?err,
                    monitor_index,
                    backoff_ms,
                    dxgi_fail_count,
                    "DXGI capture open failed; retrying"
                );
                if stop_signal.wait_timeout(Duration::from_millis(backoff_ms)) {
                    break;
                }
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
                if stop_signal.wait_timeout(Duration::from_millis(backoff_ms)) {
                    break;
                }
                backoff_ms = (backoff_ms * 2).min(2000);
                continue;
            }
        };
        let enc_mode = ENCODER_MODES[encoder_mode_idx.min(2)];
        let mut encoder = match MfVideoEncoder::new_with_mode(
            &ctx,
            MfEncoderConfig {
                width: w,
                height: h,
                fps,
                bitrate_bps,
                codec,
            },
            enc_mode,
        ) {
            Ok(e) => e,
            Err(err) => {
                warn!(?err, ?enc_mode, "MfVideoEncoder init failed; trying next mode");
                if encoder_mode_idx < 2 {
                    encoder_mode_idx += 1;
                } else {
                    if stop_signal.wait_timeout(Duration::from_millis(backoff_ms)) {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(2000);
                }
                continue;
            }
        };

        // Always force a clean IDR keyframe whenever capture/encoder initializes or recovers.
        idr_flag.store(true, Ordering::Release);
        info!(
            monitor_index,
            w,
            h,
            fps,
            ?codec,
            ?enc_mode,
            "started 1-to-N monitor encode pipeline"
        );

        let mut consecutive_timeouts = 0u32;
        let mut has_sent_frame = false;
        let mut pending_idr_output = true;
        let mut idr_flush_ticks = 0u32;
        let mut consecutive_convert_errors = 0u32;
        let mut consecutive_encode_errors = 0u32;
        let mut frames_fed_without_output = 0u32;
        let mut logged_first_encoded = false;
        let mut gdi_kick_capturer: Option<GdiDesktopCapturer> = None;
        while !stop_signal.is_stopped() {
            let tick_start = std::time::Instant::now();
            let idle_ready = consecutive_timeouts >= 4
                && has_sent_frame
                && !pending_idr_output
                && !idr_flag.load(Ordering::Acquire);
            let acquire_timeout_ms = if idle_ready { 120 } else { 16 };
            match capturer.acquire_frame(acquire_timeout_ms) {
                Ok(CaptureOutcome::Frame {
                    texture,
                    width: fw,
                    height: fh,
                    pts_us,
                }) => {
                    if (fw & !1).max(2) != converter.width() || (fh & !1).max(2) != converter.height() {
                        warn!(fw, fh, "DXGI frame size changed; reopening pipeline");
                        break;
                    }
                    backoff_ms = 150;
                    consecutive_timeouts = 0;
                    let force_idr = idr_flag.swap(false, Ordering::AcqRel) || !has_sent_frame;
                    if force_idr {
                        pending_idr_output = true;
                        idr_flush_ticks = 0;
                    }
                    if encode_and_broadcast(
                        monitor_index,
                        enc_mode,
                        &mut converter,
                        &mut encoder,
                        &texture,
                        pts_us,
                        force_idr,
                        &tx,
                        &mut has_sent_frame,
                        &mut pending_idr_output,
                        &mut logged_first_encoded,
                        &mut consecutive_convert_errors,
                        &mut consecutive_encode_errors,
                        &mut frames_fed_without_output,
                    ) {
                        if consecutive_convert_errors >= 3 {
                            dxgi_fail_count = dxgi_fail_count.saturating_add(2);
                        } else {
                            encoder_mode_idx = (encoder_mode_idx + 1).min(2);
                        }
                        break;
                    }
                    if has_sent_frame && gdi_kick_capturer.is_some() {
                        gdi_kick_capturer = None;
                    }
                }
                Ok(CaptureOutcome::Timeout) => {
                    consecutive_timeouts = consecutive_timeouts.saturating_add(1);
                    if idr_flag.load(Ordering::Acquire) || !has_sent_frame || pending_idr_output {
                        if idr_flag.load(Ordering::Acquire) {
                            pending_idr_output = true;
                        }
                        let mut kick_tex = capturer.last_frame();
                        if kick_tex.is_none() && consecutive_timeouts >= 5 && !has_sent_frame {
                            if gdi_kick_capturer.is_none() {
                                gdi_kick_capturer =
                                    GdiDesktopCapturer::open(ctx.clone(), monitor_index).ok();
                            }
                            if let Some(gdi) = gdi_kick_capturer.as_mut()
                                && let Ok((tex, gw, gh, pts_us)) = gdi.capture_frame()
                                && (gw & !1).max(2) == converter.width()
                                && (gh & !1).max(2) == converter.height()
                            {
                                kick_tex = Some((tex, gw, gh, pts_us));
                            }
                        }
                        if let Some((tex, _, _, pts_us)) = kick_tex {
                            let force_idr = idr_flag.swap(false, Ordering::AcqRel)
                                || (pending_idr_output && idr_flush_ticks.is_multiple_of(15));
                            idr_flush_ticks = idr_flush_ticks.wrapping_add(1);
                            if encode_and_broadcast(
                                monitor_index,
                                enc_mode,
                                &mut converter,
                                &mut encoder,
                                &tex,
                                pts_us,
                                force_idr,
                                &tx,
                                &mut has_sent_frame,
                                &mut pending_idr_output,
                                &mut logged_first_encoded,
                                &mut consecutive_convert_errors,
                                &mut consecutive_encode_errors,
                                &mut frames_fed_without_output,
                            ) {
                                if consecutive_convert_errors >= 3 {
                                    dxgi_fail_count = dxgi_fail_count.saturating_add(2);
                                } else {
                                    encoder_mode_idx = (encoder_mode_idx + 1).min(2);
                                }
                                break;
                            }
                            if has_sent_frame && gdi_kick_capturer.is_some() {
                                gdi_kick_capturer = None;
                            }
                        }
                    }
                    if consecutive_timeouts >= 10 {
                        consecutive_timeouts = 4;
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
            if elapsed < frame_interval && stop_signal.wait_timeout(frame_interval - elapsed) {
                break;
            }
        }

        // Explicitly drop capture + converter + encoder before reopening on new mode/adapter.
        drop(gdi_kick_capturer);
        drop(encoder);
        drop(converter);
        drop(capturer);
        idr_flag.store(true, Ordering::Release);
    }
}

/// Runs GDI BitBlt capture+encode fallback when DXGI Desktop Duplication cannot open.
/// Returns `(escalate_encoder_mode, dxgi_recovered)`.
#[allow(clippy::too_many_arguments)]
fn run_gdi_fallback_loop(
    monitor_index: u32,
    codec: VideoCodec,
    fps: u32,
    bitrate_bps: u32,
    enc_mode: EncoderMode,
    tx: &broadcast::Sender<EncodedVideoFrame>,
    idr_flag: &Arc<AtomicBool>,
    stop_signal: &Arc<StopSignal>,
) -> (bool, bool) {
    let Ok(ctx) = D3D11Context::default_hardware() else {
        return run_pure_cpu_gdi_loop(
            monitor_index,
            codec,
            fps,
            bitrate_bps,
            tx,
            idr_flag,
            stop_signal,
        );
    };
    let mut gdi = match GdiDesktopCapturer::open(ctx.clone(), monitor_index) {
        Ok(g) => g,
        Err(err) => {
            warn!(?err, monitor_index, "GDI fallback open failed");
            return (false, false);
        }
    };
    let w = gdi.width();
    let h = gdi.height();
    let Ok(mut converter) = BgraToNv12Converter::new(&ctx, w, h) else {
        drop(gdi);
        return run_pure_cpu_gdi_loop(
            monitor_index,
            codec,
            fps,
            bitrate_bps,
            tx,
            idr_flag,
            stop_signal,
        );
    };
    let gdi_fps = fps.clamp(15, 30);
    let mut encoder = match MfVideoEncoder::new_with_mode(
        &ctx,
        MfEncoderConfig {
            width: w,
            height: h,
            fps: gdi_fps,
            bitrate_bps,
            codec,
        },
        enc_mode,
    ) {
        Ok(e) => e,
        Err(err) => {
            if enc_mode == EncoderMode::Software {
                warn!(?err, monitor_index, "D3D GDI software encoder failed; trying pure CPU GDI");
                drop(converter);
                drop(gdi);
                return run_pure_cpu_gdi_loop(
                    monitor_index,
                    codec,
                    fps,
                    bitrate_bps,
                    tx,
                    idr_flag,
                    stop_signal,
                );
            }
            return (true, false);
        }
    };

    warn!(
        monitor_index,
        w,
        h,
        gdi_fps,
        ?codec,
        ?enc_mode,
        "running GDI BitBlt fallback encode pipeline"
    );
    let frame_interval = Duration::from_micros(1_000_000 / gdi_fps as u64);
    let mut has_sent_frame = false;
    let mut pending_idr_output = true;
    let mut consecutive_convert_errors = 0u32;
    let mut consecutive_encode_errors = 0u32;
    let mut frames_fed_without_output = 0u32;
    let mut logged_first_encoded = false;
    let mut ticks = 0u32;

    while !stop_signal.is_stopped() {
        let tick_start = std::time::Instant::now();
        ticks = ticks.wrapping_add(1);
        if ticks.is_multiple_of(150) && DxgiCapturer::open(monitor_index).is_ok() {
            info!(monitor_index, "DXGI Desktop Duplication available again; switching back");
            return (false, true);
        }

        match gdi.capture_frame() {
            Ok((tex, gw, gh, pts_us)) => {
                if gw != w || gh != h {
                    return (false, false);
                }
                let force_idr = idr_flag.swap(false, Ordering::AcqRel) || !has_sent_frame;
                if force_idr {
                    pending_idr_output = true;
                }
                if encode_and_broadcast(
                    monitor_index,
                    enc_mode,
                    &mut converter,
                    &mut encoder,
                    &tex,
                    pts_us,
                    force_idr,
                    tx,
                    &mut has_sent_frame,
                    &mut pending_idr_output,
                    &mut logged_first_encoded,
                    &mut consecutive_convert_errors,
                    &mut consecutive_encode_errors,
                    &mut frames_fed_without_output,
                ) {
                    if consecutive_convert_errors >= 3 {
                        drop(encoder);
                        drop(converter);
                        drop(gdi);
                        return run_pure_cpu_gdi_loop(
                            monitor_index,
                            codec,
                            fps,
                            bitrate_bps,
                            tx,
                            idr_flag,
                            stop_signal,
                        );
                    }
                    return (true, false);
                }
            }
            Err(err) => {
                warn!(?err, monitor_index, "GDI BitBlt capture error");
                return (false, false);
            }
        }

        let elapsed = tick_start.elapsed();
        if elapsed < frame_interval && stop_signal.wait_timeout(frame_interval - elapsed) {
            break;
        }
    }
    (false, false)
}

fn run_pure_cpu_gdi_loop(
    monitor_index: u32,
    codec: VideoCodec,
    fps: u32,
    bitrate_bps: u32,
    tx: &broadcast::Sender<EncodedVideoFrame>,
    idr_flag: &Arc<AtomicBool>,
    stop_signal: &Arc<StopSignal>,
) -> (bool, bool) {
    let mut gdi = match GdiDesktopCapturer::open_cpu_only(monitor_index) {
        Ok(g) => g,
        Err(err) => {
            warn!(?err, monitor_index, "pure-CPU GDI capture open failed");
            return (false, false);
        }
    };
    let w = gdi.width();
    let h = gdi.height();
    let cpu_fps = fps.clamp(15, 30);
    let mut encoder = match MfVideoEncoder::new_software_cpu_only(MfEncoderConfig {
        width: w,
        height: h,
        fps: cpu_fps,
        bitrate_bps,
        codec,
    }) {
        Ok(e) => e,
        Err(err) => {
            warn!(?err, monitor_index, "pure-CPU software encoder init failed");
            return (false, false);
        }
    };

    warn!(
        monitor_index,
        w,
        h,
        cpu_fps,
        ?codec,
        "running pure-CPU GDI + SW MFT encode pipeline"
    );
    let frame_interval = Duration::from_micros(1_000_000 / cpu_fps as u64);
    let mut has_sent_frame = false;
    let mut consecutive_encode_errors = 0u32;
    let mut frames_fed_without_output = 0u32;
    let mut logged_first_encoded = false;
    let mut ticks = 0u32;

    while !stop_signal.is_stopped() {
        let tick_start = std::time::Instant::now();
        ticks = ticks.wrapping_add(1);
        if ticks.is_multiple_of(150) && DxgiCapturer::open(monitor_index).is_ok() {
            info!(monitor_index, "DXGI Desktop Duplication available again; switching back");
            return (false, true);
        }

        match gdi.capture_bgra_cpu() {
            Ok((bgra, gw, gh, pts_us)) => {
                if gw != w || gh != h {
                    return (false, false);
                }
                let nv12_cpu = convert_bgra_to_nv12_cpu(bgra, gw, gh, pts_us);
                let force_idr = idr_flag.swap(false, Ordering::AcqRel) || !has_sent_frame;
                match encoder.encode_cpu_nv12(&nv12_cpu, force_idr) {
                    Ok(Some(encoded)) => {
                        consecutive_encode_errors = 0;
                        frames_fed_without_output = 0;
                        has_sent_frame = true;
                        if !logged_first_encoded {
                            logged_first_encoded = true;
                            info!(
                                monitor_index,
                                frame_id = encoded.frame_id,
                                bytes = encoded.data.len(),
                                is_keyframe = encoded.is_keyframe,
                                mode = "PureCpuSoftware",
                                "encoded first video frame on server"
                            );
                        }
                        let _ = tx.send(encoded);
                    }
                    Ok(None) => {
                        consecutive_encode_errors = 0;
                        frames_fed_without_output += 1;
                    }
                    Err(err) => {
                        consecutive_encode_errors += 1;
                        frames_fed_without_output += 1;
                        warn!(?err, count = consecutive_encode_errors, "pure-CPU MF encode error");
                    }
                }
                if consecutive_encode_errors >= 5 || frames_fed_without_output >= 25 {
                    warn!(
                        consecutive_encode_errors,
                        frames_fed_without_output,
                        "pure-CPU encoder error/stall threshold reached; restarting"
                    );
                    return (false, false);
                }
            }
            Err(err) => {
                warn!(?err, monitor_index, "pure-CPU GDI capture error");
                return (false, false);
            }
        }

        let elapsed = tick_start.elapsed();
        if elapsed < frame_interval && stop_signal.wait_timeout(frame_interval - elapsed) {
            break;
        }
    }
    (false, false)
}

#[allow(clippy::too_many_arguments)]
fn encode_and_broadcast(
    monitor_index: u32,
    enc_mode: EncoderMode,
    converter: &mut BgraToNv12Converter,
    encoder: &mut MfVideoEncoder,
    texture: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    pts_us: u64,
    force_idr: bool,
    tx: &broadcast::Sender<EncodedVideoFrame>,
    has_sent_frame: &mut bool,
    pending_idr_output: &mut bool,
    logged_first_encoded: &mut bool,
    consecutive_convert_errors: &mut u32,
    consecutive_encode_errors: &mut u32,
    frames_fed_without_output: &mut u32,
) -> bool {
    match converter.convert(texture) {
        Ok(nv12_tex) => {
            *consecutive_convert_errors = 0;
            match encoder.encode_nv12(nv12_tex, pts_us, force_idr) {
                Ok(Some(encoded)) => {
                    *consecutive_encode_errors = 0;
                    *frames_fed_without_output = 0;
                    *has_sent_frame = true;
                    if encoded.is_keyframe {
                        *pending_idr_output = false;
                    }
                    if !*logged_first_encoded {
                        *logged_first_encoded = true;
                        info!(
                            monitor_index,
                            frame_id = encoded.frame_id,
                            bytes = encoded.data.len(),
                            is_keyframe = encoded.is_keyframe,
                            ?enc_mode,
                            "encoded first video frame on server"
                        );
                    }
                    let _ = tx.send(encoded);
                }
                Ok(None) => {
                    *consecutive_encode_errors = 0;
                    *frames_fed_without_output += 1;
                }
                Err(err) => {
                    *consecutive_encode_errors += 1;
                    *frames_fed_without_output += 1;
                    warn!(?err, count = *consecutive_encode_errors, "MF encode error");
                }
            }
        }
        Err(err) => {
            *consecutive_convert_errors += 1;
            *frames_fed_without_output += 1;
            warn!(?err, count = *consecutive_convert_errors, "BGRA->NV12 conversion error");
        }
    }
    if *consecutive_convert_errors >= 3
        || *consecutive_encode_errors >= 5
        || *frames_fed_without_output >= 25
    {
        warn!(
            consecutive_convert_errors = *consecutive_convert_errors,
            consecutive_encode_errors = *consecutive_encode_errors,
            frames_fed_without_output = *frames_fed_without_output,
            "encoder error/stall threshold reached; recreating capture + encoder"
        );
        return true;
    }
    false
}
