use std::{
    fs::OpenOptions,
    io::Write,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use zerocast_net::{
    BandwidthGovernor, HostIdentity, IpcPipeServer, QuicClient, QuicHost, TofuStore,
    send_ipc_request,
};
use zerocast_protocol::{ClientRole, IpcRequest, IpcResponse};
use zerocast_sync::{
    DEFAULT_CHUNK_SIZE, FolderSyncEngine, SYNC_STREAM_MAGIC, SyncFolderConfig, SyncIndex,
    SyncMessage, SyncMode, TRANSFER_STREAM_MAGIC, receive_file_resumable, send_file_resumable,
    wire::recv_sync_frame,
};
use rand::{Rng, SeedableRng, rngs::StdRng};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

async fn setup_quic_pair(
    role: ClientRole,
) -> (
    Arc<QuicHost>,
    zerocast_net::HostConnection,
    zerocast_net::ClientConnection,
) {
    let id = HostIdentity::generate("sync-test-host").unwrap();
    let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let host = Arc::new(QuicHost::bind(bind, &id, "sync-host", "sync-pw", 27801, vec![]).unwrap());
    let addr = host.local_addr().unwrap();

    let host_c = host.clone();
    let accept = tokio::spawn(async move { host_c.accept_authenticated().await.unwrap() });

    let client = QuicClient::connect_and_authenticate(
        addr,
        "sync-host",
        "sync-pw",
        role,
        "sync-peer",
        TofuStore::in_memory(),
        true,
    )
    .await
    .unwrap();

    let host_conn = accept.await.unwrap();
    (host, host_conn, client)
}

async fn run_one_sync_round(
    initiator: &FolderSyncEngine,
    responder: Arc<FolderSyncEngine>,
    host_qconn: &quinn::Connection,
    client_qconn: &quinn::Connection,
    gov: &Arc<BandwidthGovernor>,
) -> zerocast_sync::SyncStats {
    let q_resp = host_qconn.clone();
    let gov_r = gov.clone();
    let resp_task = tokio::spawn(async move {
        let (mut s, mut r) = q_resp.accept_bi().await.unwrap();
        let mut magic = [0u8; 1];
        r.read_exact(&mut magic).await.unwrap();
        assert_eq!(magic[0], SYNC_STREAM_MAGIC);
        let SyncMessage::Hello {
            peer_name, mode, ..
        } = recv_sync_frame::<SyncMessage>(&mut r).await.unwrap()
        else {
            panic!("expected Hello");
        };
        responder
            .handle_sync_responder(&mut s, &mut r, &peer_name, mode, &gov_r)
            .await
            .unwrap()
    });

    let init_stats = initiator.sync_as_initiator(client_qconn, gov).await.unwrap();
    let _resp_stats = resp_task.await.unwrap();
    init_stats
}

#[tokio::test]
async fn two_peer_folder_sync_crud_rename_ignore_and_offline_delta() {
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    let idx_a = Arc::new(SyncIndex::open_in_memory().unwrap());
    let idx_b = Arc::new(SyncIndex::open_in_memory().unwrap());

    let engine_a = FolderSyncEngine::new(
        SyncFolderConfig {
            folder_id: "proj".into(),
            root_dir: dir_a.path().to_path_buf(),
            mode: SyncMode::TwoWay,
            peer_name: "peer-a".into(),
        },
        idx_a,
    )
    .unwrap();
    let engine_b = Arc::new(
        FolderSyncEngine::new(
            SyncFolderConfig {
                folder_id: "proj".into(),
                root_dir: dir_b.path().to_path_buf(),
                mode: SyncMode::TwoWay,
                peer_name: "peer-b".into(),
            },
            idx_b,
        )
        .unwrap(),
    );

    let (host, hconn, cconn) = setup_quic_pair(ClientRole::FileSync).await;
    let gov = Arc::new(BandwidthGovernor::default());

    // 1. Create 1.5 MiB file (3 x 512 KiB chunks) + .zerocastignore + ignored file.
    std::fs::write(dir_a.path().join(".zerocastignore"), "*.log\n").unwrap();
    std::fs::write(dir_a.path().join("debug.log"), b"ignored-log-data").unwrap();

    let mut rng = StdRng::seed_from_u64(101);
    let mut big_bytes: Vec<u8> = (0..(DEFAULT_CHUNK_SIZE * 3)).map(|_| rng.r#gen()).collect();
    std::fs::write(dir_a.path().join("big.bin"), &big_bytes).unwrap();
    std::fs::write(dir_a.path().join("hello.txt"), b"v1-hello").unwrap();

    run_one_sync_round(&engine_a, engine_b.clone(), &hconn.connection, &cconn.connection, &gov).await;

    assert_eq!(std::fs::read(dir_b.path().join("big.bin")).unwrap(), big_bytes);
    assert_eq!(std::fs::read(dir_b.path().join("hello.txt")).unwrap(), b"v1-hello");
    assert!(!dir_b.path().join("debug.log").exists());

    // 2. Modify ONLY chunk #1 (middle 512 KiB) of big.bin while offline -> verify delta transfers only 1 chunk!
    for b in &mut big_bytes[DEFAULT_CHUNK_SIZE..DEFAULT_CHUNK_SIZE + 128] {
        *b ^= 0xFF;
    }
    std::fs::write(dir_b.path().join("big.bin"), &big_bytes).unwrap();
    // Ensure mtime/content change is picked up cleanly.
    let delta_stats =
        run_one_sync_round(&engine_a, engine_b.clone(), &hconn.connection, &cconn.connection, &gov).await;
    assert_eq!(delta_stats.chunks_transferred, 1, "expected 1-chunk delta, got {}", delta_stats.chunks_transferred);
    assert_eq!(std::fs::read(dir_a.path().join("big.bin")).unwrap(), big_bytes);

    // 3. Rename hello.txt -> renamed.txt on A and delete big.bin on B.
    std::fs::rename(dir_a.path().join("hello.txt"), dir_a.path().join("renamed.txt")).unwrap();
    std::fs::remove_file(dir_b.path().join("big.bin")).unwrap();

    run_one_sync_round(&engine_a, engine_b.clone(), &hconn.connection, &cconn.connection, &gov).await;
    assert!(!dir_b.path().join("hello.txt").exists());
    assert_eq!(std::fs::read(dir_b.path().join("renamed.txt")).unwrap(), b"v1-hello");
    assert!(!dir_a.path().join("big.bin").exists());

    cconn.connection.close(0u32.into(), b"done");
    host.close();
}

#[tokio::test]
async fn simultaneous_edit_creates_sync_conflict_copy() {
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    let idx_a = Arc::new(SyncIndex::open_in_memory().unwrap());
    let idx_b = Arc::new(SyncIndex::open_in_memory().unwrap());

    let engine_a = FolderSyncEngine::new(
        SyncFolderConfig {
            folder_id: "notes".into(),
            root_dir: dir_a.path().to_path_buf(),
            mode: SyncMode::TwoWay,
            peer_name: "peer-a".into(),
        },
        idx_a,
    )
    .unwrap();
    let engine_b = Arc::new(
        FolderSyncEngine::new(
            SyncFolderConfig {
                folder_id: "notes".into(),
                root_dir: dir_b.path().to_path_buf(),
                mode: SyncMode::TwoWay,
                peer_name: "peer-b".into(),
            },
            idx_b,
        )
        .unwrap(),
    );

    let (host, hconn, cconn) = setup_quic_pair(ClientRole::FileSync).await;
    let gov = Arc::new(BandwidthGovernor::default());

    // Initial convergence.
    std::fs::write(dir_a.path().join("notes.txt"), b"shared-base").unwrap();
    run_one_sync_round(&engine_a, engine_b.clone(), &hconn.connection, &cconn.connection, &gov).await;
    assert_eq!(std::fs::read(dir_b.path().join("notes.txt")).unwrap(), b"shared-base");

    // Divergent edits on both peers.
    std::fs::write(dir_a.path().join("notes.txt"), b"local-edit-from-A").unwrap();
    std::fs::write(dir_b.path().join("notes.txt"), b"remote-edit-from-B").unwrap();

    let stats =
        run_one_sync_round(&engine_a, engine_b.clone(), &hconn.connection, &cconn.connection, &gov).await;
    assert_eq!(stats.conflicts, 1);
    assert_eq!(
        std::fs::read(dir_a.path().join("notes.txt")).unwrap(),
        b"local-edit-from-A"
    );

    let conflict_files: Vec<_> = std::fs::read_dir(dir_a.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("notes.sync-conflict-")
        })
        .collect();
    assert_eq!(conflict_files.len(), 1);
    assert_eq!(
        std::fs::read(conflict_files[0].path()).unwrap(),
        b"remote-edit-from-B"
    );

    cconn.connection.close(0u32.into(), b"done");
    host.close();
}

#[tokio::test]
async fn interrupted_transfer_resumes_with_blake3_verify() {
    let src_dir = TempDir::new().unwrap();
    let dst_dir = TempDir::new().unwrap();

    let mut rng = StdRng::seed_from_u64(999);
    // 16 MiB = 32 x 512 KiB chunks.
    let total_len = 32 * DEFAULT_CHUNK_SIZE;
    let payload: Vec<u8> = (0..total_len).map(|_| rng.r#gen()).collect();
    let src_file = src_dir.path().join("archive.bin");
    std::fs::write(&src_file, &payload).unwrap();

    // Pre-seed the first 10 chunks into `.zerocast.part` to simulate an interrupted transfer.
    let part_path = dst_dir.path().join("archive.bin.zerocast.part");
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&part_path)
            .unwrap();
        f.write_all(&payload[..10 * DEFAULT_CHUNK_SIZE]).unwrap();
    }

    let (host, hconn, cconn) = setup_quic_pair(ClientRole::FileSync).await;
    let gov = Arc::new(BandwidthGovernor::default());

    let hq = hconn.connection.clone();
    let dst_path_c = dst_dir.path().to_path_buf();
    let gov_r = gov.clone();
    let rx_task = tokio::spawn(async move {
        let (mut s, mut r) = hq.accept_bi().await.unwrap();
        let mut magic = [0u8; 1];
        r.read_exact(&mut magic).await.unwrap();
        assert_eq!(magic[0], TRANSFER_STREAM_MAGIC);
        receive_file_resumable(&mut s, &mut r, &dst_path_c, &gov_r)
            .await
            .unwrap()
    });

    let prog = send_file_resumable(&cconn.connection, &src_file, "resume-1", &gov, |_| {})
        .await
        .unwrap();
    let (final_path, chunks_received) = rx_task.await.unwrap();

    assert_eq!(prog.chunks_sent, 22);
    assert_eq!(chunks_received, 22);
    assert!(!part_path.exists());
    assert_eq!(
        blake3::hash(&std::fs::read(&final_path).unwrap()),
        blake3::hash(&payload)
    );

    cconn.connection.close(0u32.into(), b"done");
    host.close();
}

