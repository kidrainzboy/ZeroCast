use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use zerocast_net::{
    BandwidthGovernor, HostIdentity, MdnsAdvertiser, MdnsBrowser, NetError, QuicClient, QuicHost,
    TofuStore, UdpSessionState, UdpTransport,
};
use zerocast_protocol::{
    ClientRole, FeedbackPayload, MonitorInfo, UdpPacketType, VideoChunkHeader, VideoCodec,
    VideoReassembler,
};
use rand::{Rng, SeedableRng, rngs::StdRng};

fn test_monitors() -> Vec<MonitorInfo> {
    vec![MonitorInfo {
        index: 0,
        name: "TEST-DISPLAY".into(),
        width: 1920,
        height: 1080,
        refresh_hz: 144,
        is_primary: true,
        origin_x: 0,
        origin_y: 0,
    }]
}

#[tokio::test]
async fn quic_psk_auth_accept_and_reject_and_tofu() {
    let id1 = HostIdentity::generate("test-host-1").unwrap();
    let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let host1 = Arc::new(
        QuicHost::bind(
            bind,
            &id1,
            "test-host-1",
            "correct-horse-battery",
            27801,
            test_monitors(),
        )
        .unwrap(),
    );
    let host1_addr = host1.local_addr().unwrap();

    let host1_accept = host1.clone();
    let accept_handle = tokio::spawn(async move {
        // First connection succeeds, second fails with wrong password.
        let ok_conn = host1_accept.accept_authenticated().await.unwrap();
        let bad_res = host1_accept.accept_authenticated().await;
        (ok_conn, bad_res)
    });

    let tofu = TofuStore::in_memory();
    let client_ok = QuicClient::connect_and_authenticate(
        host1_addr,
        "host-1-pin",
        "correct-horse-battery",
        ClientRole::Control,
        "client-a",
        tofu.clone(),
        true,
    )
    .await
    .expect("valid PSK should authenticate");

    let err_bad = QuicClient::connect_and_authenticate(
        host1_addr,
        "host-1-pin",
        "wrong-password",
        ClientRole::Control,
        "client-b",
        tofu.clone(),
        true,
    )
    .await
    .err()
    .expect("wrong password must be rejected");
    assert!(
        matches!(err_bad, NetError::AuthRejected(_)),
        "expected AuthRejected, got {err_bad:?}"
    );

    let (host_ok_conn, host_bad_res) = accept_handle.await.unwrap();
    assert!(host_bad_res.is_err());
    assert_eq!(
        host_ok_conn.session.udp_keys, client_ok.session.udp_keys,
        "Host and Client must derive identical UDP AEAD keys via TLS exporter"
    );

    client_ok.connection.close(0u32.into(), b"done");
    host1.close();

    // Rotate host identity under same TOFU host_key -> must trigger CertFingerprintMismatch.
    let id2 = HostIdentity::generate("test-host-1-rotated").unwrap();
    let host2 = Arc::new(
        QuicHost::bind(
            bind,
            &id2,
            "test-host-1",
            "correct-horse-battery",
            27801,
            test_monitors(),
        )
        .unwrap(),
    );
    let host2_addr = host2.local_addr().unwrap();

    let host2_accept = host2.clone();
    let _accept2 = tokio::spawn(async move { host2_accept.accept_authenticated().await });

    let err_tofu = QuicClient::connect_and_authenticate(
        host2_addr,
        "host-1-pin",
        "correct-horse-battery",
        ClientRole::ObsViewOnly,
        "obs",
        tofu,
        true,
    )
    .await
    .err()
    .expect("rotated cert must fail TOFU pinning");
    assert!(
        matches!(err_tofu, NetError::CertFingerprintMismatch { .. }),
        "expected CertFingerprintMismatch, got {err_tofu:?}"
    );
    host2.close();
}

