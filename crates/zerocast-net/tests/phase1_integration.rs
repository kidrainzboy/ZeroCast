use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use zerocast_net::{
    BandwidthGovernor, MdnsAdvertiser, MdnsBrowser, NetError, QuicClient, QuicServer,
    ServerIdentity, TofuStore, UdpSessionState, UdpTransport,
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
    let id1 = ServerIdentity::generate("test-server-1").unwrap();
    let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let server1 = Arc::new(
        QuicServer::bind(
            bind,
            &id1,
            "test-server-1",
            "correct-horse-battery",
            27801,
            test_monitors(),
        )
        .unwrap(),
    );
    let server1_addr = server1.local_addr().unwrap();

    let server1_accept = server1.clone();
    let accept_handle = tokio::spawn(async move {
        // First connection succeeds, second fails with wrong password.
        let ok_conn = server1_accept.accept_authenticated().await.unwrap();
        let bad_res = server1_accept.accept_authenticated().await;
        (ok_conn, bad_res)
    });

    let tofu = TofuStore::in_memory();
    let client_ok = QuicClient::connect_and_authenticate(
        server1_addr,
        "server-1-pin",
        "correct-horse-battery",
        ClientRole::Control,
        "client-a",
        tofu.clone(),
        true,
    )
    .await
    .expect("valid PSK should authenticate");

    let err_bad = QuicClient::connect_and_authenticate(
        server1_addr,
        "server-1-pin",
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

    let (server_ok_conn, server_bad_res) = accept_handle.await.unwrap();
    assert!(server_bad_res.is_err());
    assert_eq!(
        server_ok_conn.session.udp_keys, client_ok.session.udp_keys,
        "Server and Client must derive identical UDP AEAD keys via TLS exporter"
    );

    client_ok.connection.close(0u32.into(), b"done");
    server1.close();

    // Rotate server identity under same TOFU server_key -> must trigger CertFingerprintMismatch.
    let id2 = ServerIdentity::generate("test-server-1-rotated").unwrap();
    let server2 = Arc::new(
        QuicServer::bind(
            bind,
            &id2,
            "test-server-1",
            "correct-horse-battery",
            27801,
            test_monitors(),
        )
        .unwrap(),
    );
    let server2_addr = server2.local_addr().unwrap();

    let server2_accept = server2.clone();
    let _accept2 = tokio::spawn(async move { server2_accept.accept_authenticated().await });

    let err_tofu = QuicClient::connect_and_authenticate(
        server2_addr,
        "server-1-pin",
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
    server2.close();
}

#[tokio::test]
async fn tofu_does_not_pin_on_failed_auth() {
    let id = ServerIdentity::generate("tofu-defer-server").unwrap();
    let server = Arc::new(
        QuicServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &id,
            "tofu-defer-server",
            "good-pw",
            27801,
            test_monitors(),
        )
        .unwrap(),
    );
    let addr = server.local_addr().unwrap();

    let accept_s = server.clone();
    let accept_task = tokio::spawn(async move {
        let r1 = accept_s.accept_authenticated().await;
        let r2 = accept_s.accept_authenticated().await;
        (r1, r2)
    });

    let tofu = TofuStore::in_memory();
    let bad = QuicClient::connect_and_authenticate(
        addr,
        "defer-key",
        "wrong-pw",
        ClientRole::Control,
        "client",
        tofu.clone(),
        true,
    )
    .await;
    assert!(matches!(bad, Err(NetError::AuthRejected(_))));
    assert!(
        tofu.get("defer-key").is_none(),
        "server cert must not be pinned before mutual auth succeeds"
    );

    let ok = QuicClient::connect_and_authenticate(
        addr,
        "defer-key",
        "good-pw",
        ClientRole::Control,
        "client",
        tofu.clone(),
        true,
    )
    .await
    .expect("valid auth should succeed and pin cert");
    assert!(tofu.get("defer-key").is_some());

    let (r1, r2) = accept_task.await.unwrap();
    assert!(r1.is_err() && r2.is_ok());
    ok.connection.close(0u32.into(), b"done");
    server.close();
}

#[tokio::test]
async fn hung_peer_does_not_block_concurrent_authentication() {
    let id = ServerIdentity::generate("dos-server").unwrap();
    let server = Arc::new(
        QuicServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &id,
            "dos-server",
            "pw-dos",
            27801,
            test_monitors(),
        )
        .unwrap(),
    );
    let addr = server.local_addr().unwrap();

    let accept_s = server.clone();
    let (ok_tx, ok_rx) = tokio::sync::oneshot::channel();
    let ok_tx = Arc::new(parking_lot::Mutex::new(Some(ok_tx)));
    let accept_loop = tokio::spawn(async move {
        while let Some(incoming) = accept_s.accept_incoming().await {
            let s = accept_s.clone();
            let tx_slot = ok_tx.clone();
            tokio::spawn(async move {
                if let Ok(conn) = s.authenticate_incoming(incoming).await
                    && let Some(tx) = tx_slot.lock().take()
                {
                    // Send the connection itself so it stays alive until the client finishes reading AuthOk.
                    let _ = tx.send(conn);
                }
            });
        }
    });

    // Spawn a raw client that completes TLS and stalls without opening control stream / AuthHello.
    let verifier = Arc::new(zerocast_net::TofuCertVerifier::new(
        "dos-key",
        TofuStore::in_memory(),
        true,
    ));
    let client_cfg = zerocast_net::build_client_config(verifier).unwrap();
    let stalled_ep = quinn::Endpoint::client("0.0.0.0:0".parse().unwrap()).unwrap();
    let _stalled_conn = stalled_ep
        .connect_with(client_cfg, addr, "zerocast.local")
        .unwrap()
        .await
        .unwrap();

    // Legitimate client must still authenticate quickly without waiting for the stalled peer.
    let legit = tokio::time::timeout(
        Duration::from_secs(3),
        QuicClient::connect_and_authenticate(
            addr,
            "dos-key",
            "pw-dos",
            ClientRole::Control,
            "legit",
            TofuStore::in_memory(),
            true,
        ),
    )
    .await
    .expect("legit client must not be blocked by hung peer")
    .expect("legit client auth should succeed");

    // Keep server-side connection alive until legit client completes AuthOk.
    let server_conn = ok_rx.await.expect("server should accept legit client");
    assert_eq!(server_conn.session.session_token, legit.session.session_token);
    legit.connection.close(0u32.into(), b"done");
    server.close();
    let _ = tokio::time::timeout(Duration::from_secs(1), accept_loop).await;
}

