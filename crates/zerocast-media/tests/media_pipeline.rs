use std::{f32::consts::PI, sync::Arc, time::Duration};

use zerocast_media::{
    AUDIO_CHANNELS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE, BgraToNv12Converter, D3D11Context,
    EncodedVideoFrame, EncoderMode, MediaFanoutBroker, MfEncoderConfig, MfVideoDecoder,
    MfVideoEncoder, Nv12StagingReader, OpusAudioDecoder, OpusAudioEncoder,
    convert_bgra_to_nv12_cpu, d3d11::create_bgra_texture_from_bytes,
};
use zerocast_net::{
    QuicClient, QuicServer, ServerIdentity, TofuStore, UdpSessionState, UdpTransport,
};
use zerocast_protocol::{
    ClientRole, MonitorInfo, UdpPacketType, VideoChunkHeader, VideoCodec, VideoReassembler,
};

fn make_synthetic_bgra(width: u32, height: u32, frame_idx: u32) -> Vec<u8> {
    let mut buf = vec![0u8; (width * height * 4) as usize];
    let box_x = 80 + (frame_idx * 48) % (width - 240);
    let box_y = 140 + (frame_idx * 24) % (height - 240);

    for y in 0..height {
        for x in 0..width {
            let off = ((y * width + x) * 4) as usize;
            let bar = (x * 6) / width;
            let (r, g, b) = if x >= box_x && x < box_x + 120 && y >= box_y && y < box_y + 120 {
                (245u8, 245u8, 245u8)
            } else {
                match bar {
                    0 => (220, 40, 40),
                    1 => (40, 210, 40),
                    2 => (40, 60, 220),
                    3 => (220, 210, 40),
                    4 => (40, 210, 210),
                    _ => (180, 60, 200),
                }
            };
            buf[off] = b;
            buf[off + 1] = g;
            buf[off + 2] = r;
            buf[off + 3] = 255;
        }
    }
    buf
}

