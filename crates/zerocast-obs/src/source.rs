use std::{
    ffi::{CStr, CString, c_void},
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use zerocast_media::{
    D3D11Context, EncodedVideoFrame, MfVideoDecoder, Nv12StagingReader, OpusAudioDecoder,
    SharedGpuTexture,
};
use zerocast_net::{
    MdnsBrowser, QuicClient, ServerIdentity, TofuStore, UdpSessionState, UdpTransport,
    send_control_frame,
};
use zerocast_protocol::{
    AudioOpusHeader, ClientRole, ControlMessage, DEFAULT_QUIC_PORT, FeedbackPayload, StreamConfig,
    UdpPacketType, VideoChunkHeader, VideoCodec, VideoReassembler,
};
use parking_lot::{Mutex, RwLock};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::ffi::{
    AUDIO_FORMAT_FLOAT_PLANAR, OBS_COMBO_FORMAT_INT, OBS_COMBO_FORMAT_STRING,
    OBS_COMBO_TYPE_EDITABLE, OBS_COMBO_TYPE_LIST, OBS_ICON_TYPE_DESKTOP_CAPTURE, OBS_LOG_ERROR,
    OBS_LOG_INFO, OBS_LOG_WARNING, OBS_SOURCE_ASYNC_VIDEO, OBS_SOURCE_AUDIO,
    OBS_SOURCE_TYPE_INPUT, OBS_TEXT_PASSWORD, ObsApi, ObsData, ObsProperties, ObsSource,
    ObsSourceAudio, ObsSourceFrame, ObsSourceInfo, SPEAKERS_STEREO, VIDEO_CS_709,
    VIDEO_FORMAT_NV12, VIDEO_RANGE_PARTIAL, format_panic_payload, get_obs_api, obs_blog,
    read_obs_string,
};

const KEY_SERVER: &CStr = c"server_addr";
const KEY_PASSWORD: &CStr = c"password";
const KEY_MONITOR: &CStr = c"monitor_index";
const KEY_CODEC: &CStr = c"codec";
const KEY_FEC: &CStr = c"fec_preset";
const KEY_AUDIO: &CStr = c"audio_enabled";
const KEY_BITRATE: &CStr = c"bitrate_kbps";
const KEY_FPS: &CStr = c"target_fps";
const KEY_ZERO_COPY: &CStr = c"zero_copy_gpu";

static SHARED_BROWSER: RwLock<Option<MdnsBrowser>> = RwLock::new(None);

pub fn start_shared_mdns() {
    let mut guard = SHARED_BROWSER.write();
    if guard.is_none() {
        match MdnsBrowser::start() {
            Ok(browser) => {
                *guard = Some(browser);
            }
            Err(err) => {
                obs_blog(
                    OBS_LOG_WARNING,
                    &format!("mDNS discovery unavailable (manual ip:port still works): {err}"),
                );
            }
        }
    }
}

pub fn stop_shared_mdns() {
    if let Some(browser) = SHARED_BROWSER.write().take() {
        browser.shutdown();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObsSourceConfig {
    pub server_addr: String,
    pub password: String,
    pub monitor_index: u32,
    pub codec: VideoCodec,
    pub fec_parity: u8,
    pub audio_enabled: bool,
    pub bitrate_kbps: u32,
    pub fps: u32,
    pub zero_copy_gpu: bool,
}

impl Default for ObsSourceConfig {
    fn default() -> Self {
        Self {
            server_addr: format!("127.0.0.1:{DEFAULT_QUIC_PORT}"),
            password: "zerocast".to_string(),
            monitor_index: 0,
            codec: VideoCodec::H264,
            fec_parity: 1,
            audio_enabled: true,
            bitrate_kbps: 25_000,
            fps: 60,
            zero_copy_gpu: false,
        }
    }
}

impl ObsSourceConfig {
    unsafe fn from_obs_data(api: &ObsApi, settings: *mut ObsData) -> Self {
        if settings.is_null() {
            return Self::default();
        }
        unsafe {
            let server_raw = read_obs_string(api, settings, KEY_SERVER);
            let server_addr = if server_raw.trim().is_empty() {
                format!("127.0.0.1:{DEFAULT_QUIC_PORT}")
            } else {
                extract_server_addr(&server_raw)
            };
            let password = read_obs_string(api, settings, KEY_PASSWORD);
            let monitor_index = (api.obs_data_get_int)(settings, KEY_MONITOR.as_ptr()).max(0) as u32;
            let codec_val = (api.obs_data_get_int)(settings, KEY_CODEC.as_ptr());
            let codec = if codec_val == 1 {
                VideoCodec::Hevc
            } else {
                VideoCodec::H264
            };
            let fec_parity = (api.obs_data_get_int)(settings, KEY_FEC.as_ptr()).clamp(0, 2) as u8;
            let audio_enabled = (api.obs_data_get_bool)(settings, KEY_AUDIO.as_ptr());
            let bitrate_kbps =
                ((api.obs_data_get_int)(settings, KEY_BITRATE.as_ptr())).clamp(1_000, 150_000) as u32;
            let fps = ((api.obs_data_get_int)(settings, KEY_FPS.as_ptr())).clamp(15, 240) as u32;
            let zero_copy_gpu = (api.obs_data_get_bool)(settings, KEY_ZERO_COPY.as_ptr());

            Self {
                server_addr,
                password,
                monitor_index,
                codec,
                fec_parity,
                audio_enabled,
                bitrate_kbps,
                fps,
                zero_copy_gpu,
            }
        }
    }
}

fn extract_server_addr(raw: &str) -> String {
    // Editable combo items can either be raw "192.168.1.10:27800" or "PC-NAME (192.168.1.10:27800)".
    let trimmed = raw.trim();
    if let (Some(open), Some(close)) = (trimmed.rfind('('), trimmed.rfind(')'))
        && close > open + 1
    {
        return trimmed[open + 1..close].trim().to_string();
    }
    trimmed.to_string()
}

/// Per-source OBS instance state (non-blocking create/update/destroy).
pub struct ZeroCastObsSource {
    source_ptr: Arc<Mutex<usize>>,
    config: Arc<RwLock<ObsSourceConfig>>,
    cancel: CancellationToken,
    reload_notify: Arc<Notify>,
    dims: Arc<(AtomicU32, AtomicU32)>,
    done_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    worker_thread: Option<std::thread::JoinHandle<()>>,
}

impl ZeroCastObsSource {
    fn spawn(source: *mut ObsSource, initial_cfg: ObsSourceConfig) -> Box<Self> {
        let source_ptr = Arc::new(Mutex::new(source as usize));
        let config = Arc::new(RwLock::new(initial_cfg));
        let cancel = CancellationToken::new();
        let reload_notify = Arc::new(Notify::new());
        let dims = Arc::new((AtomicU32::new(1920), AtomicU32::new(1080)));
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(1);

        let ptr_bg = source_ptr.clone();
        let cfg_bg = config.clone();
        let cancel_bg = cancel.clone();
        let reload_bg = reload_notify.clone();
        let dims_bg = dims.clone();

        let worker = match std::thread::Builder::new()
            .name("zerocast-obs-source".into())
            .spawn(move || {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => {
                        rt.block_on(run_obs_receiver_loop(
                            ptr_bg,
                            cfg_bg,
                            cancel_bg,
                            reload_bg,
                            dims_bg,
                        ));
                    }
                    Err(err) => {
                        obs_blog(
                            OBS_LOG_ERROR,
                            &format!("failed to create Tokio runtime in OBS source worker: {err}"),
                        );
                    }
                }
                let _ = done_tx.send(());
            }) {
            Ok(handle) => Some(handle),
            Err(err) => {
                obs_blog(
                    OBS_LOG_ERROR,
                    &format!("failed to spawn OBS source worker thread: {err}"),
                );
                None
            }
        };

        Box::new(Self {
            source_ptr,
            config,
            cancel,
            reload_notify,
            dims,
            done_rx: Mutex::new(Some(done_rx)),
            worker_thread: worker,
        })
    }
}

async fn run_obs_receiver_loop(
    source_ptr: Arc<Mutex<usize>>,
    config: Arc<RwLock<ObsSourceConfig>>,
    cancel: CancellationToken,
    reload_notify: Arc<Notify>,
    dims: Arc<(AtomicU32, AtomicU32)>,
) {
    let mut last_err: Option<String> = None;
    let mut same_err_count: u32 = 0;

    while !cancel.is_cancelled() {
        let cfg = config.read().clone();
        let addr_res = resolve_server_addr(&cfg.server_addr);
        match addr_res {
            Ok(addr) => {
                match stream_single_session(&source_ptr, addr, &cfg, &cancel, &reload_notify, &dims)
                    .await
                {
                    Ok(()) => {
                        last_err = None;
                        same_err_count = 0;
                    }
                    Err(err) => {
                        let is_new = last_err.as_deref() != Some(err.as_str());
                        if is_new {
                            last_err = Some(err.clone());
                            same_err_count = 1;
                            obs_blog(
                                OBS_LOG_WARNING,
                                &format!("session ended ({}): {err}", cfg.server_addr),
                            );
                        } else {
                            same_err_count = same_err_count.saturating_add(1);
                            if same_err_count % 15 == 0 {
                                obs_blog(
                                    OBS_LOG_WARNING,
                                    &format!(
                                        "session still failing ({}, x{same_err_count}): {err}",
                                        cfg.server_addr
                                    ),
                                );
                            }
                        }
                    }
                }
            }
            Err(err) => {
                debug!(%err, server = %cfg.server_addr, "waiting for valid server_addr");
            }
        }

        if cancel.is_cancelled() {
            break;
        }
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = reload_notify.notified() => continue,
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
}

fn resolve_server_addr(raw: &str) -> Result<SocketAddr, String> {
    if let Ok(addr) = raw.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if !raw.contains(':')
        && let Ok(addr) = format!("{raw}:{DEFAULT_QUIC_PORT}").parse::<SocketAddr>()
    {
        return Ok(addr);
    }
    if let Some(browser) = SHARED_BROWSER.read().as_ref() {
        for srv in browser.snapshot() {
            if srv.server_name.eq_ignore_ascii_case(raw)
                && let Some(ip) = srv.addresses.first()
            {
                return Ok(SocketAddr::new(*ip, srv.port));
            }
        }
    }
    Err(format!("invalid server address: {raw}"))
}

async fn stream_single_session(
    source_ptr: &Arc<Mutex<usize>>,
    addr: SocketAddr,
    cfg: &ObsSourceConfig,
    cancel: &CancellationToken,
    reload_notify: &Arc<Notify>,
    dims: &Arc<(AtomicU32, AtomicU32)>,
) -> Result<(), String> {
    let tofu = match ServerIdentity::default_config_dir() {
        Ok(dir) => TofuStore::open(dir.join("known_servers.json"))
            .unwrap_or_else(|_| TofuStore::in_memory()),
        Err(_) => TofuStore::in_memory(),
    };

    let server_key = addr.to_string();
    let mut client = tokio::select! {
        _ = cancel.cancelled() => return Ok(()),
        _ = reload_notify.notified() => return Ok(()),
        res = QuicClient::connect_and_authenticate(
            addr,
            &server_key,
            &cfg.password,
            ClientRole::ObsViewOnly,
            "OBS-ZeroCast",
            tofu,
            true,
        ) => res.map_err(|e| e.to_string())?,
    };

    let token = client.session.session_token;
    let udp_remote = SocketAddr::new(addr.ip(), client.session.server_udp_port);
    let bind_addr: SocketAddr = if addr.is_ipv6() {
        SocketAddr::from(([0u16; 8], 0))
    } else {
        SocketAddr::from(([0, 0, 0, 0], 0))
    };
    let udp = UdpTransport::bind(bind_addr).await.map_err(|e| e.to_string())?;
    udp.register_session(Arc::new(UdpSessionState::new_client(
        token,
        &client.session.udp_keys,
        udp_remote,
    )));

    udp.send_feedback(token, &FeedbackPayload::ClientHelloHolePunch)
        .await
        .map_err(|e| e.to_string())?;

    let stream_cfg = StreamConfig {
        monitor_index: cfg.monitor_index,
        codec: cfg.codec,
        target_bitrate_kbps: cfg.bitrate_kbps,
        target_fps: cfg.fps,
        fec_parity_packets: cfg.fec_parity,
        audio_enabled: cfg.audio_enabled,
    };
    send_control_frame(&mut client.control_send, &ControlMessage::StartStream(stream_cfg))
        .await
        .map_err(|e| e.to_string())?;

    obs_blog(
        OBS_LOG_INFO,
        &format!(
            "connected to ZeroCast Server {addr} (monitor={})",
            cfg.monitor_index
        ),
    );

    let d3d11_ctx = D3D11Context::default_hardware().map_err(|e| e.to_string())?;
    let mut decoder = MfVideoDecoder::new(&d3d11_ctx, cfg.codec).map_err(|e| e.to_string())?;
    let mut staging_reader = Nv12StagingReader::new(&d3d11_ctx);
    let mut shared_gpu: Option<SharedGpuTexture> = None;
    let mut shared_gs_tex: Option<*mut c_void> = None;
    let mut logged_zero_copy_fallback = false;
    let mut audio_dec = if cfg.audio_enabled {
        OpusAudioDecoder::new().ok()
    } else {
        None
    };

    let mut color_matrix = [0.0f32; 16];
    let mut color_range_min = [0.0f32; 3];
    let mut color_range_max = [1.0f32; 3];
    if let Some(api) = get_obs_api() {
        unsafe {
            (api.video_format_get_parameters)(
                VIDEO_CS_709,
                VIDEO_RANGE_PARTIAL,
                color_matrix.as_mut_ptr(),
                color_range_min.as_mut_ptr(),
                color_range_max.as_mut_ptr(),
            );
        }
    }

    let mut reassembler = VideoReassembler::new();
    let mut left_plane: Vec<f32> = Vec::with_capacity(960);
    let mut right_plane: Vec<f32> = Vec::with_capacity(960);
    let mut received_frame = false;
    let mut idr_tick = tokio::time::interval(Duration::from_millis(500));

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = reload_notify.notified() => break,
            _ = idr_tick.tick(), if !received_frame => {
                let _ = udp.send_feedback(token, &FeedbackPayload::ClientHelloHolePunch).await;
                let _ = udp.send_feedback(token, &FeedbackPayload::RequestIdr { last_good_frame: 0 }).await;
                let _ = send_control_frame(&mut client.control_send, &ControlMessage::RequestIdr { last_good_frame: 0 }).await;
            }
            pkt = udp.recv_packet() => {
                let (hdr, payload, _) = pkt.map_err(|e| e.to_string())?;
                match hdr.packet_type {
                    UdpPacketType::VideoData | UdpPacketType::VideoFecParity => {
                        if payload.len() >= VideoChunkHeader::SIZE {
                            let chunk_hdr = VideoChunkHeader::decode(&payload[..VideoChunkHeader::SIZE])
                                .map_err(|e| e.to_string())?;
                            let is_parity = hdr.packet_type == UdpPacketType::VideoFecParity;
                            let out = reassembler
                                .push_chunk(is_parity, chunk_hdr, &payload[VideoChunkHeader::SIZE..])
                                .map_err(|e| e.to_string())?;

                            if let Some(last_good) = out.unrecoverable_loss {
                                let _ = udp
                                    .send_feedback(token, &FeedbackPayload::RequestIdr { last_good_frame: last_good })
                                    .await;
                            }
                            if let Some(frame) = out.completed {
                                let enc = EncodedVideoFrame {
                                    frame_id: frame.frame_id,
                                    pts_us: frame.pts_us,
                                    is_keyframe: frame.is_keyframe,
                                    codec: frame.codec,
                                    data: frame.data.into(),
                                };
                                if let Ok(gpu_frames) = decoder.decode_to_gpu(&enc) {
                                    for gpu in gpu_frames {
                                        if cfg.zero_copy_gpu {
                                            let zero_copy_ok = try_update_shared_gpu(
                                                &d3d11_ctx,
                                                &gpu.texture,
                                                gpu.width,
                                                gpu.height,
                                                &mut shared_gpu,
                                                &mut shared_gs_tex,
                                            );
                                            if !zero_copy_ok && !logged_zero_copy_fallback {
                                                logged_zero_copy_fallback = true;
                                                obs_blog(
                                                    OBS_LOG_WARNING,
                                                    "zero-copy GPU shared texture unavailable; falling back to NV12 staging output",
                                                );
                                            }
                                        }
                                        if let Ok(mut cpu) = staging_reader.read_nv12(&gpu.texture, 0, gpu.pts_us) {
                                            if !received_frame {
                                                obs_blog(
                                                    OBS_LOG_INFO,
                                                    &format!(
                                                        "receiving video from {addr} ({}x{})",
                                                        cpu.width, cpu.height
                                                    ),
                                                );
                                            }
                                            received_frame = true;
                                            dims.0.store(cpu.width, Ordering::Relaxed);
                                            dims.1.store(cpu.height, Ordering::Relaxed);
                                            if let Some(api) = get_obs_api() {
                                                let mut obs_frame = ObsSourceFrame {
                                                    width: cpu.width,
                                                    height: cpu.height,
                                                    timestamp: unsafe { (api.os_gettime_ns)() },
                                                    format: VIDEO_FORMAT_NV12,
                                                    color_matrix,
                                                    full_range: false,
                                                    color_range_min,
                                                    color_range_max,
                                                    ..Default::default()
                                                };
                                                obs_frame.data[0] = cpu.y_plane.as_mut_ptr();
                                                obs_frame.data[1] = cpu.uv_plane.as_mut_ptr();
                                                obs_frame.linesize[0] = cpu.y_stride as u32;
                                                obs_frame.linesize[1] = cpu.uv_stride as u32;
                                                let guard = source_ptr.lock();
                                                if *guard != 0 && !cancel.is_cancelled() {
                                                    unsafe {
                                                        (api.obs_source_output_video)(
                                                            *guard as *mut ObsSource,
                                                            &obs_frame,
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    UdpPacketType::AudioOpus => {
                        if let Some(dec) = &mut audio_dec
                            && payload.len() > AudioOpusHeader::SIZE
                            && let Ok(pcm) = dec.decode_frame(&payload[AudioOpusHeader::SIZE..])
                        {
                            let frames = pcm.len() / 2;
                            if frames > 0 {
                                left_plane.clear();
                                right_plane.clear();
                                for pair in pcm.as_chunks::<2>().0 {
                                    left_plane.push(pair[0]);
                                    right_plane.push(pair[1]);
                                }
                                if let Some(api) = get_obs_api() {
                                    let mut audio = ObsSourceAudio {
                                        frames: frames as u32,
                                        speakers: SPEAKERS_STEREO,
                                        format: AUDIO_FORMAT_FLOAT_PLANAR,
                                        samples_per_sec: 48_000,
                                        timestamp: unsafe { (api.os_gettime_ns)() },
                                        ..Default::default()
                                    };
                                    audio.data[0] = left_plane.as_ptr().cast();
                                    audio.data[1] = right_plane.as_ptr().cast();
                                    let guard = source_ptr.lock();
                                    if *guard != 0 && !cancel.is_cancelled() {
                                        unsafe {
                                            (api.obs_source_output_audio)(
                                                *guard as *mut ObsSource,
                                                &audio,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    if let Some(gs_tex) = shared_gs_tex.take()
        && let Some(api) = get_obs_api()
        && let (Some(enter), Some(leave), Some(destroy)) = (
            api.obs_enter_graphics,
            api.obs_leave_graphics,
            api.gs_texture_destroy,
        )
    {
        unsafe {
            enter();
            destroy(gs_tex);
            leave();
        }
    }

    let _ = send_control_frame(&mut client.control_send, &ControlMessage::StopStream).await;
    client.connection.close(0u32.into(), b"obs-stop");
    Ok(())
}

fn try_update_shared_gpu(
    ctx: &D3D11Context,
    nv12_tex: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    width: u32,
    height: u32,
    shared_gpu: &mut Option<SharedGpuTexture>,
    shared_gs_tex: &mut Option<*mut c_void>,
) -> bool {
    let Some(api) = get_obs_api() else {
        return false;
    };
    let (Some(enter), Some(leave), Some(open_shared)) = (
        api.obs_enter_graphics,
        api.obs_leave_graphics,
        api.gs_texture_open_shared,
    ) else {
        return false;
    };

    let recreate = shared_gpu
        .as_ref()
        .is_none_or(|s| s.width() != width || s.height() != height);
    if recreate {
        if let Some(old_gs) = shared_gs_tex.take()
            && let Some(destroy) = api.gs_texture_destroy
        {
            unsafe {
                enter();
                destroy(old_gs);
                leave();
            }
        }
        match SharedGpuTexture::new(ctx, width, height) {
            Ok(s) => *shared_gpu = Some(s),
            Err(_) => return false,
        }
    }

    let Some(shared) = shared_gpu.as_mut() else {
        return false;
    };
    if shared.copy_from_nv12_to_shared_bgra(nv12_tex).is_err() {
        return false;
    }

    if shared_gs_tex.is_none() {
        let gs_ptr = unsafe {
            enter();
            let ptr = open_shared(shared.shared_handle());
            leave();
            ptr
        };
        if gs_ptr.is_null() {
            return false;
        }
        *shared_gs_tex = Some(gs_ptr);
    }
    true
}

// ---- OBS Source Callbacks ----

const SOURCE_ID: &CStr = c"zerocast_source";
const SOURCE_NAME: &CStr = c"ZeroCast Screen";

unsafe extern "C" fn obs_get_name(_type_data: *mut c_void) -> *const std::ffi::c_char {
    SOURCE_NAME.as_ptr()
}

unsafe extern "C" fn obs_create(settings: *mut ObsData, source: *mut ObsSource) -> *mut c_void {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let cfg = if let Some(api) = get_obs_api() {
            unsafe { ObsSourceConfig::from_obs_data(&api, settings) }
        } else {
            ObsSourceConfig::default()
        };
        let boxed = ZeroCastObsSource::spawn(source, cfg);
        Box::into_raw(boxed).cast()
    })) {
        Ok(ptr) => ptr,
        Err(payload) => {
            obs_blog(
                OBS_LOG_ERROR,
                &format!("panic in obs_create: {}", format_panic_payload(payload)),
            );
            std::ptr::null_mut()
        }
    }
}

unsafe extern "C" fn obs_destroy(data: *mut c_void) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if data.is_null() {
            return;
        }
        let mut boxed: Box<ZeroCastObsSource> = unsafe { Box::from_raw(data.cast()) };
        boxed.cancel.cancel();
        boxed.reload_notify.notify_waiters();
        if let Some(rx) = boxed.done_rx.lock().take() {
            let _ = rx.recv_timeout(Duration::from_millis(1500));
        }
        *boxed.source_ptr.lock() = 0;
        if let Some(handle) = boxed.worker_thread.take() {
            // Only join synchronously if already finished to guarantee OBS UI never hangs.
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    })) {
        obs_blog(
            OBS_LOG_ERROR,
            &format!("panic in obs_destroy: {}", format_panic_payload(payload)),
        );
    }
}

unsafe extern "C" fn obs_get_width(data: *mut c_void) -> u32 {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if data.is_null() {
            return 0;
        }
        let src = unsafe { &*(data.cast::<ZeroCastObsSource>()) };
        src.dims.0.load(Ordering::Relaxed)
    })) {
        Ok(w) => w,
        Err(payload) => {
            obs_blog(
                OBS_LOG_ERROR,
                &format!("panic in obs_get_width: {}", format_panic_payload(payload)),
            );
            0
        }
    }
}

unsafe extern "C" fn obs_get_height(data: *mut c_void) -> u32 {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if data.is_null() {
            return 0;
        }
        let src = unsafe { &*(data.cast::<ZeroCastObsSource>()) };
        src.dims.1.load(Ordering::Relaxed)
    })) {
        Ok(h) => h,
        Err(payload) => {
            obs_blog(
                OBS_LOG_ERROR,
                &format!("panic in obs_get_height: {}", format_panic_payload(payload)),
            );
            0
        }
    }
}

unsafe extern "C" fn obs_update(data: *mut c_void, settings: *mut ObsData) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if data.is_null() {
            return;
        }
        let src = unsafe { &*(data.cast::<ZeroCastObsSource>()) };
        if let Some(api) = get_obs_api() {
            let next = unsafe { ObsSourceConfig::from_obs_data(&api, settings) };
            let changed = {
                let mut guard = src.config.write();
                if *guard != next {
                    *guard = next;
                    true
                } else {
                    false
                }
            };
            if changed {
                src.reload_notify.notify_one();
            }
        }
    })) {
        obs_blog(
            OBS_LOG_ERROR,
            &format!("panic in obs_update: {}", format_panic_payload(payload)),
        );
    }
}

unsafe extern "C" fn obs_get_defaults(settings: *mut ObsData) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(api) = get_obs_api() else {
            return;
        };
        if settings.is_null() {
            return;
        }
        unsafe {
            if let Ok(default_server) = CString::new(format!("127.0.0.1:{DEFAULT_QUIC_PORT}")) {
                (api.obs_data_set_default_string)(
                    settings,
                    KEY_SERVER.as_ptr(),
                    default_server.as_ptr(),
                );
            }
            (api.obs_data_set_default_string)(settings, KEY_PASSWORD.as_ptr(), c"zerocast".as_ptr());
            (api.obs_data_set_default_int)(settings, KEY_MONITOR.as_ptr(), 0);
            (api.obs_data_set_default_int)(settings, KEY_CODEC.as_ptr(), 0);
            (api.obs_data_set_default_int)(settings, KEY_FEC.as_ptr(), 1);
            (api.obs_data_set_default_bool)(settings, KEY_AUDIO.as_ptr(), true);
            (api.obs_data_set_default_int)(settings, KEY_BITRATE.as_ptr(), 25_000);
            (api.obs_data_set_default_int)(settings, KEY_FPS.as_ptr(), 60);
            (api.obs_data_set_default_bool)(settings, KEY_ZERO_COPY.as_ptr(), false);
        }
    })) {
        obs_blog(
            OBS_LOG_ERROR,
            &format!("panic in obs_get_defaults: {}", format_panic_payload(payload)),
        );
    }
}

unsafe extern "C" fn obs_get_properties(_data: *mut c_void) -> *mut ObsProperties {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(api) = get_obs_api() else {
            return std::ptr::null_mut();
        };
        unsafe {
            let props = (api.obs_properties_create)();
            let server_list = (api.obs_properties_add_list)(
                props,
                KEY_SERVER.as_ptr(),
                c"Server (mDNS or ip:port)".as_ptr(),
                OBS_COMBO_TYPE_EDITABLE,
                OBS_COMBO_FORMAT_STRING,
            );
            if let Some(browser) = SHARED_BROWSER.read().as_ref() {
                for srv in browser.snapshot().into_iter().filter(|s| s.screen_sharing) {
                    if let Some(ip) = srv.addresses.first() {
                        let addr = format!("{ip}:{}", srv.port);
                        let label = format!("{} ({addr})", srv.server_name);
                        if let (Ok(c_lbl), Ok(c_val)) = (CString::new(label), CString::new(addr)) {
                            (api.obs_property_list_add_string)(
                                server_list,
                                c_lbl.as_ptr(),
                                c_val.as_ptr(),
                            );
                        }
                    }
                }
            }

            (api.obs_properties_add_text)(
                props,
                KEY_PASSWORD.as_ptr(),
                c"Server Password".as_ptr(),
                OBS_TEXT_PASSWORD,
            );
            (api.obs_properties_add_int)(props, KEY_MONITOR.as_ptr(), c"Monitor Index".as_ptr(), 0, 7, 1);

            let codec_list = (api.obs_properties_add_list)(
                props,
                KEY_CODEC.as_ptr(),
                c"Video Codec".as_ptr(),
                OBS_COMBO_TYPE_LIST,
                OBS_COMBO_FORMAT_INT,
            );
            (api.obs_property_list_add_int)(codec_list, c"H.264 (HW Low Latency)".as_ptr(), 0);
            (api.obs_property_list_add_int)(codec_list, c"HEVC / H.265".as_ptr(), 1);

            let fec_list = (api.obs_properties_add_list)(
                props,
                KEY_FEC.as_ptr(),
                c"Latency / FEC Preset".as_ptr(),
                OBS_COMBO_TYPE_LIST,
                OBS_COMBO_FORMAT_INT,
            );
            (api.obs_property_list_add_int)(fec_list, c"Ultra-Low LAN (0 FEC)".as_ptr(), 0);
            (api.obs_property_list_add_int)(fec_list, c"Balanced (1 FEC)".as_ptr(), 1);
            (api.obs_property_list_add_int)(fec_list, c"Wi-Fi Resilient (2 FEC)".as_ptr(), 2);

            (api.obs_properties_add_int)(
                props,
                KEY_BITRATE.as_ptr(),
                c"Target Bitrate (kbps)".as_ptr(),
                2_000,
                100_000,
                1_000,
            );
            (api.obs_properties_add_int)(props, KEY_FPS.as_ptr(), c"Target FPS".as_ptr(), 30, 144, 15);
            (api.obs_properties_add_bool)(
                props,
                KEY_AUDIO.as_ptr(),
                c"Capture Server Audio (WASAPI Opus)".as_ptr(),
            );
            (api.obs_properties_add_bool)(
                props,
                KEY_ZERO_COPY.as_ptr(),
                c"Zero-Copy GPU Shared Texture (Same Adapter)".as_ptr(),
            );
            props
        }
    })) {
        Ok(props) => props,
        Err(payload) => {
            obs_blog(
                OBS_LOG_ERROR,
                &format!(
                    "panic in obs_get_properties: {}",
                    format_panic_payload(payload)
                ),
            );
            std::ptr::null_mut()
        }
    }
}

pub fn build_source_info() -> ObsSourceInfo {
    ObsSourceInfo {
        id: SOURCE_ID.as_ptr(),
        source_type: OBS_SOURCE_TYPE_INPUT,
        output_flags: OBS_SOURCE_ASYNC_VIDEO | OBS_SOURCE_AUDIO,
        get_name: Some(obs_get_name),
        create: Some(obs_create),
        destroy: Some(obs_destroy),
        get_width: Some(obs_get_width),
        get_height: Some(obs_get_height),
        get_defaults: Some(obs_get_defaults),
        get_properties: Some(obs_get_properties),
        update: Some(obs_update),
        icon_type: OBS_ICON_TYPE_DESKTOP_CAPTURE,
        ..Default::default()
    }
}