#[tokio::test]
async fn brute_force_triggers_ip_backoff() {
    let id = ServerIdentity::generate("bf-server").unwrap();
    let server = Arc::new(
        QuicServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &id,
            "bf-server",
            "real-pw",
            27801,
            test_monitors(),
        )
        .unwrap(),
    );
    let addr = server.local_addr().unwrap();

    let accept_s = server.clone();
    let accept_loop = tokio::spawn(async move {
        let mut results = Vec::new();
        for _ in 0..4 {
            results.push(accept_s.accept_authenticated().await.err().map(|e| e.to_string()));
        }
        results
    });

    for _ in 0..3 {
        let res = QuicClient::connect_and_authenticate(
            addr,
            "bf-key",
            "bad-pw",
            ClientRole::Control,
            "attacker",
            TofuStore::in_memory(),
            true,
        )
        .await;
        assert!(matches!(res, Err(NetError::AuthRejected(_))));
    }

    // 4th attempt should be refused immediately by IP backoff even with the real password.
    let blocked = QuicClient::connect_and_authenticate(
        addr,
        "bf-key",
        "real-pw",
        ClientRole::Control,
        "attacker",
        TofuStore::in_memory(),
        true,
    )
    .await;
    assert!(blocked.is_err());

    let errs = accept_loop.await.unwrap();
    assert!(
        errs[3]
            .as_deref()
            .is_some_and(|m| m.contains("too many failed authentication attempts")),
        "expected rate-limit error on 4th attempt, got {errs:?}"
    );
    server.close();
}

