use std::{
    ffi::{CStr, CString, c_char, c_int, c_longlong},
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use zerocast_media::{
    AUDIO_CHANNELS, AUDIO_FRAME_SAMPLES, BgraToNv12Converter, D3D11Context, MfEncoderConfig,
    MfVideoEncoder, OpusAudioEncoder, d3d11::create_bgra_texture_from_bytes,
};
use zerocast_net::{
    QuicServer, ServerIdentity, UdpSessionState, UdpTransport, recv_control_frame,
};
use zerocast_obs::{
    ffi::{
        AUDIO_FORMAT_FLOAT_PLANAR, OBS_SOURCE_ASYNC_VIDEO, OBS_SOURCE_AUDIO, ObsApi, ObsData,
        ObsProperties, ObsProperty, ObsSource, ObsSourceAudio, ObsSourceFrame, ObsSourceInfo,
        SPEAKERS_STEREO, VIDEO_FORMAT_NV12, install_mock_obs_api,
    },
    obs_module_load, obs_module_unload,
};
use zerocast_protocol::{
    AudioOpusHeader, ClientRole, ControlMessage, MonitorInfo, UdpPacketType, VideoCodec,
};
use parking_lot::Mutex;

struct SendInfo(ObsSourceInfo);
unsafe impl Send for SendInfo {}

static REGISTERED_INFO: Mutex<Option<SendInfo>> = Mutex::new(None);
static VIDEO_COUNT: AtomicUsize = AtomicUsize::new(0);
static AUDIO_COUNT: AtomicUsize = AtomicUsize::new(0);
static MOCK_SERVER_ADDR: Mutex<Option<CString>> = Mutex::new(None);
static MOCK_PASSWORD: Mutex<Option<CString>> = Mutex::new(None);

unsafe extern "C" fn mock_register_source_s(info: *const ObsSourceInfo, _size: usize) {
    if !info.is_null() {
        *REGISTERED_INFO.lock() = Some(SendInfo(unsafe { *info }));
    }
}

unsafe extern "C" fn mock_props_create() -> *mut ObsProperties {
    std::ptr::dangling_mut()
}

unsafe extern "C" fn mock_props_add_text(
    _p: *mut ObsProperties,
    _n: *const c_char,
    _d: *const c_char,
    _t: u32,
) -> *mut ObsProperty {
    std::ptr::dangling_mut()
}

unsafe extern "C" fn mock_props_add_int(
    _p: *mut ObsProperties,
    _n: *const c_char,
    _d: *const c_char,
    _min: c_int,
    _max: c_int,
    _step: c_int,
) -> *mut ObsProperty {
    std::ptr::dangling_mut()
}

unsafe extern "C" fn mock_props_add_bool(
    _p: *mut ObsProperties,
    _n: *const c_char,
    _d: *const c_char,
) -> *mut ObsProperty {
    std::ptr::dangling_mut()
}

unsafe extern "C" fn mock_props_add_list(
    _p: *mut ObsProperties,
    _n: *const c_char,
    _d: *const c_char,
    _t: u32,
    _f: u32,
) -> *mut ObsProperty {
    std::ptr::dangling_mut()
}

unsafe extern "C" fn mock_prop_list_add_string(
    _p: *mut ObsProperty,
    _n: *const c_char,
    _v: *const c_char,
) -> usize {
    0
}

unsafe extern "C" fn mock_prop_list_add_int(
    _p: *mut ObsProperty,
    _n: *const c_char,
    _v: c_longlong,
) -> usize {
    0
}

unsafe extern "C" fn mock_data_get_string(_data: *mut ObsData, name: *const c_char) -> *const c_char {
    let key = unsafe { CStr::from_ptr(name) }.to_str().unwrap_or("");
    match key {
        "server_addr" => MOCK_SERVER_ADDR
            .lock()
            .as_ref()
            .map_or(c"".as_ptr(), |s| s.as_ptr()),
        "password" => MOCK_PASSWORD
            .lock()
            .as_ref()
            .map_or(c"obs-pw".as_ptr(), |s| s.as_ptr()),
        _ => c"".as_ptr(),
    }
}

unsafe extern "C" fn mock_data_get_int(_data: *mut ObsData, name: *const c_char) -> c_longlong {
    let key = unsafe { CStr::from_ptr(name) }.to_str().unwrap_or("");
    match key {
        "monitor_index" => 0,
        "codec" => 0,
        "fec_preset" => 0,
        "bitrate_kbps" => 8_000,
        "target_fps" => 60,
        _ => 0,
    }
}

unsafe extern "C" fn mock_data_get_bool(_data: *mut ObsData, name: *const c_char) -> bool {
    let key = unsafe { CStr::from_ptr(name) }.to_str().unwrap_or("");
    key == "audio_enabled" || key == "zero_copy_gpu"
}

unsafe extern "C" fn mock_data_set_default_string(_: *mut ObsData, _: *const c_char, _: *const c_char) {}
unsafe extern "C" fn mock_data_set_default_int(_: *mut ObsData, _: *const c_char, _: c_longlong) {}
unsafe extern "C" fn mock_data_set_default_bool(_: *mut ObsData, _: *const c_char, _: bool) {}

unsafe extern "C" fn mock_output_video(_source: *mut ObsSource, frame: *const ObsSourceFrame) {
    assert!(!frame.is_null());
    let f = unsafe { &*frame };
    assert_eq!(f.format, VIDEO_FORMAT_NV12);
    assert_eq!(f.width, 1280);
    assert_eq!(f.height, 720);
    assert!(!f.data[0].is_null());
    assert!(!f.data[1].is_null());
    assert!(f.linesize[0] >= 1280);
    assert!(f.linesize[1] >= 1280);
    assert!(f.timestamp > 0);
    VIDEO_COUNT.fetch_add(1, Ordering::SeqCst);
}

unsafe extern "C" fn mock_output_audio(_source: *mut ObsSource, audio: *const ObsSourceAudio) {
    assert!(!audio.is_null());
    let a = unsafe { &*audio };
    assert_eq!(a.format, AUDIO_FORMAT_FLOAT_PLANAR);
    assert_eq!(a.speakers, SPEAKERS_STEREO);
    assert_eq!(a.samples_per_sec, 48_000);
    assert_eq!(a.frames, AUDIO_FRAME_SAMPLES as u32);
    assert!(!a.data[0].is_null());
    assert!(!a.data[1].is_null());
    assert!(a.timestamp > 0);
    AUDIO_COUNT.fetch_add(1, Ordering::SeqCst);
}

unsafe extern "C" fn mock_gettime_ns() -> u64 {
    1_000_000_000
}

unsafe extern "C" fn mock_video_format_get_parameters(
    _cs: u32,
    _range: u32,
    matrix: *mut f32,
    range_min: *mut f32,
    range_max: *mut f32,
) -> bool {
    if !matrix.is_null() {
        unsafe { std::ptr::write_bytes(matrix, 0, 16) };
    }
    if !range_min.is_null() {
        unsafe { std::ptr::write_bytes(range_min, 0, 3) };
    }
    if !range_max.is_null() {
        unsafe { std::ptr::write_bytes(range_max, 0, 3) };
    }
    true
}

#[tokio::test]
async fn obs_c_abi_lifecycle_and_live_stream_loopback() {
    install_mock_obs_api(ObsApi {
        obs_register_source_s: mock_register_source_s,
        obs_properties_create: mock_props_create,
        obs_properties_add_text: mock_props_add_text,
        obs_properties_add_int: mock_props_add_int,
        obs_properties_add_bool: mock_props_add_bool,
        obs_properties_add_list: mock_props_add_list,
        obs_property_list_add_string: mock_prop_list_add_string,
        obs_property_list_add_int: mock_prop_list_add_int,
        obs_data_get_string: mock_data_get_string,
        obs_data_get_int: mock_data_get_int,
        obs_data_get_bool: mock_data_get_bool,
        obs_data_set_default_string: mock_data_set_default_string,
        obs_data_set_default_int: mock_data_set_default_int,
        obs_data_set_default_bool: mock_data_set_default_bool,
        obs_source_output_video: mock_output_video,
        obs_source_output_audio: mock_output_audio,
        os_gettime_ns: mock_gettime_ns,
        video_format_get_parameters: mock_video_format_get_parameters,
        obs_enter_graphics: None,
        obs_leave_graphics: None,
        gs_texture_open_shared: None,
        gs_texture_destroy: None,
        gs_effect_get_param_by_name: None,
        gs_effect_set_texture: None,
        gs_draw_sprite: None,
        blog: None,
    });

    assert!(unsafe { obs_module_load() });
    let info = REGISTERED_INFO
        .lock()
        .take()
        .expect("obs_register_source_s must be called")
        .0;
    assert_eq!(
        unsafe { CStr::from_ptr(info.id) }.to_str().unwrap(),
        "zerocast_source"
    );
    let name_ptr = unsafe { (info.get_name.unwrap())(std::ptr::null_mut()) };
    assert_eq!(
        unsafe { CStr::from_ptr(name_ptr) }.to_str().unwrap(),
        "ZeroCast Screen"
    );
    assert_eq!(
        info.output_flags,
        OBS_SOURCE_ASYNC_VIDEO | OBS_SOURCE_AUDIO
    );

    let server_udp = Arc::new(UdpTransport::bind("127.0.0.1:0".parse().unwrap()).await.unwrap());
    let id = ServerIdentity::generate("obs-test-server").unwrap();
    let quic_server = Arc::new(
        QuicServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &id,
            "obs-test-server",
            "obs-pw",
            server_udp.local_addr().unwrap().port(),
            vec![MonitorInfo {
                index: 0,
                name: "SYNTH".into(),
                width: 1280,
                height: 720,
                refresh_hz: 60,
                is_primary: true,
                origin_x: 0,
                origin_y: 0,
            }],
        )
        .unwrap(),
    );
    let quic_addr: SocketAddr = quic_server.local_addr().unwrap();

    *MOCK_SERVER_ADDR.lock() = Some(CString::new(quic_addr.to_string()).unwrap());
    *MOCK_PASSWORD.lock() = Some(CString::new("obs-pw").unwrap());

    let server_udp_rx = server_udp.clone();
    let server_task = tokio::spawn(async move {
        let mut conn = quic_server.accept_authenticated().await.unwrap();
        assert_eq!(conn.session.role, ClientRole::ObsViewOnly);
        let token = conn.session.session_token;
        let state = Arc::new(UdpSessionState::new_server(token, &conn.session.udp_keys, None));
        server_udp_rx.register_session(state.clone());

        // Receive hole punch + StartStream.
        let _ = server_udp_rx.recv_packet().await.unwrap();
        let start = recv_control_frame(&mut conn.control_recv).await.unwrap();
        assert!(matches!(start, ControlMessage::StartStream(_)));

        // Encode 8 synthetic 1280x720 frames + Opus audio packets.
        let ctx = D3D11Context::default_hardware().unwrap();
        let mut conv = BgraToNv12Converter::new(&ctx, 1280, 720).unwrap();
        let mut enc = MfVideoEncoder::new(
            &ctx,
            MfEncoderConfig {
                width: 1280,
                height: 720,
                fps: 60,
                bitrate_bps: 8_000_000,
                codec: VideoCodec::H264,
            },
        )
        .unwrap();
        let mut opus = OpusAudioEncoder::new(96_000).unwrap();

        let bgra = vec![128u8; 1280 * 720 * 4];
        let bgra_tex = create_bgra_texture_from_bytes(&ctx.device, 1280, 720, &bgra).unwrap();
        let pcm = vec![0.1f32; AUDIO_FRAME_SAMPLES * AUDIO_CHANNELS as usize];

        for i in 0..8u32 {
            let pts_us = (i as u64 + 1) * 16_666;
            let nv12 = conv.convert(&bgra_tex).unwrap();
            if let Some(frame) = enc.encode_nv12(nv12, pts_us, i == 0).unwrap() {
                server_udp_rx
                    .send_video_frame(
                        token,
                        0,
                        frame.frame_id,
                        frame.pts_us,
                        frame.is_keyframe,
                        frame.codec,
                        &frame.data,
                        0,
                    )
                    .await
                    .unwrap();
            }

            let apkt = opus.encode_frame(&pcm, pts_us).unwrap();
            let ahdr = AudioOpusHeader {
                seq: apkt.seq,
                pts_us: apkt.pts_us,
                sample_rate: apkt.sample_rate,
                channels: apkt.channels,
            };
            let mut apayload = Vec::with_capacity(AudioOpusHeader::SIZE + apkt.data.len());
            apayload.extend_from_slice(&ahdr.encode());
            apayload.extend_from_slice(&apkt.data);
            server_udp_rx
                .send_packet(token, UdpPacketType::AudioOpus, 0, 0, &apayload)
                .await
                .unwrap();

            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    VIDEO_COUNT.store(0, Ordering::SeqCst);
    AUDIO_COUNT.store(0, Ordering::SeqCst);

    let fake_settings = std::ptr::dangling_mut::<ObsData>();
    let fake_source = std::ptr::dangling_mut::<ObsSource>();

    let t_create = Instant::now();
    let ptr = unsafe { (info.create.unwrap())(fake_settings, fake_source) };
    assert!(!ptr.is_null());
    assert!(t_create.elapsed() < Duration::from_millis(100));

    unsafe { (info.update.unwrap())(ptr, fake_settings) };

    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if VIDEO_COUNT.load(Ordering::SeqCst) >= 3 && AUDIO_COUNT.load(Ordering::SeqCst) >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert!(
        VIDEO_COUNT.load(Ordering::SeqCst) >= 3,
        "expected >= 3 video frames, got {}",
        VIDEO_COUNT.load(Ordering::SeqCst)
    );
    assert!(
        AUDIO_COUNT.load(Ordering::SeqCst) >= 3,
        "expected >= 3 audio frames, got {}",
        AUDIO_COUNT.load(Ordering::SeqCst)
    );
    assert_eq!(unsafe { (info.get_width.unwrap())(ptr) }, 1280);
    assert_eq!(unsafe { (info.get_height.unwrap())(ptr) }, 720);

    let t_destroy = Instant::now();
    unsafe { (info.destroy.unwrap())(ptr) };
    assert!(
        t_destroy.elapsed() < Duration::from_secs(2),
        "obs_destroy blocked too long: {:?}",
        t_destroy.elapsed()
    );

    let _ = server_task.await;
    unsafe { obs_module_unload() };
}
