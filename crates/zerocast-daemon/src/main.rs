mod service;

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use zerocast_input::{ClipboardWatcher, InputInjector, Win32InputInjector, decode_input_event};
use zerocast_media::{MediaFanoutBroker, enumerate_monitors};
use zerocast_net::{
    BandwidthGovernor, HostIdentity, IpcPipeServer, MdnsAdvertiser, MdnsBrowser, QuicClient,
    QuicHost, TofuStore, UdpSessionState, UdpTransport, recv_control_frame, send_control_frame,
    send_ipc_request,
};
use zerocast_protocol::{
    AudioOpusHeader, ClientRole, ControlMessage, DEFAULT_QUIC_PORT, DEFAULT_UDP_PORT,
    FeedbackPayload, IPC_PIPE_NAME, IpcRequest, IpcResponse, MonitorInfo, StreamConfig,
    SyncFolderSummary, UdpPacketType, cert_fingerprint_prefix_hex,
};
use zerocast_sync::{
    FolderSyncEngine, SYNC_STREAM_MAGIC, SyncFolderConfig, SyncIndex, SyncMessage, SyncMode,
    TRANSFER_STREAM_MAGIC, receive_file_resumable, send_file_resumable,
    wire::recv_sync_frame,
};
use parking_lot::RwLock;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

#[derive(Parser)]
#[command(
    name = "zerocast-daemon",
    about = "ZeroCast background host daemon (Media, Input, Sync, QoS, Named Pipe IPC)"
)]
struct Cli {
    /// Run in user-session daemon mode (alias for `host` with defaults).
    #[arg(long, global = true)]
    user_daemon: bool,

    /// Run under Windows Service Control Manager (Session-0 Service).
    #[arg(long, global = true)]
    service: bool,

    /// Run as interactive Session-1 Desktop Agent spawned by the Session-0 Service.
    #[arg(long, global = true)]
    desktop_agent: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the ZeroCast Host QUIC/UDP listener, media fan-out, sync engine, and IPC pipe.
    Host {
        #[arg(long, default_value_t = SocketAddr::from(([0, 0, 0, 0], DEFAULT_QUIC_PORT)))]
        bind: SocketAddr,
        #[arg(long, default_value_t = DEFAULT_UDP_PORT)]
        udp_port: u16,
        #[arg(long, default_value = "zerocast")]
        password: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        no_mdns: bool,
        #[arg(long)]
        recv_dir: Option<PathBuf>,
    },
    /// Install ZeroCast as a Windows Session-0 Service (requires Administrator).
    InstallService {
        #[arg(long, default_value = "zerocast")]
        password: String,
        #[arg(long, default_value_t = DEFAULT_QUIC_PORT)]
        quic_port: u16,
        #[arg(long, default_value_t = DEFAULT_UDP_PORT)]
        udp_port: u16,
    },
    /// Stop and remove the ZeroCast Windows Service (requires Administrator).
    UninstallService,
    /// Discover ZeroCast Hosts on the local network via mDNS-SD.
    Discover {
        #[arg(long, default_value_t = 3)]
        timeout_secs: u64,
    },
    /// Connect to a ZeroCast Host via QUIC + PSK auth and measure encrypted UDP RTT.
    Ping {
        #[arg(long)]
        addr: SocketAddr,
        #[arg(long)]
        password: String,
        #[arg(long, default_value_t = 5)]
        count: u32,
    },
    /// Send a file to a ZeroCast Host with chunk-level resume and BLAKE3 verification.
    SendFile {
        #[arg(long)]
        addr: SocketAddr,
        #[arg(long)]
        password: String,
        #[arg(long)]
        file: PathBuf,
    },
    /// Run a folder sync pass with a ZeroCast Host.
    Sync {
        #[arg(long)]
        addr: SocketAddr,
        #[arg(long)]
        password: String,
        #[arg(long)]
        folder_id: String,
        #[arg(long)]
        dir: PathBuf,
        #[arg(long, default_value = "two-way")]
        mode: String,
    },
    /// Query status from the locally running ZeroCast daemon over Named Pipe IPC.
    Status,
}

struct SessionMeta {
    role: ClientRole,
    active_monitor: u32,
}