#[tokio::test]
async fn quic_capability_flags_decouple_screen_sharing_and_sync() {
    let id = ServerIdentity::generate("sync-only-server").unwrap();
    let server = Arc::new(
        QuicServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &id,
            "sync-only-server",
            "pw",
            27801,
            test_monitors(),
        )
        .unwrap(),
    );
    server.set_capabilities(false, true);
    let addr = server.local_addr().unwrap();

    let server_accept = server.clone();
    let accept_task = tokio::spawn(async move {
        let r1 = server_accept.accept_authenticated().await;
        let r2 = server_accept.accept_authenticated().await;
        let r3 = server_accept.accept_authenticated().await;
        (r1.is_err(), r2.is_err(), r3)
    });

    let tofu = TofuStore::in_memory();
    let ctrl_err = QuicClient::connect_and_authenticate(
        addr,
        "sync-only",
        "pw",
        ClientRole::Control,
        "viewer",
        tofu.clone(),
        true,
    )
    .await
    .err()
    .expect("Control role must be rejected when screen sharing is disabled");
    assert!(matches!(ctrl_err, NetError::AuthRejected(_)));

    let obs_err = QuicClient::connect_and_authenticate(
        addr,
        "sync-only",
        "pw",
        ClientRole::ObsViewOnly,
        "obs",
        tofu.clone(),
        true,
    )
    .await
    .err()
    .expect("ObsViewOnly role must be rejected when screen sharing is disabled");
    assert!(matches!(obs_err, NetError::AuthRejected(_)));

    let sync_ok = QuicClient::connect_and_authenticate(
        addr,
        "sync-only",
        "pw",
        ClientRole::FileSync,
        "sync-peer",
        tofu,
        true,
    )
    .await
    .expect("FileSync role must succeed when file sync is enabled");
    let (r1, r2, r3) = accept_task.await.unwrap();
    assert!(r1 && r2 && r3.is_ok());
    sync_ok.connection.close(0u32.into(), b"done");
    server.close();
}