#[tokio::test]
async fn synthetic_d3d11_nv12_mf_encode_udp_decode_ssim() {
    let ctx = D3D11Context::default_hardware().expect("hardware D3D11Context");
    let width = 1280u32;
    let height = 720u32;

    let mut converter = BgraToNv12Converter::new(&ctx, width, height).expect("BgraToNv12Converter");
    let mut encoder = MfVideoEncoder::new(
        &ctx,
        MfEncoderConfig {
            width,
            height,
            fps: 60,
            bitrate_bps: 12_000_000,
            codec: VideoCodec::H264,
        },
    )
    .expect("MfVideoEncoder H264");
    let mut decoder = MfVideoDecoder::new(&ctx, VideoCodec::H264).expect("MfVideoDecoder H264");

    let mut src_reader = Nv12StagingReader::new(&ctx);
    let mut dst_reader = Nv12StagingReader::new(&ctx);

    // Loopback QUIC + encrypted UDP transport.
    let id = ServerIdentity::generate("media-test-server").unwrap();
    let server_udp = Arc::new(UdpTransport::bind("127.0.0.1:0".parse().unwrap()).await.unwrap());
    let client_udp = Arc::new(UdpTransport::bind("127.0.0.1:0".parse().unwrap()).await.unwrap());
    let server = Arc::new(
        QuicServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &id,
            "media-test-server",
            "pw",
            server_udp.local_addr().unwrap().port(),
            vec![MonitorInfo {
                index: 0,
                name: "SYNTH".into(),
                width,
                height,
                refresh_hz: 60,
                is_primary: true,
                origin_x: 0,
                origin_y: 0,
            }],
        )
        .unwrap(),
    );
    let server_accept = server.clone();
    let accept_task = tokio::spawn(async move { server_accept.accept_authenticated().await.unwrap() });
    let client = QuicClient::connect_and_authenticate(
        server.local_addr().unwrap(),
        "media-test-server",
        "pw",
        ClientRole::Control,
        "test-client",
        TofuStore::in_memory(),
        true,
    )
    .await
    .unwrap();
    let server_conn = accept_task.await.unwrap();
    let token = client.session.session_token;

    server_udp.register_session(Arc::new(UdpSessionState::new_server(
        token,
        &server_conn.session.udp_keys,
        Some(client_udp.local_addr().unwrap()),
    )));
    client_udp.register_session(Arc::new(UdpSessionState::new_client(
        token,
        &client.session.udp_keys,
        server_udp.local_addr().unwrap(),
    )));

    let mut source_y_by_pts = std::collections::HashMap::new();
    let mut encoded_frames = Vec::new();

    for i in 0..10u32 {
        let pts_us = (i as u64 + 1) * 16_666;
        let bgra = make_synthetic_bgra(width, height, i);
        let bgra_tex = create_bgra_texture_from_bytes(&ctx.device, width, height, &bgra).unwrap();
        let nv12_tex = converter.convert(&bgra_tex).unwrap();
        let src_cpu = src_reader.read_nv12(nv12_tex, 0, pts_us).unwrap();
        source_y_by_pts.insert(pts_us, src_cpu);

        if let Some(enc) = encoder.encode_nv12(nv12_tex, pts_us, i == 0).unwrap() {
            encoded_frames.push(enc);
        }
    }
    assert!(
        encoded_frames.len() >= 8,
        "expected >= 8 encoded frames, got {}",
        encoded_frames.len()
    );

    let server_udp_tx = server_udp.clone();
    let total_expected = encoded_frames.len();
    let tx_task = tokio::spawn(async move {
        for f in encoded_frames {
            server_udp_tx
                .send_video_frame(
                    token,
                    0,
                    f.frame_id,
                    f.pts_us,
                    f.is_keyframe,
                    f.codec,
                    &f.data,
                    1,
                )
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });

    let mut reassembler = VideoReassembler::new();
    let mut decoded_count = 0usize;
    let mut max_mae = 0.0f64;

    for _ in 0..2000 {
        if decoded_count >= total_expected {
            break;
        }
        let Ok(Ok((hdr, payload, _))) =
            tokio::time::timeout(Duration::from_millis(250), client_udp.recv_packet()).await
        else {
            break;
        };
        let is_parity = match hdr.packet_type {
            UdpPacketType::VideoData => false,
            UdpPacketType::VideoFecParity => true,
            _ => continue,
        };
        let chunk_hdr = VideoChunkHeader::decode(&payload[..VideoChunkHeader::SIZE]).unwrap();
        let out = reassembler
            .push_chunk(is_parity, chunk_hdr, &payload[VideoChunkHeader::SIZE..])
            .unwrap();
        if let Some(frame) = out.completed {
            let enc = EncodedVideoFrame {
                frame_id: frame.frame_id,
                pts_us: frame.pts_us,
                is_keyframe: frame.is_keyframe,
                codec: frame.codec,
                data: frame.data.into(),
            };
            for gpu in decoder.decode_to_gpu(&enc).unwrap() {
                assert_eq!(gpu.width, width);
                assert_eq!(gpu.height, height);
                let dec_cpu = dst_reader.read_nv12(&gpu.texture, 0, gpu.pts_us).unwrap();
                if let Some(src_cpu) = source_y_by_pts.get(&gpu.pts_us) {
                    let mae = mean_abs_y_error(src_cpu, &dec_cpu);
                    max_mae = max_mae.max(mae);
                }
                decoded_count += 1;
            }
        }
    }

    tx_task.await.unwrap();
    assert!(
        decoded_count >= 8,
        "expected >= 8 decoded frames, got {decoded_count}"
    );
    assert!(
        max_mae < 20.0,
        "decoded Y-plane MAE too high: {max_mae:.2}"
    );

    client.connection.close(0u32.into(), b"done");
    server.close();
}

fn mean_abs_y_error(a: &zerocast_media::CpuNv12Frame, b: &zerocast_media::CpuNv12Frame) -> f64 {
    let mut sum = 0u64;
    let w = a.width.min(b.width) as usize;
    let h = a.height.min(b.height) as usize;
    for y in 0..h {
        let row_a = &a.y_plane[y * a.y_stride..y * a.y_stride + w];
        let row_b = &b.y_plane[y * b.y_stride..y * b.y_stride + w];
        for (&pa, &pb) in row_a.iter().zip(row_b.iter()) {
            sum += pa.abs_diff(pb) as u64;
        }
    }
    sum as f64 / (w * h) as f64
}

#[test]
fn opus_audio_roundtrip() {
    let mut enc = OpusAudioEncoder::new(96_000).unwrap();
    let mut dec = OpusAudioDecoder::new().unwrap();

    let mut total_energy = 0.0f64;
    let mut sample_idx = 0usize;
    for frame in 0..10u64 {
        let mut pcm = vec![0.0f32; AUDIO_FRAME_SAMPLES * AUDIO_CHANNELS as usize];
        for i in 0..AUDIO_FRAME_SAMPLES {
            let t = sample_idx as f32 / AUDIO_SAMPLE_RATE as f32;
            let v = 0.35 * (2.0 * PI * 440.0 * t).sin();
            pcm[i * 2] = v;
            pcm[i * 2 + 1] = v;
            sample_idx += 1;
        }
        let pkt = enc.encode_frame(&pcm, frame * 10_000).unwrap();
        let decoded = dec.decode_frame(&pkt.data).unwrap();
        assert_eq!(decoded.len(), pcm.len());
        total_energy += decoded.iter().map(|&s| (s * s) as f64).sum::<f64>();
    }
    let rms = (total_energy / (10 * AUDIO_FRAME_SAMPLES * 2) as f64).sqrt();
    assert!(rms > 0.05, "decoded Opus RMS unexpectedly silent: {rms}");
}