#[tokio::test]
async fn qos_governor_throttles_sync_during_active_stream() {
    let src_dir = TempDir::new().unwrap();
    let dst_dir = TempDir::new().unwrap();

    // 512 KiB file
    let payload = vec![0x5Au8; DEFAULT_CHUNK_SIZE];
    let src_file = src_dir.path().join("qos_probe.bin");
    std::fs::write(&src_file, &payload).unwrap();

    let (host, hconn, cconn) = setup_quic_pair(ClientRole::FileSync).await;
    let gov = Arc::new(BandwidthGovernor::new(1_000_000, 250_000)); // 1 Mbps active cap

    // Drain initial burst token allowance, then measure active-stream transfer time.
    gov.add_active_stream();
    gov.acquire(128 * 1024).await;

    let hq = hconn.connection.clone();
    let dst_c = dst_dir.path().to_path_buf();
    let gov_r = gov.clone();
    let rx_throttled = tokio::spawn(async move {
        let (mut s, mut r) = hq.accept_bi().await.unwrap();
        let mut magic = [0u8; 1];
        r.read_exact(&mut magic).await.unwrap();
        receive_file_resumable(&mut s, &mut r, &dst_c, &gov_r)
            .await
            .unwrap()
    });

    let t_active = Instant::now();
    send_file_resumable(&cconn.connection, &src_file, "qos-1", &gov, |_| {})
        .await
        .unwrap();
    let active_dur = t_active.elapsed();
    let _ = rx_throttled.await.unwrap();

    assert!(
        active_dur >= Duration::from_millis(250),
        "expected active stream to throttle 512 KiB transfer >= 250ms, got {active_dur:?}"
    );

    // Drop active stream -> transfer must return to uncapped LAN speed (< 200ms).
    gov.remove_active_stream();
    std::fs::remove_file(dst_dir.path().join("qos_probe.bin")).unwrap();

    let hq2 = hconn.connection.clone();
    let dst_c2 = dst_dir.path().to_path_buf();
    let gov_r2 = gov.clone();
    let rx_idle = tokio::spawn(async move {
        let (mut s, mut r) = hq2.accept_bi().await.unwrap();
        let mut magic = [0u8; 1];
        r.read_exact(&mut magic).await.unwrap();
        receive_file_resumable(&mut s, &mut r, &dst_c2, &gov_r2)
            .await
            .unwrap()
    });

    let t_idle = Instant::now();
    send_file_resumable(&cconn.connection, &src_file, "qos-2", &gov, |_| {})
        .await
        .unwrap();
    let idle_dur = t_idle.elapsed();
    let _ = rx_idle.await.unwrap();

    assert!(
        idle_dur < Duration::from_millis(250),
        "expected uncapped idle transfer < 250ms, got {idle_dur:?}"
    );

    cconn.connection.close(0u32.into(), b"done");
    host.close();
}