#[tokio::test]
async fn udp_aead_roundtrip_rtt_and_fec_recovery() {
    let id = HostIdentity::generate("media-host").unwrap();
    let host_udp = Arc::new(UdpTransport::bind("127.0.0.1:0".parse().unwrap()).await.unwrap());
    let client_udp = Arc::new(UdpTransport::bind("127.0.0.1:0".parse().unwrap()).await.unwrap());

    let host = Arc::new(
        QuicHost::bind(
            "127.0.0.1:0".parse().unwrap(),
            &id,
            "media-host",
            "pw123",
            host_udp.local_addr().unwrap().port(),
            test_monitors(),
        )
        .unwrap(),
    );

    let host_accept = host.clone();
    let accept_task = tokio::spawn(async move { host_accept.accept_authenticated().await.unwrap() });

    let client = QuicClient::connect_and_authenticate(
        host.local_addr().unwrap(),
        "media-host",
        "pw123",
        ClientRole::Control,
        "viewer",
        TofuStore::in_memory(),
        true,
    )
    .await
    .unwrap();
    let host_conn = accept_task.await.unwrap();

    let token = client.session.session_token;
    let host_state = Arc::new(UdpSessionState::new_host(
        token,
        &host_conn.session.udp_keys,
        None,
    ));
    let client_state = Arc::new(UdpSessionState::new_client(
        token,
        &client.session.udp_keys,
        host_udp.local_addr().unwrap(),
    ));
    host_udp.register_session(host_state.clone());
    client_udp.register_session(client_state.clone());

    // Hole punch + RTT ping/pong.
    client_udp
        .send_feedback(token, &FeedbackPayload::ClientHelloHolePunch)
        .await
        .unwrap();
    let (hdr, payload, _) = host_udp.recv_packet().await.unwrap();
    assert_eq!(hdr.packet_type, UdpPacketType::Feedback);
    assert!(matches!(
        postcard::from_bytes::<FeedbackPayload>(&payload).unwrap(),
        FeedbackPayload::ClientHelloHolePunch
    ));
    assert_eq!(
        host_state.remote_addr(),
        Some(client_udp.local_addr().unwrap())
    );

    let t0 = Instant::now();
    client_udp
        .send_feedback(token, &FeedbackPayload::Ping { sent_us: 12345 })
        .await
        .unwrap();
    let (hdr, payload, _) = host_udp.recv_packet().await.unwrap();
    assert_eq!(hdr.packet_type, UdpPacketType::Feedback);
    if let FeedbackPayload::Ping { sent_us } = postcard::from_bytes(&payload).unwrap() {
        host_udp
            .send_feedback(
                token,
                &FeedbackPayload::Pong {
                    echoed_sent_us: sent_us,
                    recv_us: 12346,
                },
            )
            .await
            .unwrap();
    } else {
        panic!("expected Ping");
    }
    let (_, pong_payload, _) = client_udp.recv_packet().await.unwrap();
    let rtt_us = t0.elapsed().as_micros() as u64;
    assert!(matches!(
        postcard::from_bytes::<FeedbackPayload>(&pong_payload).unwrap(),
        FeedbackPayload::Pong {
            echoed_sent_us: 12345,
            ..
        }
    ));
    assert!(rtt_us < 100_000, "loopback RTT too high: {rtt_us}us");

    // Send 50 multi-fragment frames (8..16KB) concurrently while the client drains UDP,
    // dropping ~5-8% (capped at 1 even + 1 odd per frame so 2-parity XOR recovers 100%).
    let mut rng = StdRng::seed_from_u64(0xCAFE_BABE);
    let mut expected_frames = Vec::with_capacity(50);
    for frame_id in 1..=50u32 {
        let len = rng.gen_range(8_000..=16_000);
        let bytes: Vec<u8> = (0..len).map(|_| rng.r#gen()).collect();
        expected_frames.push((frame_id, bytes));
    }

    let host_udp_tx = host_udp.clone();
    let tx_frames = expected_frames.clone();
    let sender_task = tokio::spawn(async move {
        for (frame_id, bytes) in tx_frames {
            host_udp_tx
                .send_video_frame(
                    token,
                    0,
                    frame_id,
                    frame_id as u64 * 16_666,
                    frame_id == 1,
                    VideoCodec::H264,
                    &bytes,
                    2,
                )
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });

    let mut reassembler = VideoReassembler::new();
    let mut recovered_count = 0usize;
    let mut dropped_even_for_frame: Option<u32> = None;
    let mut dropped_odd_for_frame: Option<u32> = None;

    while recovered_count < 50 {
        let recv_fut = tokio::time::timeout(Duration::from_secs(2), client_udp.recv_packet());
        let Ok(Ok((hdr, payload, _))) = recv_fut.await else {
            break;
        };
        let is_parity = match hdr.packet_type {
            UdpPacketType::VideoData => false,
            UdpPacketType::VideoFecParity => true,
            _ => continue,
        };
        let chunk_hdr = VideoChunkHeader::decode(&payload[..VideoChunkHeader::SIZE]).unwrap();
        let chunk_body = &payload[VideoChunkHeader::SIZE..];

        if !is_parity && rng.gen_bool(0.08) {
            #[allow(clippy::manual_is_multiple_of)]
            if chunk_hdr.frag_idx % 2 == 0 && dropped_even_for_frame != Some(chunk_hdr.frame_id) {
                dropped_even_for_frame = Some(chunk_hdr.frame_id);
                continue;
            }
            if chunk_hdr.frag_idx % 2 == 1 && dropped_odd_for_frame != Some(chunk_hdr.frame_id) {
                dropped_odd_for_frame = Some(chunk_hdr.frame_id);
                continue;
            }
        }

        let out = reassembler
            .push_chunk(is_parity, chunk_hdr, chunk_body)
            .unwrap();
        if let Some(frame) = out.completed {
            let expected = &expected_frames[(frame.frame_id - 1) as usize];
            assert_eq!(frame.data, expected.1);
            recovered_count += 1;
        }
    }

    sender_task.await.unwrap();
    assert_eq!(recovered_count, 50);

    client.connection.close(0u32.into(), b"done");
    host.close();
}

#[tokio::test]
async fn mdns_advertise_and_discover() {
    let unique_name = format!("zerocast-test-{}", std::process::id());
    let browser = MdnsBrowser::start().unwrap();
    let mut rx = browser.subscribe();

    let advertiser = MdnsAdvertiser::register(&unique_name, 27899, "0123456789abcdef", 2).unwrap();

    let found = tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            if let Some(hit) = rx
                .borrow()
                .iter()
                .find(|h| h.host_name == unique_name)
                .cloned()
            {
                return hit;
            }
            if rx.changed().await.is_err() {
                panic!("mDNS watch channel closed");
            }
        }
    })
    .await
    .expect("mDNS host should be discovered within 6 seconds");

    assert_eq!(found.port, 27899);
    assert_eq!(found.cert_fp_prefix, "0123456789abcdef");
    assert_eq!(found.monitors, 2);
    assert_eq!(found.protocol_ver, 1);

    advertiser.shutdown();
    browser.shutdown();
}