#[test]
fn fanout_single_encode_multiple_subscribers() {
    let broker = MediaFanoutBroker::new_synthetic_for_test();
    let sub1 = broker
        .subscribe(0, VideoCodec::H264, 60, 20_000, false)
        .unwrap();
    assert_eq!(broker.active_encoder_starts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(broker.subscriber_count(0), 1);

    // Clear initial IDR flag, then attach subscriber #2 -> must reuse encoder and re-arm IDR!
    assert!(broker.take_idr_pending(0));
    assert!(!broker.is_idr_pending(0));
    let sub2 = broker
        .subscribe(0, VideoCodec::H264, 60, 20_000, false)
        .unwrap();
    assert_eq!(broker.active_encoder_starts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(broker.subscriber_count(0), 2);
    assert!(broker.is_idr_pending(0));

    drop(sub1);
    assert_eq!(broker.subscriber_count(0), 1);
    drop(sub2);
    assert_eq!(broker.subscriber_count(0), 0);
}

#[test]
fn keyframe_recovery_when_first_frame_dropped_and_sw_decoder_fallback() {
    let ctx = D3D11Context::default_hardware().expect("hardware D3D11Context");
    let width = 640u32;
    let height = 360u32;

    let mut converter = BgraToNv12Converter::new(&ctx, width, height).unwrap();
    let mut encoder = MfVideoEncoder::new(
        &ctx,
        MfEncoderConfig {
            width,
            height,
            fps: 60,
            bitrate_bps: 6_000_000,
            codec: VideoCodec::H264,
        },
    )
    .unwrap();

    let mut encoded_frames = Vec::new();
    for i in 0..8u32 {
        let pts_us = (i as u64 + 1) * 16_666;
        let bgra = make_synthetic_bgra(width, height, i);
        let bgra_tex = create_bgra_texture_from_bytes(&ctx.device, width, height, &bgra).unwrap();
        let nv12_tex = converter.convert(&bgra_tex).unwrap();
        // Force IDR on frame 0 and again on frame 2 (simulating RequestIdr after frame 0 loss).
        if let Some(enc) = encoder.encode_nv12(nv12_tex, pts_us, i == 0 || i == 2).unwrap() {
            encoded_frames.push(enc);
        }
    }
    assert!(encoded_frames.len() >= 4, "expected >= 4 encoded frames");

    // Drop frame 0 completely (simulating lost first keyframe / NoRemoteAddress).
    let tail = &encoded_frames[1..];
    assert!(
        tail.iter().any(|f| f.is_keyframe),
        "expected a subsequent forced IDR keyframe after frame 0"
    );

    let mut hw_dec = MfVideoDecoder::new(&ctx, VideoCodec::H264).unwrap();
    let mut sw_dec = MfVideoDecoder::new_software(&ctx, VideoCodec::H264).unwrap();
    let mut hw_decoded = 0usize;
    let mut sw_decoded = 0usize;

    for f in tail {
        hw_decoded += hw_dec.decode_to_gpu(f).unwrap().len();
        sw_decoded += sw_dec.decode_to_gpu(f).unwrap().len();
    }
    assert!(hw_decoded >= 1, "HW decoder failed to recover after Frame 0 drop");
    assert!(sw_decoded >= 1, "SW decoder failed to recover after Frame 0 drop");
}

#[test]
fn software_encoder_and_decoder_roundtrip() {
    let ctx = D3D11Context::default_hardware().expect("hardware D3D11Context");
    let width = 640u32;
    let height = 360u32;

    let mut converter = BgraToNv12Converter::new(&ctx, width, height).unwrap();
    let mut encoder = MfVideoEncoder::new_with_mode(
        &ctx,
        MfEncoderConfig {
            width,
            height,
            fps: 30,
            bitrate_bps: 4_000_000,
            codec: VideoCodec::H264,
        },
        EncoderMode::Software,
    )
    .expect("Software MfVideoEncoder");
    let mut decoder = MfVideoDecoder::new_software(&ctx, VideoCodec::H264)
        .expect("Software MfVideoDecoder");

    let mut decoded_total = 0usize;
    for i in 0..8u32 {
        let pts_us = (i as u64 + 1) * 33_333;
        let bgra = make_synthetic_bgra(width, height, i);
        let bgra_tex = create_bgra_texture_from_bytes(&ctx.device, width, height, &bgra).unwrap();
        let nv12_tex = converter.convert(&bgra_tex).unwrap();
        if let Some(enc) = encoder.encode_nv12(nv12_tex, pts_us, i == 0 || i == 2).unwrap() {
            let frames = decoder.decode_to_gpu(&enc).unwrap();
            for gpu in &frames {
                assert_eq!(gpu.width, width);
                assert_eq!(gpu.height, height);
            }
            decoded_total += frames.len();
        }
    }
    assert!(
        decoded_total >= 4,
        "expected >= 4 frames from software encoder/decoder roundtrip, got {decoded_total}"
    );
}

#[test]
fn cpu_bgra_nv12_software_encoder_decoder_roundtrip() {
    let ctx = D3D11Context::default_hardware().expect("hardware D3D11Context");
    let width = 640u32;
    let height = 360u32;

    let mut encoder = MfVideoEncoder::new_software_cpu_only(MfEncoderConfig {
        width,
        height,
        fps: 30,
        bitrate_bps: 4_000_000,
        codec: VideoCodec::H264,
    })
    .expect("pure-CPU Software MfVideoEncoder");
    let mut decoder = MfVideoDecoder::new_software(&ctx, VideoCodec::H264)
        .expect("Software MfVideoDecoder");
    let mut dst_reader = Nv12StagingReader::new(&ctx);

    let mut src_by_pts = std::collections::HashMap::new();
    let mut decoded_total = 0usize;
    let mut max_mae = 0.0f64;

    for i in 0..8u32 {
        let pts_us = (i as u64 + 1) * 33_333;
        let bgra = make_synthetic_bgra(width, height, i);
        let nv12_cpu = convert_bgra_to_nv12_cpu(&bgra, width, height, pts_us);
        src_by_pts.insert(pts_us, nv12_cpu.clone());
        if let Some(enc) = encoder.encode_cpu_nv12(&nv12_cpu, i == 0 || i == 2).unwrap() {
            let frames = decoder.decode_to_gpu(&enc).unwrap();
            for gpu in &frames {
                assert_eq!(gpu.width, width);
                assert_eq!(gpu.height, height);
                let dec_cpu = dst_reader.read_nv12(&gpu.texture, 0, gpu.pts_us).unwrap();
                if let Some(src_cpu) = src_by_pts.get(&gpu.pts_us) {
                    max_mae = max_mae.max(mean_abs_y_error(src_cpu, &dec_cpu));
                }
            }
            decoded_total += frames.len();
        }
    }
    assert!(
        decoded_total >= 4,
        "expected >= 4 frames from pure-CPU SW roundtrip, got {decoded_total}"
    );
    assert!(
        max_mae < 20.0,
        "pure-CPU decoded Y-plane MAE too high: {max_mae:.2}"
    );
}

#[test]
fn bgra_to_nv12_ring_skips_held_texture() {
    use windows_core::Interface;

    let ctx = D3D11Context::default_hardware().expect("hardware D3D11Context");
    let mut conv = BgraToNv12Converter::new(&ctx, 320, 180).unwrap();
    let bgra = vec![64u8; 320 * 180 * 4];
    let bgra_tex = create_bgra_texture_from_bytes(&ctx.device, 320, 180, &bgra).unwrap();

    let held = conv.convert(&bgra_tex).unwrap().clone();
    let held_ptr = held.as_raw();
    for _ in 0..5 {
        let next = conv.convert(&bgra_tex).unwrap();
        assert_ne!(
            next.as_raw(),
            held_ptr,
            "ring must skip the NV12 slot currently held by an external clone"
        );
    }
    drop(held);
}

#[test]
fn fanout_keys_pipelines_by_monitor_and_codec() {
    let broker = MediaFanoutBroker::new_synthetic_for_test();
    let h1 = broker
        .subscribe(0, VideoCodec::H264, 60, 10_000, false)
        .unwrap();
    let hevc1 = broker
        .subscribe(0, VideoCodec::Hevc, 60, 10_000, false)
        .unwrap();
    assert_eq!(
        broker.active_encoder_starts.load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    assert_eq!(broker.subscriber_count(0), 2);

    let h2 = broker
        .subscribe(0, VideoCodec::H264, 60, 10_000, false)
        .unwrap();
    assert_eq!(
        broker.active_encoder_starts.load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    assert_eq!(broker.subscriber_count(0), 3);

    drop(h1);
    drop(h2);
    assert_eq!(broker.subscriber_count(0), 1);
    drop(hevc1);
    assert_eq!(broker.subscriber_count(0), 0);
}
