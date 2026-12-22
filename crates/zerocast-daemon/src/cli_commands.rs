use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use parking_lot::RwLock;
use zerocast_net::{
    BandwidthGovernor, MdnsBrowser, QuicClient, ServerIdentity, TofuStore, UdpSessionState,
    UdpTransport, send_ipc_request,
};
use zerocast_protocol::{
    ClientRole, DaemonTransferSummary, FeedbackPayload, IPC_PIPE_NAME, IpcRequest, UdpPacketType,
};
use zerocast_sync::{FolderSyncEngine, SyncFolderConfig, SyncIndex, SyncMode, send_file_resumable};

use crate::{SyncPeerPool, default_server_name, now_micros, upsert_daemon_transfer};

pub(crate) async fn run_discover(timeout_secs: u64) -> Result<()> {
    let browser = MdnsBrowser::start()?;
    tokio::time::sleep(Duration::from_secs(timeout_secs)).await;
    let servers = browser.snapshot();
    if servers.is_empty() {
        println!("No ZeroCast servers discovered within {timeout_secs}s.");
    } else {
        for srv in servers {
            println!(
                "{} | addrs={:?} | port={} | fp={} | monitors={} | screen={} | sync={} | ver={}",
                srv.server_name,
                srv.addresses,
                srv.port,
                srv.cert_fp_prefix,
                srv.monitors,
                srv.screen_sharing,
                srv.file_sync,
                srv.protocol_ver
            );
        }
    }
    browser.shutdown();
    Ok(())
}