#[tokio::test]
async fn qos_bandwidth_governor_idle_active_and_backoff() {
    let gov = BandwidthGovernor::new(1_000_000, 250_000); // 1 Mbps active, 250 kbps floor
    assert_eq!(gov.effective_limit_bps(), None);

    // Idle must be uncapped (< 50ms for 5MB).
    let t_idle = Instant::now();
    gov.acquire(5_000_000).await;
    assert!(t_idle.elapsed() < Duration::from_millis(50));

    // Active stream throttles rate.
    assert_eq!(gov.add_active_stream(), 1);
    assert_eq!(gov.effective_limit_bps(), Some(1_000_000));

    // Drain initial burst and measure throttled refill (~125 KB/s -> 40 KB takes ~320ms).
    gov.acquire(128 * 1024).await;
    let t_active = Instant::now();
    gov.acquire(40_000).await;
    assert!(
        t_active.elapsed() >= Duration::from_millis(50),
        "expected throttled acquisition >= 50ms, got {:?}",
        t_active.elapsed()
    );

    // Media degradation backs off effective limit toward floor.
    gov.report_media_metrics(5_000, 2_000);
    assert_eq!(gov.effective_limit_bps(), Some(500_000));
    gov.report_media_metrics(5_000, 2_000);
    assert_eq!(gov.effective_limit_bps(), Some(250_000));

    assert_eq!(gov.remove_active_stream(), 0);
    assert_eq!(gov.effective_limit_bps(), None);
}