#[tokio::test]
async fn udp_aead_roundtrip_rtt_and_fec_recovery() {
    let id = ServerIdentity::generate("media-server").unwrap();
    let server_udp = Arc::new(UdpTransport::bind("127.0.0.1:0".parse().unwrap()).await.unwrap());
    let client_udp = Arc::new(UdpTransport::bind("127.0.0.1:0".parse().unwrap()).await.unwrap());

    let server = Arc::new(
        QuicServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &id,
            "media-server",
            "pw123",
            server_udp.local_addr().unwrap().port(),
            test_monitors(),
        )
        .unwrap(),
    );

    let server_accept = server.clone();
    let accept_task = tokio::spawn(async move { server_accept.accept_authenticated().await.unwrap() });

    let client = QuicClient::connect_and_authenticate(
        server.local_addr().unwrap(),
        "media-server",
        "pw123",
        ClientRole::Control,
        "viewer",
        TofuStore::in_memory(),
        true,
    )
    .await
    .unwrap();
    let server_conn = accept_task.await.unwrap();

    let token = client.session.session_token;
    let server_state = Arc::new(UdpSessionState::new_server(
        token,
        &server_conn.session.udp_keys,
        None,
    ));
    let client_state = Arc::new(UdpSessionState::new_client(
        token,
        &client.session.udp_keys,
        server_udp.local_addr().unwrap(),
    ));
    server_udp.register_session(server_state.clone());
    client_udp.register_session(client_state.clone());

    // Hole punch + RTT ping/pong.
    client_udp
        .send_feedback(token, &FeedbackPayload::ClientHelloHolePunch)
        .await
        .unwrap();
    let (hdr, payload, _) = server_udp.recv_packet().await.unwrap();
    assert_eq!(hdr.packet_type, UdpPacketType::Feedback);
    assert!(matches!(
        postcard::from_bytes::<FeedbackPayload>(&payload).unwrap(),
        FeedbackPayload::ClientHelloHolePunch
    ));
    assert_eq!(
        server_state.remote_addr(),
        Some(client_udp.local_addr().unwrap())
    );

    let t0 = Instant::now();
    client_udp
        .send_feedback(token, &FeedbackPayload::Ping { sent_us: 12345 })
        .await
        .unwrap();
    let (hdr, payload, _) = server_udp.recv_packet().await.unwrap();
    assert_eq!(hdr.packet_type, UdpPacketType::Feedback);
    if let FeedbackPayload::Ping { sent_us } = postcard::from_bytes(&payload).unwrap() {
        server_udp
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

    let server_udp_tx = server_udp.clone();
    let tx_frames = expected_frames.clone();
    let sender_task = tokio::spawn(async move {
        for (frame_id, bytes) in tx_frames {
            server_udp_tx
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
    server.close();
}

#[tokio::test]
async fn mdns_advertise_and_discover() {
    let unique_name = format!("zerocast-test-{}", std::process::id());
    let browser = MdnsBrowser::start().unwrap();
    let mut rx = browser.subscribe();

    let advertiser =
        MdnsAdvertiser::register(&unique_name, 27899, "0123456789abcdef", 2, false, true).unwrap();

    let found = tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            if let Some(hit) = rx
                .borrow()
                .iter()
                .find(|h| h.server_name == unique_name)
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
    .expect("mDNS server should be discovered within 6 seconds");

    assert_eq!(found.port, 27899);
    assert_eq!(found.cert_fp_prefix, "0123456789abcdef");
    assert_eq!(found.monitors, 2);
    assert_eq!(found.protocol_ver, zerocast_protocol::PROTOCOL_VERSION);
    assert!(!found.screen_sharing);
    assert!(found.file_sync);

    advertiser.shutdown();
    browser.shutdown();
}

#[tokio::test]
async fn qos_bandwidth_governor_idle_active_and_backoff() {
    let gov = Arc::new(BandwidthGovernor::new(1_000_000, 250_000)); // 1 Mbps active, 250 kbps floor
    assert_eq!(gov.effective_limit_bps(), None);

    // Idle must be uncapped (< 50ms for 5MB).
    let t_idle = Instant::now();
    gov.acquire(5_000_000).await;
    assert!(t_idle.elapsed() < Duration::from_millis(50));

    // Active stream throttles rate and RAII guard cleans up automatically.
    let guard = gov.track_active_stream();
    assert_eq!(gov.active_streams(), 1);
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

    drop(guard);
    assert_eq!(gov.active_streams(), 0);
    assert_eq!(gov.effective_limit_bps(), None);
}

#[tokio::test]
async fn quic_separate_screen_and_sync_passwords_and_live_update() {
    let id = ServerIdentity::generate("dual-pw-server").unwrap();
    let server = Arc::new(
        QuicServer::bind_with_passwords(
            "127.0.0.1:0".parse().unwrap(),
            &id,
            "dual-pw-server",
            "screen-secret",
            "sync-secret",
            27801,
            test_monitors(),
        )
        .unwrap(),
    );
    let addr = server.local_addr().unwrap();

    let server_accept = server.clone();
    let accept_task = tokio::spawn(async move {
        let mut kept = Vec::new();
        let mut results = Vec::new();
        for _ in 0..8 {
            match server_accept.accept_authenticated().await {
                Ok(conn) => {
                    results.push(true);
                    kept.push(conn);
                }
                Err(_) => results.push(false),
            }
        }
        (results, kept)
    });

    let tofu = TofuStore::in_memory();

    // 1) Control & ObsViewOnly accept screen-secret, reject sync-secret.
    let ctrl_ok = QuicClient::connect_and_authenticate(
        addr,
        "dual-pw",
        "screen-secret",
        ClientRole::Control,
        "ctrl-ok",
        tofu.clone(),
        true,
    )
    .await
    .expect("Control should accept screen-secret");
    ctrl_ok.connection.close(0u32.into(), b"done");

    let ctrl_bad = QuicClient::connect_and_authenticate(
        addr,
        "dual-pw",
        "sync-secret",
        ClientRole::Control,
        "ctrl-bad",
        tofu.clone(),
        true,
    )
    .await
    .err()
    .expect("Control must reject sync-secret");
    match &ctrl_bad {
        NetError::AuthRejected(msg) => assert!(msg.contains("screen sharing password"), "{msg}"),
        other => panic!("expected AuthRejected, got {other:?}"),
    }

    let obs_ok = QuicClient::connect_and_authenticate(
        addr,
        "dual-pw",
        "screen-secret",
        ClientRole::ObsViewOnly,
        "obs-ok",
        tofu.clone(),
        true,
    )
    .await
    .expect("ObsViewOnly should accept screen-secret");
    obs_ok.connection.close(0u32.into(), b"done");

    // 2) FileSync accepts sync-secret, rejects screen-secret.
    let sync_bad = QuicClient::connect_and_authenticate(
        addr,
        "dual-pw",
        "screen-secret",
        ClientRole::FileSync,
        "sync-bad",
        tofu.clone(),
        true,
    )
    .await
    .err()
    .expect("FileSync must reject screen-secret");
    match &sync_bad {
        NetError::AuthRejected(msg) => assert!(msg.contains("file sync password"), "{msg}"),
        other => panic!("expected AuthRejected, got {other:?}"),
    }

    let sync_ok = QuicClient::connect_and_authenticate(
        addr,
        "dual-pw",
        "sync-secret",
        ClientRole::FileSync,
        "sync-ok",
        tofu.clone(),
        true,
    )
    .await
    .expect("FileSync should accept sync-secret");
    sync_ok.connection.close(0u32.into(), b"done");

    // 3) Live password rotation affects subsequent connections immediately.
    server.set_passwords("screen-secret-v2", "sync-secret-v2");

    let ctrl_old_err = QuicClient::connect_and_authenticate(
        addr,
        "dual-pw",
        "screen-secret",
        ClientRole::Control,
        "ctrl-old",
        tofu.clone(),
        true,
    )
    .await
    .err()
    .expect("old screen password must fail after live update");
    assert!(matches!(ctrl_old_err, NetError::AuthRejected(_)));

    let ctrl_v2_ok = QuicClient::connect_and_authenticate(
        addr,
        "dual-pw",
        "screen-secret-v2",
        ClientRole::Control,
        "ctrl-v2",
        tofu.clone(),
        true,
    )
    .await
    .expect("new screen password should succeed");
    ctrl_v2_ok.connection.close(0u32.into(), b"done");

    let sync_v2_ok = QuicClient::connect_and_authenticate(
        addr,
        "dual-pw",
        "sync-secret-v2",
        ClientRole::FileSync,
        "sync-v2",
        tofu,
        true,
    )
    .await
    .expect("new sync password should succeed");
    sync_v2_ok.connection.close(0u32.into(), b"done");

    let (results, _kept) = accept_task.await.unwrap();
    assert_eq!(results, vec![true, false, true, false, true, false, true, true]);
    server.close();
}

#[test]
fn mdns_browser_starts_and_stops_without_tokio_runtime() {
    let browser = MdnsBrowser::start().expect("MdnsBrowser::start should not require Tokio");
    let _ = browser.snapshot();
    browser.shutdown();
}