pub(crate) async fn run_ping(addr: SocketAddr, password: String, count: u32) -> Result<()> {
    let config_dir = ServerIdentity::default_config_dir()?;
    let store = TofuStore::open(config_dir.join("known_servers.json"))?;
    let server_key = addr.to_string();

    let client = QuicClient::connect_and_authenticate(
        addr,
        &server_key,
        &password,
        ClientRole::Control,
        "zerocast-cli",
        store,
        true,
    )
    .await
    .context("QUIC PSK authentication failed")?;

    let udp_remote = SocketAddr::new(addr.ip(), client.session.server_udp_port);
    let bind_addr: SocketAddr = if addr.is_ipv6() {
        "[::]:0".parse()?
    } else {
        "0.0.0.0:0".parse()?
    };
    let udp = UdpTransport::bind(bind_addr).await?;
    let session_state = Arc::new(UdpSessionState::new_client(
        client.session.session_token,
        &client.session.udp_keys,
        udp_remote,
    ));
    udp.register_session(session_state);

    udp.send_feedback(
        client.session.session_token,
        &FeedbackPayload::ClientHelloHolePunch,
    )
    .await?;

    let epoch = Instant::now();
    for seq in 0..count {
        let sent_us = epoch.elapsed().as_micros() as u64;
        udp.send_feedback(
            client.session.session_token,
            &FeedbackPayload::Ping { sent_us },
        )
        .await?;

        let deadline = tokio::time::sleep(Duration::from_secs(2));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => {
                    println!("seq={seq}: timeout");
                    break;
                }
                pkt = udp.recv_packet() => {
                    let (header, payload, _) = pkt?;
                    if header.packet_type == UdpPacketType::Feedback
                        && let Ok(FeedbackPayload::Pong { echoed_sent_us, .. }) =
                            postcard::from_bytes::<FeedbackPayload>(&payload)
                        && echoed_sent_us == sent_us
                    {
                        let rtt_ms = (epoch.elapsed().as_micros() as u64 - sent_us) as f64 / 1000.0;
                        println!("seq={seq} from={udp_remote} rtt={rtt_ms:.3} ms");
                        break;
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    client.connection.close(0u32.into(), b"done");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_file_resumable_tracked(
    peer_pool: Arc<SyncPeerPool>,
    addr: SocketAddr,
    password: String,
    file: PathBuf,
    transfer_id: String,
    peer_addr: String,
    governor: Arc<BandwidthGovernor>,
    transfers: Arc<RwLock<Vec<DaemonTransferSummary>>>,
) -> Result<()> {
    let client = peer_pool
        .connect_adhoc(addr, &password, &default_server_name())
        .await
        .map_err(|e| anyhow::anyhow!(e))?;

    let prog = send_file_resumable(&client.connection, &file, &transfer_id, &governor, |p| {
        upsert_daemon_transfer(
            &transfers,
            DaemonTransferSummary {
                transfer_id: p.transfer_id.clone(),
                peer_addr: peer_addr.clone(),
                file_name: p.file_name.clone(),
                direction: "send".to_string(),
                transferred_bytes: p.transferred_bytes,
                total_bytes: p.total_bytes,
                done: false,
                error: None,
            },
        );
    })
    .await?;

    upsert_daemon_transfer(
        &transfers,
        DaemonTransferSummary {
            transfer_id,
            peer_addr,
            file_name: prog.file_name,
            direction: "send".to_string(),
            transferred_bytes: prog.total_bytes,
            total_bytes: prog.total_bytes,
            done: true,
            error: None,
        },
    );
    client.connection.close(0u32.into(), b"done");
    Ok(())
}

pub(crate) async fn run_send_file(addr: SocketAddr, password: String, file: PathBuf) -> Result<()> {
    let config_dir = ServerIdentity::default_config_dir()?;
    let store = TofuStore::open(config_dir.join("known_servers.json"))?;
    let client = QuicClient::connect_and_authenticate(
        addr,
        &addr.to_string(),
        &password,
        ClientRole::FileSync,
        "zerocast-cli-send",
        store,
        true,
    )
    .await?;

    let tid = format!("tx-{}", now_micros());
    let gov = Arc::new(BandwidthGovernor::default());
    let progress = send_file_resumable(&client.connection, &file, &tid, &gov, |p| {
        println!(
            "Sending {} ({}/{}) bytes={}/{}",
            p.file_name, p.chunks_sent, p.total_chunks, p.transferred_bytes, p.total_bytes
        );
    })
    .await?;
    println!(
        "Transfer complete: {} ({} bytes)",
        progress.file_name, progress.total_bytes
    );
    client.connection.close(0u32.into(), b"done");
    Ok(())
}

pub(crate) async fn run_sync_once(
    addr: SocketAddr,
    password: String,
    folder_id: String,
    dir: PathBuf,
    mode: String,
) -> Result<()> {
    let config_dir = ServerIdentity::default_config_dir()?;
    let store = TofuStore::open(config_dir.join("known_servers.json"))?;
    let index = Arc::new(SyncIndex::open(&config_dir.join("cli_sync_index.db"))?);
    let client_name = default_server_name();
    let client = QuicClient::connect_and_authenticate(
        addr,
        &addr.to_string(),
        &password,
        ClientRole::FileSync,
        &client_name,
        store,
        true,
    )
    .await?;

    let engine = FolderSyncEngine::new(
        SyncFolderConfig {
            folder_id,
            root_dir: dir,
            mode: SyncMode::parse(&mode),
            peer_name: client_name,
        },
        index,
    )?;
    let gov = Arc::new(BandwidthGovernor::default());
    let stats = engine
        .sync_as_initiator_for_peer(&client.connection, &client.session.peer_name, &gov)
        .await?;
    println!(
        "Sync complete: downloaded={}, uploaded={}, deleted={}, conflicts={}, chunks={}",
        stats.downloaded_files,
        stats.uploaded_files,
        stats.deleted_files,
        stats.conflicts,
        stats.chunks_transferred
    );
    client.connection.close(0u32.into(), b"done");
    Ok(())
}

pub(crate) async fn run_status() -> Result<()> {
    let resp = send_ipc_request(IPC_PIPE_NAME, &IpcRequest::GetStatus).await?;
    println!("{resp:?}");
    Ok(())
}