struct RegisteredSyncFolder {
    engine: Arc<FolderSyncEngine>,
    peer_addr: String,
}

fn default_host_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "ZeroCast-Host".to_string())
}

fn default_recv_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Downloads")
        .join("ZeroCast")
}

fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

fn open_rolling_log_file(file_name: &str) -> Option<std::sync::Arc<std::sync::Mutex<std::fs::File>>> {
    let dir = HostIdentity::default_config_dir().ok()?.join("logs");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(file_name);
    let truncate = std::fs::metadata(&path)
        .map(|m| m.len() > 2 * 1024 * 1024)
        .unwrap_or(false);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(!truncate)
        .truncate(truncate)
        .open(path)
        .ok()?;
    Some(std::sync::Arc::new(std::sync::Mutex::new(file)))
}

struct TeeLogWriter(Option<std::sync::Arc<std::sync::Mutex<std::fs::File>>>);

impl std::io::Write for TeeLogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::Write::write(&mut std::io::stderr(), buf);
        if let Some(file) = &self.0
            && let Ok(mut guard) = file.lock()
        {
            let _ = std::io::Write::write_all(&mut *guard, buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = std::io::Write::flush(&mut std::io::stderr());
        if let Some(file) = &self.0
            && let Ok(mut guard) = file.lock()
        {
            let _ = std::io::Write::flush(&mut *guard);
        }
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let log_file = open_rolling_log_file("zerocast-daemon.log");
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .with_ansi(false)
        .with_writer(move || TeeLogWriter(log_file.clone()))
        .init();

    let cli = Cli::parse();
    if cli.desktop_agent {
        return service::run_desktop_agent().await;
    }

    let cmd = match cli.command {
        Some(c) => c,
        None if cli.user_daemon || cli.service => Commands::Host {
            bind: SocketAddr::from(([0, 0, 0, 0], DEFAULT_QUIC_PORT)),
            udp_port: DEFAULT_UDP_PORT,
            password: "zerocast".to_string(),
            name: None,
            no_mdns: false,
            recv_dir: None,
        },
        None => Commands::Host {
            bind: SocketAddr::from(([0, 0, 0, 0], DEFAULT_QUIC_PORT)),
            udp_port: DEFAULT_UDP_PORT,
            password: "zerocast".to_string(),
            name: None,
            no_mdns: false,
            recv_dir: None,
        },
    };

    if cli.service {
        let (bind, udp_port, password, name, no_mdns) = match cmd {
            Commands::Host {
                bind,
                udp_port,
                password,
                name,
                no_mdns,
                ..
            } => (bind, udp_port, password, name, no_mdns),
            _ => (
                SocketAddr::from(([0, 0, 0, 0], DEFAULT_QUIC_PORT)),
                DEFAULT_UDP_PORT,
                "zerocast".to_string(),
                None,
                false,
            ),
        };
        return tokio::task::spawn_blocking(move || {
            service::run_windows_service(service::ServiceLaunchConfig {
                bind,
                udp_port,
                password,
                name,
                no_mdns,
            })
        })
        .await?;
    }

    match cmd {
        Commands::Host {
            bind,
            udp_port,
            password,
            name,
            no_mdns,
            recv_dir,
        } => run_host(bind, udp_port, password, name, no_mdns, recv_dir).await,
        Commands::InstallService {
            password,
            quic_port,
            udp_port,
        } => service::install_service(&password, quic_port, udp_port),
        Commands::UninstallService => service::uninstall_service(),
        Commands::Discover { timeout_secs } => run_discover(timeout_secs).await,
        Commands::Ping {
            addr,
            password,
            count,
        } => run_ping(addr, password, count).await,
        Commands::SendFile {
            addr,
            password,
            file,
        } => run_send_file(addr, password, file).await,
        Commands::Sync {
            addr,
            password,
            folder_id,
            dir,
            mode,
        } => run_sync_once(addr, password, folder_id, dir, mode).await,
        Commands::Status => run_status().await,
    }
}

async fn run_host(
    bind: SocketAddr,
    udp_port: u16,
    password: String,
    name: Option<String>,
    no_mdns: bool,
    recv_dir: Option<PathBuf>,
) -> Result<()> {
    run_host_with_cancel(
        bind,
        udp_port,
        password,
        name,
        no_mdns,
        recv_dir,
        CancellationToken::new(),
    )
    .await
}

pub(crate) async fn run_host_with_cancel(
    bind: SocketAddr,
    udp_port: u16,
    password: String,
    name: Option<String>,
    no_mdns: bool,
    recv_dir: Option<PathBuf>,
    shutdown_cancel: CancellationToken,
) -> Result<()> {
    let host_name = name.unwrap_or_else(default_host_name);
    let config_dir = HostIdentity::default_config_dir()?;
    let identity = HostIdentity::load_or_create(&config_dir, &host_name)?;
    let fp_prefix = cert_fingerprint_prefix_hex(&identity.cert_der);
    let recv_dir = recv_dir.unwrap_or_else(default_recv_dir);
    let sync_index = Arc::new(SyncIndex::open(&config_dir.join("sync_index.db"))?);
    let sync_folders: Arc<RwLock<HashMap<String, RegisteredSyncFolder>>> =
        Arc::new(RwLock::new(HashMap::new()));

    let udp_bind = SocketAddr::new(bind.ip(), udp_port);
    let udp = Arc::new(UdpTransport::bind(udp_bind).await?);
    let actual_udp_port = udp.local_addr()?.port();

    let monitors = match enumerate_monitors() {
        Ok(list) if !list.is_empty() => list,
        _ => vec![MonitorInfo {
            index: 0,
            name: "Primary".to_string(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            is_primary: true,
            origin_x: 0,
            origin_y: 0,
        }],
    };
    let monitor_count = monitors.len() as u32;

    let quic_host = Arc::new(QuicHost::bind(
        bind,
        &identity,
        &host_name,
        password,
        actual_udp_port,
        monitors,
    )?);
    let actual_quic_addr = quic_host.local_addr()?;

    let advertiser = if no_mdns {
        None
    } else {
        Some(MdnsAdvertiser::register(
            &host_name,
            actual_quic_addr.port(),
            &fp_prefix,
            monitor_count,
        )?)
    };

    let fanout = MediaFanoutBroker::new();
    let governor = Arc::new(BandwidthGovernor::default());
    let injector = Arc::new(Win32InputInjector);
    let session_meta: Arc<RwLock<HashMap<u32, SessionMeta>>> =
        Arc::new(RwLock::new(HashMap::new()));

    // Start Named Pipe IPC server for local GUI & CLI control.
    let ipc_host_name = host_name.clone();
    let ipc_quic_port = actual_quic_addr.port();
    let ipc_gov = governor.clone();
    let ipc_folders = sync_folders.clone();
    let ipc_index = sync_index.clone();
    let ipc_cancel = shutdown_cancel.clone();
    let ipc_handler = Arc::new(move |req: IpcRequest| {
        let host_name = ipc_host_name.clone();
        let gov = ipc_gov.clone();
        let folders = ipc_folders.clone();
        let index = ipc_index.clone();
        let cancel = ipc_cancel.clone();
        async move {
            match req {
                IpcRequest::GetStatus => IpcResponse::Status {
                    host_name,
                    quic_port: ipc_quic_port,
                    active_streams: gov.active_streams(),
                    qos_limit_bps: gov.effective_limit_bps(),
                    sync_folders: folders.read().len(),
                },
                IpcRequest::ListSyncFolders => {
                    let list = folders
                        .read()
                        .iter()
                        .map(|(id, f)| {
                            let file_count = index.list_files(id).map_or(0, |v| v.len());
                            SyncFolderSummary {
                                folder_id: id.clone(),
                                root_dir: f.engine.config.root_dir.display().to_string(),
                                mode: f.engine.config.mode.as_str().to_string(),
                                peer_addr: f.peer_addr.clone(),
                                file_count,
                            }
                        })
                        .collect();
                    IpcResponse::SyncFolders(list)
                }
                IpcRequest::AddSyncFolder {
                    folder_id,
                    root_dir,
                    mode,
                    peer_addr,
                    password: _pw,
                } => {
                    let cfg = SyncFolderConfig {
                        folder_id: folder_id.clone(),
                        root_dir: PathBuf::from(root_dir),
                        mode: SyncMode::parse(&mode),
                        peer_name: host_name,
                    };
                    match FolderSyncEngine::new(cfg, index) {
                        Ok(engine) => {
                            let _ = engine.scan_local();
                            folders.write().insert(
                                folder_id.clone(),
                                RegisteredSyncFolder {
                                    engine: Arc::new(engine),
                                    peer_addr,
                                },
                            );
                            IpcResponse::Ok {
                                message: format!("Registered sync folder '{folder_id}'"),
                            }
                        }
                        Err(err) => IpcResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                IpcRequest::RemoveSyncFolder { folder_id } => {
                    folders.write().remove(&folder_id);
                    IpcResponse::Ok {
                        message: format!("Removed sync folder '{folder_id}'"),
                    }
                }
                IpcRequest::TriggerAdHocSend {
                    peer_addr,
                    password,
                    file_path,
                } => {
                    let gov_tx = gov.clone();
                    match peer_addr.parse::<SocketAddr>() {
                        Ok(addr) => {
                            tokio::spawn(async move {
                                let _ = run_send_file_with_gov(
                                    addr,
                                    password,
                                    PathBuf::from(file_path),
                                    gov_tx,
                                )
                                .await;
                            });
                            IpcResponse::Ok {
                                message: "Transfer queued".into(),
                            }
                        }
                        Err(err) => IpcResponse::Error {
                            message: format!("Invalid peer_addr: {err}"),
                        },
                    }
                }
                IpcRequest::ShutdownDaemon => {
                    cancel.cancel();
                    IpcResponse::Ok {
                        message: "Shutting down daemon".into(),
                    }
                }
            }
        }
    });

    let ipc_task = tokio::spawn(IpcPipeServer::run(
        IPC_PIPE_NAME.to_string(),
        ipc_handler,
        shutdown_cancel.clone(),
    ));

    info!(
        %host_name,
        quic = %actual_quic_addr,
        udp_port = actual_udp_port,
        monitors = monitor_count,
        cert_fp = %fp_prefix,
        ipc = IPC_PIPE_NAME,
        "ZeroCast Host listening"
    );

    let udp_rx = udp.clone();
    let fanout_udp = fanout.clone();
    let injector_udp = injector.clone();
    let meta_udp = session_meta.clone();
    let udp_task = tokio::spawn(async move {
        loop {
            match udp_rx.recv_packet().await {
                Ok((header, payload, _src)) => match header.packet_type {
                    UdpPacketType::InputEvent => {
                        let allowed = meta_udp
                            .read()
                            .get(&header.session_token)
                            .is_some_and(|m| m.role == ClientRole::Control);
                        if allowed && let Ok(evt) = decode_input_event(&payload) {
                            let _ = injector_udp.inject(&evt);
                        }
                    }
                    UdpPacketType::Feedback => {
                        if let Ok(fb) = postcard::from_bytes::<FeedbackPayload>(&payload) {
                            match fb {
                                FeedbackPayload::Ping { sent_us } => {
                                    let pong = FeedbackPayload::Pong {
                                        echoed_sent_us: sent_us,
                                        recv_us: now_micros(),
                                    };
                                    let _ = udp_rx.send_feedback(header.session_token, &pong).await;
                                }
                                FeedbackPayload::ClientHelloHolePunch
                                | FeedbackPayload::RequestIdr { .. } => {
                                    if let Some(mon) = meta_udp
                                        .read()
                                        .get(&header.session_token)
                                        .map(|m| m.active_monitor)
                                    {
                                        fanout_udp.request_idr(mon);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                },
                Err(err) => {
                    warn!(?err, "UDP receive error; continuing");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    continue;
                }
            }
        }
    });

    let quic_accept = quic_host.clone();
    let udp_sessions = udp.clone();
    let fanout_accept = fanout.clone();
    let gov_accept = governor.clone();
    let meta_accept = session_meta.clone();
    let folders_accept = sync_folders.clone();
    let recv_dir_accept = recv_dir.clone();
    let accept_task = tokio::spawn(async move {
        loop {
            match quic_accept.accept_authenticated().await {
                Ok(mut conn) => {
                    let token = conn.session.session_token;
                    let role = conn.session.role;
                    let state = Arc::new(UdpSessionState::new_host(
                        token,
                        &conn.session.udp_keys,
                        None,
                    ));
                    udp_sessions.register_session(state);
                    meta_accept.write().insert(
                        token,
                        SessionMeta {
                            role,
                            active_monitor: 0,
                        },
                    );
                    info!(
                        peer = %conn.session.peer_name,
                        ?role,
                        session_token = token,
                        "client session authenticated"
                    );

                    // Spawn concurrent QUIC bi-stream acceptor for File Transfer & Folder Sync.
                    if matches!(role, ClientRole::Control | ClientRole::FileSync) {
                        let qconn = conn.connection.clone();
                        let gov_bi = gov_accept.clone();
                        let folders_bi = folders_accept.clone();
                        let recv_dir_bi = recv_dir_accept.clone();
                        tokio::spawn(async move {
                            while let Ok((mut s, mut r)) = qconn.accept_bi().await {
                                let gov_st = gov_bi.clone();
                                let folders_st = folders_bi.clone();
                                let recv_st = recv_dir_bi.clone();
                                tokio::spawn(async move {
                                    let mut magic = [0u8; 1];
                                    if r.read_exact(&mut magic).await.is_err() {
                                        return;
                                    }
                                    match magic[0] {
                                        TRANSFER_STREAM_MAGIC => {
                                            if let Err(err) =
                                                receive_file_resumable(&mut s, &mut r, &recv_st, &gov_st)
                                                    .await
                                            {
                                                warn!(?err, "incoming file transfer failed");
                                            }
                                        }
                                        SYNC_STREAM_MAGIC => {
                                            if let Ok(SyncMessage::Hello {
                                                folder_id,
                                                peer_name,
                                                mode,
                                            }) = recv_sync_frame::<SyncMessage>(&mut r).await
                                            {
                                                let engine_opt = folders_st
                                                    .read()
                                                    .get(&folder_id)
                                                    .map(|f| f.engine.clone());
                                                if let Some(engine) = engine_opt
                                                    && let Err(err) = engine
                                                        .handle_sync_responder(
                                                            &mut s, &mut r, &peer_name, mode, &gov_st,
                                                        )
                                                        .await
                                                {
                                                    warn!(?err, %folder_id, "folder sync failed");
                                                }
                                            }
                                        }
                                        other => {
                                            warn!(magic = other, "unknown QUIC data stream magic");
                                        }
                                    }
                                });
                            }
                        });
                    }

                    let udp_s = udp_sessions.clone();
                    let fanout_s = fanout_accept.clone();
                    let gov_s = gov_accept.clone();
                    let meta_s = meta_accept.clone();

                    tokio::spawn(async move {
                        let mut stream_task: Option<tokio::task::JoinHandle<()>> = None;
                        let mut current_cfg: Option<StreamConfig> = None;
                        let mut clipboard = ClipboardWatcher::new();
                        let mut clip_tick = tokio::time::interval(Duration::from_millis(300));
                        let mut clip_seq = 1u64;

                        loop {
                            tokio::select! {
                                frame = recv_control_frame(&mut conn.control_recv) => {
                                    let Ok(msg) = frame else { break; };
                                    match msg {
                                        ControlMessage::StartStream(cfg) => {
                                            stop_stream_task(&mut stream_task, &gov_s);
                                            if let Some(m) = meta_s.write().get_mut(&token) {
                                                m.active_monitor = cfg.monitor_index;
                                            }
                                            current_cfg = Some(cfg.clone());
                                            stream_task = start_stream_task(
                                                token,
                                                cfg,
                                                &fanout_s,
                                                &udp_s,
                                                &gov_s,
                                            );
                                        }
                                        ControlMessage::SwitchMonitor { monitor_index } => {
                                            if let Some(mut cfg) = current_cfg.clone() {
                                                stop_stream_task(&mut stream_task, &gov_s);
                                                cfg.monitor_index = monitor_index;
                                                if let Some(m) = meta_s.write().get_mut(&token) {
                                                    m.active_monitor = monitor_index;
                                                }
                                                current_cfg = Some(cfg.clone());
                                                stream_task = start_stream_task(
                                                    token,
                                                    cfg,
                                                    &fanout_s,
                                                    &udp_s,
                                                    &gov_s,
                                                );
                                            }
                                        }
                                        ControlMessage::StopStream => {
                                            stop_stream_task(&mut stream_task, &gov_s);
                                            current_cfg = None;
                                        }
                                        ControlMessage::RequestIdr { .. } => {
                                            if let Some(cfg) = &current_cfg {
                                                fanout_s.request_idr(cfg.monitor_index);
                                            }
                                        }
                                        ControlMessage::ClipboardText { text, .. } => {
                                            if role == ClientRole::Control {
                                                let _ = clipboard.apply_remote_text(&text);
                                            }
                                        }
                                        ControlMessage::KeepAlive { timestamp_us } => {
                                            let _ = send_control_frame(
                                                &mut conn.control_send,
                                                &ControlMessage::KeepAliveAck { timestamp_us },
                                            )
                                            .await;
                                        }
                                        _ => {}
                                    }
                                }
                                _ = clip_tick.tick(), if role == ClientRole::Control => {
                                    if let Ok(Some(text)) = clipboard.poll_local_change() {
                                        clip_seq += 1;
                                        let _ = send_control_frame(
                                            &mut conn.control_send,
                                            &ControlMessage::ClipboardText { seq: clip_seq, text },
                                        )
                                        .await;
                                    }
                                }
                            }
                        }

                        stop_stream_task(&mut stream_task, &gov_s);
                        meta_s.write().remove(&token);
                        udp_s.unregister_session(token);
                        info!(session_token = token, "client session disconnected");
                    });
                }
                Err(err) => {
                    warn!(?err, "QUIC accept error");
                }
            }
        }
    });

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = shutdown_cancel.cancelled() => {}
    }
    info!("shutting down ZeroCast Host");

    shutdown_cancel.cancel();
    accept_task.abort();
    udp_task.abort();
    ipc_task.abort();
    quic_host.close();
    if let Some(adv) = advertiser {
        adv.shutdown();
    }
    Ok(())
}

fn stop_stream_task(
    task: &mut Option<tokio::task::JoinHandle<()>>,
    governor: &Arc<BandwidthGovernor>,
) {
    if let Some(h) = task.take() {
        h.abort();
        governor.remove_active_stream();
    }
}

fn start_stream_task(
    token: u32,
    cfg: StreamConfig,
    fanout: &Arc<MediaFanoutBroker>,
    udp: &Arc<UdpTransport>,
    governor: &Arc<BandwidthGovernor>,
) -> Option<tokio::task::JoinHandle<()>> {
    let sub = match fanout.subscribe(
        cfg.monitor_index,
        cfg.codec,
        cfg.target_fps,
        cfg.target_bitrate_kbps,
        cfg.audio_enabled,
    ) {
        Ok(s) => s,
        Err(err) => {
            warn!(?err, "failed to subscribe to MediaFanoutBroker");
            return None;
        }
    };

    governor.add_active_stream();
    let udp_tx = udp.clone();
    let fanout_tx = fanout.clone();
    let monitor_idx = cfg.monitor_index;
    let fec = cfg.fec_parity_packets.min(2);
    let stream_id = cfg.monitor_index as u8;

    info!(
        token,
        monitor = cfg.monitor_index,
        codec = ?cfg.codec,
        fps = cfg.target_fps,
        bitrate_kbps = cfg.target_bitrate_kbps,
        "started host video stream task"
    );

    Some(tokio::spawn(async move {
        let mut sub = sub;
        let mut sent_first_frame = false;
        loop {
            tokio::select! {
                vid = sub.video_rx.recv() => {
                    match vid {
                        Ok(frame) => {
                            match udp_tx.send_video_frame(
                                token,
                                stream_id,
                                frame.frame_id,
                                frame.pts_us,
                                frame.is_keyframe,
                                frame.codec,
                                &frame.data,
                                fec,
                            ).await {
                                Ok(_) => {
                                    if !sent_first_frame {
                                        sent_first_frame = true;
                                        info!(
                                            token,
                                            frame_id = frame.frame_id,
                                            bytes = frame.data.len(),
                                            is_keyframe = frame.is_keyframe,
                                            "transmitted first video frame over UDP"
                                        );
                                    }
                                }
                                Err(zerocast_net::NetError::NoRemoteAddress) => {
                                    // Client hole-punch packet hasn't arrived yet; keep IDR armed for when it does.
                                    fanout_tx.request_idr(monitor_idx);
                                }
                                Err(err) => {
                                    warn!(?err, token, frame_id = frame.frame_id, "UDP send_video_frame failed");
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                aud = async {
                    match sub.audio_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match aud {
                        Ok(pkt) => {
                            let hdr = AudioOpusHeader {
                                seq: pkt.seq,
                                pts_us: pkt.pts_us,
                                sample_rate: pkt.sample_rate,
                                channels: pkt.channels,
                            };
                            let mut payload = Vec::with_capacity(AudioOpusHeader::SIZE + pkt.data.len());
                            payload.extend_from_slice(&hdr.encode());
                            payload.extend_from_slice(&pkt.data);
                            let _ = udp_tx.send_packet(token, UdpPacketType::AudioOpus, 0, stream_id, &payload).await;
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => {}
                    }
                }
            }
        }
    }))
}

async fn run_discover(timeout_secs: u64) -> Result<()> {
    let browser = MdnsBrowser::start()?;
    tokio::time::sleep(Duration::from_secs(timeout_secs)).await;
    let hosts = browser.snapshot();
    if hosts.is_empty() {
        println!("No ZeroCast hosts discovered within {timeout_secs}s.");
    } else {
        for h in hosts {
            println!(
                "{} | addrs={:?} | port={} | fp={} | monitors={} | ver={}",
                h.host_name, h.addresses, h.port, h.cert_fp_prefix, h.monitors, h.protocol_ver
            );
        }
    }
    browser.shutdown();
    Ok(())
}

async fn run_ping(addr: SocketAddr, password: String, count: u32) -> Result<()> {
    let config_dir = HostIdentity::default_config_dir()?;
    let store = TofuStore::open(config_dir.join("known_hosts.json"))?;
    let host_key = addr.to_string();

    let client = QuicClient::connect_and_authenticate(
        addr,
        &host_key,
        &password,
        ClientRole::Control,
        "zerocast-cli",
        store,
        true,
    )
    .await
    .context("QUIC PSK authentication failed")?;

    let udp_remote = SocketAddr::new(addr.ip(), client.session.host_udp_port);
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

async fn run_send_file(addr: SocketAddr, password: String, file: PathBuf) -> Result<()> {
    run_send_file_with_gov(addr, password, file, Arc::new(BandwidthGovernor::default())).await
}

async fn run_send_file_with_gov(
    addr: SocketAddr,
    password: String,
    file: PathBuf,
    governor: Arc<BandwidthGovernor>,
) -> Result<()> {
    let config_dir = HostIdentity::default_config_dir()?;
    let store = TofuStore::open(config_dir.join("known_hosts.json"))?;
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
    let progress = send_file_resumable(&client.connection, &file, &tid, &governor, |p| {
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

async fn run_sync_once(
    addr: SocketAddr,
    password: String,
    folder_id: String,
    dir: PathBuf,
    mode: String,
) -> Result<()> {
    let config_dir = HostIdentity::default_config_dir()?;
    let store = TofuStore::open(config_dir.join("known_hosts.json"))?;
    let index = Arc::new(SyncIndex::open(&config_dir.join("cli_sync_index.db"))?);
    let client = QuicClient::connect_and_authenticate(
        addr,
        &addr.to_string(),
        &password,
        ClientRole::FileSync,
        "zerocast-cli-sync",
        store,
        true,
    )
    .await?;

    let engine = FolderSyncEngine::new(
        SyncFolderConfig {
            folder_id,
            root_dir: dir,
            mode: SyncMode::parse(&mode),
            peer_name: default_host_name(),
        },
        index,
    )?;
    let gov = Arc::new(BandwidthGovernor::default());
    let stats = engine.sync_as_initiator(&client.connection, &gov).await?;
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

async fn run_status() -> Result<()> {
    let resp = send_ipc_request(IPC_PIPE_NAME, &IpcRequest::GetStatus).await?;
    println!("{resp:?}");
    Ok(())
}
