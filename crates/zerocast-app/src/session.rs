use std::{
    net::{SocketAddr, UdpSocket},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Child,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use parking_lot::{Mutex, RwLock};
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use winit::event_loop::EventLoopProxy;
use zerocast_input::{ClipboardWatcher, encode_input_event};
use zerocast_media::{
    D3D11Context, EncodedVideoFrame, GpuNv12Frame, MfVideoDecoder, OpusAudioDecoder,
    WasapiAudioPlayer,
};
use zerocast_net::{
    BandwidthGovernor, DiscoveredHost, HostIdentity, MdnsBrowser, QuicClient, TofuStore,
    UdpSessionState, UdpTransport, recv_control_frame, send_control_frame, send_ipc_request,
};
use zerocast_protocol::{
    AudioOpusHeader, ClientRole, ControlMessage, FeedbackPayload, IPC_PIPE_NAME, InputEventPayload,
    IpcRequest, IpcResponse, MonitorInfo, StreamConfig, SyncFolderSummary, UdpPacketType,
    VideoChunkHeader, VideoCodec, VideoReassembler,
};
use zerocast_sync::send_file_resumable;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// User event sent to `winit` when a new decoded GPU frame, state update, or egui repaint is ready.
#[derive(Debug, Clone, Copy)]
pub enum AppWakeup {
    NewVideoFrame,
    StateChanged,
    Repaint,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Reconnecting {
        host_name: String,
        attempt: u32,
        last_error: String,
    },
    Connected {
        host_name: String,
    },
    Error(String),
}

#[derive(Debug, Clone, Default)]
pub struct DaemonStatusInfo {
    pub queried: bool,
    pub online: bool,
    pub host_name: String,
    pub quic_port: u16,
    pub active_streams: u32,
    pub qos_limit_bps: Option<u64>,
    pub sync_folders: usize,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SessionMetrics {
    pub fps: f32,
    pub rtt_ms: f32,
    pub decode_ms: f32,
    pub width: u32,
    pub height: u32,
    pub codec: Option<VideoCodec>,
    pub monitors: Vec<MonitorInfo>,
    pub active_monitor: u32,
}

#[derive(Debug, Clone)]
pub struct TransferStatus {
    pub transfer_id: String,
    pub file_name: String,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    pub done: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ConnectRequest {
    pub addr: SocketAddr,
    pub host_key: String,
    pub password: String,
    pub config: StreamConfig,
    pub auto_reconnect: bool,
}

enum SessionCmd {
    Connect(ConnectRequest),
    Disconnect,
    SwitchMonitor(u32),
    Input(InputEventPayload),
    SendFile(PathBuf),
    RefreshIpc,
    SendIpc(IpcRequest),
    StartLocalHost {
        password: String,
        quic_port: u16,
        udp_port: u16,
    },
    StopLocalHost,
}

/// Shared handle between the `winit`/`egui` UI thread and the background Tokio network/media runtime.
pub struct SessionBridge {
    cmd_tx: mpsc::UnboundedSender<SessionCmd>,
    pub discovered: Arc<RwLock<Vec<DiscoveredHost>>>,
    pub state: Arc<RwLock<ConnectionState>>,
    pub metrics: Arc<RwLock<SessionMetrics>>,
    pub latest_frame: Arc<Mutex<Option<GpuNv12Frame>>>,
    pub transfers: Arc<RwLock<Vec<TransferStatus>>>,
    pub daemon_info: Arc<RwLock<DaemonStatusInfo>>,
    pub sync_folders: Arc<RwLock<Vec<SyncFolderSummary>>>,
    pub stop_flag: Arc<AtomicBool>,
}

impl SessionBridge {
    pub fn start(d3d11_ctx: D3D11Context, proxy: EventLoopProxy<AppWakeup>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let discovered = Arc::new(RwLock::new(Vec::new()));
        let state = Arc::new(RwLock::new(ConnectionState::Disconnected));
        let metrics = Arc::new(RwLock::new(SessionMetrics::default()));
        let latest_frame = Arc::new(Mutex::new(None));
        let transfers = Arc::new(RwLock::new(Vec::new()));
        let daemon_info = Arc::new(RwLock::new(DaemonStatusInfo::default()));
        let sync_folders = Arc::new(RwLock::new(Vec::new()));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let disc_bg = discovered.clone();
        let state_bg = state.clone();
        let metrics_bg = metrics.clone();
        let frame_bg = latest_frame.clone();
        let tx_bg = transfers.clone();
        let status_bg = daemon_info.clone();
        let folders_bg = sync_folders.clone();
        let stop_bg = stop_flag.clone();

        std::thread::Builder::new()
            .name("zerocast-session-rt".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("tokio runtime");
                rt.block_on(run_session_supervisor(
                    d3d11_ctx,
                    proxy,
                    cmd_rx,
                    disc_bg,
                    state_bg,
                    metrics_bg,
                    frame_bg,
                    tx_bg,
                    status_bg,
                    folders_bg,
                    stop_bg,
                ));
            })
            .expect("spawn session thread");

        let bridge = Self {
            cmd_tx,
            discovered,
            state,
            metrics,
            latest_frame,
            transfers,
            daemon_info,
            sync_folders,
            stop_flag,
        };
        bridge.refresh_ipc();
        bridge
    }

    pub fn connect(&self, req: ConnectRequest) {
        let _ = self.cmd_tx.send(SessionCmd::Connect(req));
    }

    pub fn disconnect(&self) {
        let _ = self.cmd_tx.send(SessionCmd::Disconnect);
    }

    pub fn switch_monitor(&self, monitor_index: u32) {
        let _ = self.cmd_tx.send(SessionCmd::SwitchMonitor(monitor_index));
    }

    pub fn send_input(&self, event: InputEventPayload) {
        let _ = self.cmd_tx.send(SessionCmd::Input(event));
    }

    pub fn send_file(&self, path: PathBuf) {
        let _ = self.cmd_tx.send(SessionCmd::SendFile(path));
    }

    pub fn refresh_ipc(&self) {
        let _ = self.cmd_tx.send(SessionCmd::RefreshIpc);
    }

    pub fn send_ipc(&self, req: IpcRequest) {
        let _ = self.cmd_tx.send(SessionCmd::SendIpc(req));
    }

    pub fn start_local_host(&self, password: String, quic_port: u16, udp_port: u16) {
        let _ = self.cmd_tx.send(SessionCmd::StartLocalHost {
            password,
            quic_port,
            udp_port,
        });
    }

    pub fn stop_local_host(&self) {
        let _ = self.cmd_tx.send(SessionCmd::StopLocalHost);
    }

    pub fn shutdown(&self) {
        self.stop_flag.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(SessionCmd::Disconnect);
    }
}

fn is_fatal_auth_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("auth")
        || msg.contains("password")
        || msg.contains("tofu")
        || msg.contains("fingerprint")
        || msg.contains("untrusted")
        || msg.contains("rejected")
}

fn find_sibling_daemon_exe() -> Option<PathBuf> {
    let cur = std::env::current_exe().ok()?;
    let dir = cur.parent()?;
    let direct = dir.join("zerocast-daemon.exe");
    if direct.exists() {
        return Some(direct);
    }
    None
}

pub fn detect_local_lan_ip() -> String {
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
        && sock.connect("8.8.8.8:80").is_ok()
        && let Ok(local) = sock.local_addr()
    {
        return local.ip().to_string();
    }
    "127.0.0.1".to_string()
}

pub fn obs_plugin_installed_path() -> PathBuf {
    let prog_data =
        std::env::var_os("ProgramData").unwrap_or_else(|| std::ffi::OsString::from(r"C:\ProgramData"));
    PathBuf::from(prog_data)
        .join("obs-studio")
        .join("plugins")
        .join("zerocast-obs")
        .join("bin")
        .join("64bit")
        .join("zerocast_obs.dll")
}

fn find_source_obs_dll() -> Option<PathBuf> {
    if let Ok(cur) = std::env::current_exe()
        && let Some(dir) = cur.parent()
    {
        for candidate in [
            dir.join("obs-plugin").join("zerocast_obs.dll"),
            dir.join("zerocast_obs.dll"),
        ] {
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    for candidate in [
        Path::new("target/release/zerocast_obs.dll"),
        Path::new("target/debug/zerocast_obs.dll"),
    ] {
        if candidate.exists() {
            return Some(candidate.to_path_buf());
        }
    }
    None
}

pub fn install_obs_plugin_from_app() -> Result<PathBuf, String> {
    let src = find_source_obs_dll()
        .ok_or_else(|| "zerocast_obs.dll not found next to app or in target/".to_string())?;
    let dst = obs_plugin_installed_path();
    let Some(dst_dir) = dst.parent() else {
        return Err("invalid destination path".into());
    };

    if std::fs::create_dir_all(dst_dir).is_ok() && std::fs::copy(&src, &dst).is_ok() {
        return Ok(dst);
    }

    // Try elevated PowerShell copy when %ProgramData% is write-protected.
    let src_esc = src.display().to_string().replace('\'', "''");
    let dst_dir_esc = dst_dir.display().to_string().replace('\'', "''");
    let dst_esc = dst.display().to_string().replace('\'', "''");
    let ps_script = format!(
        "New-Item -ItemType Directory -Force -Path '{dst_dir_esc}' | Out-Null; Copy-Item -Force '{src_esc}' '{dst_esc}'"
    );
    let ps_launch = format!(
        "Start-Process powershell -Verb RunAs -Wait -ArgumentList '-NoProfile','-Command',\"{}\"",
        ps_script.replace('"', "\\\"")
    );
    let elevated = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", &ps_launch])
        .creation_flags(CREATE_NO_WINDOW)
        .status();

    match elevated {
        Ok(st) if st.success() && dst.exists() => Ok(dst),
        Ok(_) => Err("Elevated copy was cancelled or failed.".to_string()),
        Err(e) => Err(format!("Failed to launch installer helper: {e}")),
    }
}

async fn query_ipc_into(
    daemon_info: &Arc<RwLock<DaemonStatusInfo>>,
    sync_folders: &Arc<RwLock<Vec<SyncFolderSummary>>>,
    proxy: &EventLoopProxy<AppWakeup>,
) {
    match send_ipc_request(IPC_PIPE_NAME, &IpcRequest::GetStatus).await {
        Ok(IpcResponse::Status {
            host_name,
            quic_port,
            active_streams,
            qos_limit_bps,
            sync_folders: folder_count,
        }) => {
            *daemon_info.write() = DaemonStatusInfo {
                queried: true,
                online: true,
                host_name,
                quic_port,
                active_streams,
                qos_limit_bps,
                sync_folders: folder_count,
                last_error: None,
            };
        }
        Ok(IpcResponse::Error { message }) => {
            let mut d = daemon_info.write();
            d.queried = true;
            d.online = false;
            d.last_error = Some(message);
        }
        Ok(_) => {}
        Err(err) => {
            let mut d = daemon_info.write();
            d.queried = true;
            d.online = false;
            d.active_streams = 0;
            d.qos_limit_bps = None;
            d.sync_folders = 0;
            d.last_error = Some(err.to_string());
        }
    }
    if let Ok(IpcResponse::SyncFolders(list)) =
        send_ipc_request(IPC_PIPE_NAME, &IpcRequest::ListSyncFolders).await
    {
        *sync_folders.write() = list;
    } else if !daemon_info.read().online {
        sync_folders.write().clear();
    }
    let _ = proxy.send_event(AppWakeup::StateChanged);
}

#[allow(clippy::too_many_arguments)]
async fn run_session_supervisor(
    d3d11_ctx: D3D11Context,
    proxy: EventLoopProxy<AppWakeup>,
    mut cmd_rx: mpsc::UnboundedReceiver<SessionCmd>,
    discovered: Arc<RwLock<Vec<DiscoveredHost>>>,
    state: Arc<RwLock<ConnectionState>>,
    metrics: Arc<RwLock<SessionMetrics>>,
    latest_frame: Arc<Mutex<Option<GpuNv12Frame>>>,
    transfers: Arc<RwLock<Vec<TransferStatus>>>,
    daemon_info: Arc<RwLock<DaemonStatusInfo>>,
    sync_folders: Arc<RwLock<Vec<SyncFolderSummary>>>,
    stop_flag: Arc<AtomicBool>,
) {
    let browser = MdnsBrowser::start().ok();
    if let Some(b) = &browser {
        let mut rx = b.subscribe();
        let disc = discovered.clone();
        let p = proxy.clone();
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                *disc.write() = rx.borrow().clone();
                let _ = p.send_event(AppWakeup::StateChanged);
            }
        });
    }

    let governor = Arc::new(BandwidthGovernor::default());
    let mut active_abort: Option<tokio::task::JoinHandle<()>> = None;
    let mut active_input_tx: Option<mpsc::UnboundedSender<InputEventPayload>> = None;
    let mut active_ctrl_tx: Option<mpsc::UnboundedSender<ControlMessage>> = None;
    let mut active_file_tx: Option<mpsc::UnboundedSender<PathBuf>> = None;
    let mut owned_daemon_child: Option<Child> = None;

    while !stop_flag.load(Ordering::Acquire) {
        let Some(cmd) = cmd_rx.recv().await else {
            break;
        };
        match cmd {
            SessionCmd::Connect(req) => {
                if let Some(h) = active_abort.take() {
                    h.abort();
                }
                *latest_frame.lock() = None;
                *state.write() = ConnectionState::Connecting;
                let _ = proxy.send_event(AppWakeup::StateChanged);

                let (in_tx, mut in_rx) = mpsc::unbounded_channel();
                let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
                let (file_tx, mut file_rx) = mpsc::unbounded_channel();
                active_input_tx = Some(in_tx);
                active_ctrl_tx = Some(ctrl_tx);
                active_file_tx = Some(file_tx);

                let ctx = d3d11_ctx.clone();
                let proxy_c = proxy.clone();
                let state_c = state.clone();
                let metrics_c = metrics.clone();
                let frame_c = latest_frame.clone();
                let tx_c = transfers.clone();
                let gov_c = governor.clone();

                active_abort = Some(tokio::spawn(async move {
                    let mut attempt = 0u32;
                    let mut backoff_secs = 1u64;
                    loop {
                        match run_active_session(
                            ctx.clone(),
                            req.clone(),
                            &mut in_rx,
                            &mut ctrl_rx,
                            &mut file_rx,
                            proxy_c.clone(),
                            state_c.clone(),
                            metrics_c.clone(),
                            frame_c.clone(),
                            tx_c.clone(),
                            gov_c.clone(),
                        )
                        .await
                        {
                            Ok(()) => {
                                *state_c.write() = ConnectionState::Disconnected;
                                break;
                            }
                            Err(err) => {
                                error!(?err, attempt, "session ended with error");
                                if !req.auto_reconnect || is_fatal_auth_error(&err) {
                                    *state_c.write() = ConnectionState::Error(err.to_string());
                                    break;
                                }
                                attempt = attempt.saturating_add(1);
                                *frame_c.lock() = None;
                                *state_c.write() = ConnectionState::Reconnecting {
                                    host_name: req.host_key.clone(),
                                    attempt,
                                    last_error: err.to_string(),
                                };
                                let _ = proxy_c.send_event(AppWakeup::StateChanged);

                                tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                                backoff_secs = (backoff_secs * 2).min(10);
                            }
                        }
                    }
                    let _ = proxy_c.send_event(AppWakeup::StateChanged);
                }));
            }
            SessionCmd::Disconnect => {
                if let Some(tx) = active_ctrl_tx.take() {
                    let _ = tx.send(ControlMessage::StopStream);
                }
                if let Some(h) = active_abort.take() {
                    h.abort();
                }
                active_input_tx = None;
                active_file_tx = None;
                *latest_frame.lock() = None;
                *state.write() = ConnectionState::Disconnected;
                let _ = proxy.send_event(AppWakeup::StateChanged);
            }
            SessionCmd::SwitchMonitor(monitor_index) => {
                if let Some(tx) = &active_ctrl_tx {
                    let _ = tx.send(ControlMessage::SwitchMonitor { monitor_index });
                }
            }
            SessionCmd::Input(evt) => {
                if let Some(tx) = &active_input_tx {
                    let _ = tx.send(evt);
                }
            }
            SessionCmd::SendFile(path) => {
                if let Some(tx) = &active_file_tx {
                    let _ = tx.send(path);
                }
            }
            SessionCmd::RefreshIpc => {
                let d_w = daemon_info.clone();
                let fl_w = sync_folders.clone();
                let p = proxy.clone();
                tokio::spawn(async move {
                    query_ipc_into(&d_w, &fl_w, &p).await;
                });
            }
            SessionCmd::SendIpc(req) => {
                let d_w = daemon_info.clone();
                let fl_w = sync_folders.clone();
                let p = proxy.clone();
                tokio::spawn(async move {
                    if let Err(err) = send_ipc_request(IPC_PIPE_NAME, &req).await {
                        d_w.write().last_error = Some(err.to_string());
                    }
                    query_ipc_into(&d_w, &fl_w, &p).await;
                });
            }
            SessionCmd::StartLocalHost {
                password,
                quic_port,
                udp_port,
            } => {
                if let Some(mut child) = owned_daemon_child.take() {
                    if child.try_wait().ok().flatten().is_none() {
                        owned_daemon_child = Some(child);
                    }
                }
                if owned_daemon_child.is_none() {
                    if let Some(exe) = find_sibling_daemon_exe() {
                        let res = std::process::Command::new(exe)
                            .args([
                                "host",
                                "--bind",
                                &format!("0.0.0.0:{quic_port}"),
                                "--udp-port",
                                &udp_port.to_string(),
                                "--password",
                                &password,
                            ])
                            .creation_flags(CREATE_NO_WINDOW)
                            .spawn();
                        match res {
                            Ok(child) => owned_daemon_child = Some(child),
                            Err(err) => {
                                daemon_info.write().last_error =
                                    Some(format!("Failed to start zerocast-daemon: {err}"));
                            }
                        }
                    } else {
                        daemon_info.write().last_error =
                            Some("zerocast-daemon.exe not found next to zerocast.exe".into());
                    }
                }
                let d_w = daemon_info.clone();
                let fl_w = sync_folders.clone();
                let p = proxy.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(450)).await;
                    query_ipc_into(&d_w, &fl_w, &p).await;
                });
            }
            SessionCmd::StopLocalHost => {
                let mut child_opt = owned_daemon_child.take();
                let d_w = daemon_info.clone();
                let fl_w = sync_folders.clone();
                let p = proxy.clone();
                tokio::spawn(async move {
                    let _ = send_ipc_request(IPC_PIPE_NAME, &IpcRequest::ShutdownDaemon).await;
                    if let Some(mut c) = child_opt.take() {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    query_ipc_into(&d_w, &fl_w, &p).await;
                });
            }
        }
    }

    if let Some(mut child) = owned_daemon_child.take() {
        let _ = child.kill();
    }
    if let Some(b) = browser {
        b.shutdown();
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_active_session(
    d3d11_ctx: D3D11Context,
    req: ConnectRequest,
    input_rx: &mut mpsc::UnboundedReceiver<InputEventPayload>,
    ctrl_rx: &mut mpsc::UnboundedReceiver<ControlMessage>,
    file_rx: &mut mpsc::UnboundedReceiver<PathBuf>,
    proxy: EventLoopProxy<AppWakeup>,
    state: Arc<RwLock<ConnectionState>>,
    metrics: Arc<RwLock<SessionMetrics>>,
    latest_frame: Arc<Mutex<Option<GpuNv12Frame>>>,
    transfers: Arc<RwLock<Vec<TransferStatus>>>,
    governor: Arc<BandwidthGovernor>,
) -> anyhow::Result<()> {
    let config_dir = HostIdentity::default_config_dir()?;
    let store = TofuStore::open(config_dir.join("known_hosts.json"))?;

    let mut client = QuicClient::connect_and_authenticate(
        req.addr,
        &req.host_key,
        &req.password,
        ClientRole::Control,
        "ZeroCast-Client",
        store,
        true,
    )
    .await?;

    let host_name = client.session.peer_name.clone();
    let token = client.session.session_token;
    let udp_remote = SocketAddr::new(req.addr.ip(), client.session.host_udp_port);

    {
        let mut m = metrics.write();
        m.monitors = client.session.monitors.clone();
        m.active_monitor = req.config.monitor_index;
        m.codec = Some(req.config.codec);
    }
    *state.write() = ConnectionState::Connected {
        host_name: host_name.clone(),
    };
    let _ = proxy.send_event(AppWakeup::StateChanged);

    let bind_addr: SocketAddr = if req.addr.is_ipv6() {
        "[::]:0".parse()?
    } else {
        "0.0.0.0:0".parse()?
    };
    let udp = Arc::new(UdpTransport::bind(bind_addr).await?);
    udp.register_session(Arc::new(UdpSessionState::new_client(
        token,
        &client.session.udp_keys,
        udp_remote,
    )));

    udp.send_feedback(token, &FeedbackPayload::ClientHelloHolePunch)
        .await?;
    send_control_frame(
        &mut client.control_send,
        &ControlMessage::StartStream(req.config.clone()),
    )
    .await?;

    governor.add_active_stream();
    info!(%host_name, %udp_remote, "connected and streaming");

    let (vid_tx, mut vid_rx) = mpsc::unbounded_channel::<EncodedVideoFrame>();
    let frame_slot = latest_frame.clone();
    let metrics_dec = metrics.clone();
    let proxy_dec = proxy.clone();
    let codec = req.config.codec;
    std::thread::Builder::new()
        .name("zerocast-client-decode".into())
        .spawn(move || {
            let mut decoder = match MfVideoDecoder::new(&d3d11_ctx, codec) {
                Ok(d) => d,
                Err(err) => {
                    error!(?err, "failed to initialize MfVideoDecoder");
                    return;
                }
            };
            let mut fps_frames = 0u32;
            let mut fps_window = Instant::now();

            while let Some(frame) = vid_rx.blocking_recv() {
                let t0 = Instant::now();
                match decoder.decode_to_gpu(&frame) {
                    Ok(decoded) => {
                        let decode_ms = t0.elapsed().as_secs_f32() * 1000.0;
                        for gpu_frame in decoded {
                            fps_frames += 1;
                            let w = gpu_frame.width;
                            let h = gpu_frame.height;
                            *frame_slot.lock() = Some(gpu_frame);
                            let _ = proxy_dec.send_event(AppWakeup::NewVideoFrame);

                            let mut m = metrics_dec.write();
                            m.decode_ms = decode_ms;
                            m.width = w;
                            m.height = h;
                            let elapsed = fps_window.elapsed().as_secs_f32();
                            if elapsed >= 0.5 {
                                m.fps = fps_frames as f32 / elapsed;
                                fps_frames = 0;
                                fps_window = Instant::now();
                            }
                        }
                    }
                    Err(err) => {
                        warn!(?err, "MF decode_to_gpu error");
                    }
                }
            }
        })?;

    let mut audio_dec = OpusAudioDecoder::new().ok();
    let audio_player = if req.config.audio_enabled {
        WasapiAudioPlayer::new().ok()
    } else {
        None
    };

    let mut reassembler = VideoReassembler::new();
    let epoch = Instant::now();
    let mut ping_tick = tokio::time::interval(Duration::from_millis(500));
    let mut clip_tick = tokio::time::interval(Duration::from_millis(300));
    let mut clipboard = ClipboardWatcher::new();
    let mut clip_seq = 1u64;
    let mut tx_seq = 0u64;
    let mut session_err: Option<anyhow::Error> = None;

    loop {
        tokio::select! {
            Some(input_evt) = input_rx.recv() => {
                if let Ok(bytes) = encode_input_event(&input_evt) {
                    let _ = udp.send_packet(token, UdpPacketType::InputEvent, 0, 0, &bytes).await;
                }
            }
            Some(file_path) = file_rx.recv() => {
                tx_seq += 1;
                let tid = format!("drop-{tx_seq}");
                let file_name = file_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file")
                    .to_string();
                let total_bytes = std::fs::metadata(&file_path).map(|m| m.len()).unwrap_or(0);
                transfers.write().push(TransferStatus {
                    transfer_id: tid.clone(),
                    file_name,
                    transferred_bytes: 0,
                    total_bytes,
                    done: false,
                    error: None,
                });
                let qconn = client.connection.clone();
                let gov_t = governor.clone();
                let tx_list = transfers.clone();
                let p_tx = proxy.clone();
                tokio::spawn(async move {
                    let res = send_file_resumable(&qconn, &file_path, &tid, &gov_t, |prog| {
                        let mut list = tx_list.write();
                        if let Some(entry) = list.iter_mut().find(|e| e.transfer_id == tid) {
                            entry.transferred_bytes = prog.transferred_bytes;
                            entry.total_bytes = prog.total_bytes;
                        }
                        let _ = p_tx.send_event(AppWakeup::StateChanged);
                    }).await;
                    let mut list = tx_list.write();
                    if let Some(entry) = list.iter_mut().find(|e| e.transfer_id == tid) {
                        entry.done = true;
                        if let Err(err) = res {
                            entry.error = Some(err.to_string());
                        }
                    }
                    let _ = p_tx.send_event(AppWakeup::StateChanged);
                });
            }
            Some(ctrl_msg) = ctrl_rx.recv() => {
                if let ControlMessage::SwitchMonitor { monitor_index } = &ctrl_msg {
                    metrics.write().active_monitor = *monitor_index;
                }
                send_control_frame(&mut client.control_send, &ctrl_msg).await?;
                if matches!(ctrl_msg, ControlMessage::StopStream) {
                    break;
                }
            }
            ctrl_in = recv_control_frame(&mut client.control_recv) => {
                match ctrl_in {
                    Ok(ControlMessage::ClipboardText { text, .. }) => {
                        let _ = clipboard.apply_remote_text(&text);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        warn!(?err, "QUIC control channel closed");
                        session_err = Some(anyhow::anyhow!("QUIC control channel closed: {err}"));
                        break;
                    }
                }
            }
            pkt = udp.recv_packet() => {
                let (hdr, payload, _) = match pkt {
                    Ok(p) => p,
                    Err(err) => {
                        session_err = Some(anyhow::anyhow!("UDP receive failed: {err}"));
                        break;
                    }
                };
                match hdr.packet_type {
                    UdpPacketType::VideoData | UdpPacketType::VideoFecParity => {
                        if payload.len() >= VideoChunkHeader::SIZE {
                            let chunk_hdr = VideoChunkHeader::decode(&payload[..VideoChunkHeader::SIZE])?;
                            let is_parity = hdr.packet_type == UdpPacketType::VideoFecParity;
                            let out = reassembler.push_chunk(is_parity, chunk_hdr, &payload[VideoChunkHeader::SIZE..])?;
                            if let Some(last_good) = out.unrecoverable_loss {
                                let _ = udp.send_feedback(token, &FeedbackPayload::RequestIdr { last_good_frame: last_good }).await;
                            }
                            if let Some(frame) = out.completed {
                                let _ = vid_tx.send(EncodedVideoFrame {
                                    frame_id: frame.frame_id,
                                    pts_us: frame.pts_us,
                                    is_keyframe: frame.is_keyframe,
                                    codec: frame.codec,
                                    data: frame.data.into(),
                                });
                            }
                        }
                    }
                    UdpPacketType::AudioOpus => {
                        if let (Some(dec), Some(player)) = (&mut audio_dec, &audio_player)
                            && payload.len() > AudioOpusHeader::SIZE
                            && let Ok(pcm) = dec.decode_frame(&payload[AudioOpusHeader::SIZE..])
                        {
                            player.write_f32(&pcm);
                        }
                    }
                    UdpPacketType::Feedback => {
                        if let Ok(FeedbackPayload::Pong { echoed_sent_us, .. }) = postcard::from_bytes(&payload) {
                            let now_us = epoch.elapsed().as_micros() as u64;
                            if now_us >= echoed_sent_us {
                                metrics.write().rtt_ms = (now_us - echoed_sent_us) as f32 / 1000.0;
                            }
                        }
                    }
                    UdpPacketType::InputEvent => {}
                }
            }
            _ = ping_tick.tick() => {
                let sent_us = epoch.elapsed().as_micros() as u64;
                let _ = udp.send_feedback(token, &FeedbackPayload::Ping { sent_us }).await;
            }
            _ = clip_tick.tick() => {
                if let Ok(Some(text)) = clipboard.poll_local_change() {
                    clip_seq += 1;
                    let _ = send_control_frame(&mut client.control_send, &ControlMessage::ClipboardText { seq: clip_seq, text }).await;
                }
            }
        }
    }

    governor.remove_active_stream();
    client.connection.close(0u32.into(), b"disconnect");
    if let Some(err) = session_err {
        return Err(err);
    }
    Ok(())
}