#[tokio::test]
async fn named_pipe_ipc_roundtrip() {
    let pipe_name = format!(r"\\.\pipe\zerocast-ipc-test-{}", std::process::id());
    let cancel = CancellationToken::new();
    let handler = Arc::new(|req: IpcRequest| async move {
        match req {
            IpcRequest::GetStatus => IpcResponse::Status {
                host_name: "TestHost".into(),
                quic_port: 27800,
                active_streams: 2,
                qos_limit_bps: Some(10_000_000),
                sync_folders: 1,
            },
            _ => IpcResponse::Ok {
                message: "ok".into(),
            },
        }
    });

    let server_task = tokio::spawn(IpcPipeServer::run(
        pipe_name.clone(),
        handler,
        cancel.clone(),
    ));

    // Give server a moment to create the first pipe instance.
    tokio::time::sleep(Duration::from_millis(40)).await;
    let resp = send_ipc_request(&pipe_name, &IpcRequest::GetStatus)
        .await
        .unwrap();
    assert_eq!(
        resp,
        IpcResponse::Status {
            host_name: "TestHost".into(),
            quic_port: 27800,
            active_streams: 2,
            qos_limit_bps: Some(10_000_000),
            sync_folders: 1,
        }
    );

    cancel.cancel();
    let _ = server_task.await;
}
