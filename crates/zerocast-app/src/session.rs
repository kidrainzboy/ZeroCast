use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    process::Child,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use parking_lot::{Mutex, RwLock};
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use winit::event_loop::EventLoopProxy;
use zerocast_input::{ClipboardWatcher, encode_input_event_into};
use zerocast_media::{
    D3D11Context, EncodedVideoFrame, GpuNv12Frame, MfVideoDecoder, OpusAudioDecoder,
    WasapiAudioPlayer,
};
use zerocast_net::{
    BandwidthGovernor, DiscoveredServer, MdnsBrowser, QuicClient, ServerIdentity, TofuStore,
    UdpSessionState, UdpTransport, recv_control_frame, send_control_frame, send_ipc_request,
};
use zerocast_protocol::{
    AudioOpusHeader, ClientRole, ControlMessage, DaemonTransferSummary, FeedbackPayload,
    IPC_PIPE_NAME, InputEventPayload, IpcRequest, IpcResponse, MonitorInfo, StreamConfig,
    SyncFolderSummary, UDP_MAX_PACKET_SIZE, UdpPacketType, VideoChunkHeader, VideoCodec,
    VideoReassembler,
};
use zerocast_sync::{RemoteDropTarget, send_file_resumable_at};

pub use crate::daemon_launch::{
    detect_local_lan_ip, install_obs_plugin_from_app, obs_plugin_installed_path, open_in_explorer,
};
use crate::daemon_launch::{spawn_daemon_process, spawn_daemon_process_elevated};

pub type SessionId = u64;

/// User event sent to `winit` when the Hub or a specific Remote window needs updating/redraw.
#[derive(Debug, Clone, Copy)]
pub enum AppWakeup {
    HubStateChanged,
    HubRepaint,
    HubRepaintAt(Instant),
    SessionFrame(SessionId),
    SessionStateChanged(SessionId),
    SessionRepaint(SessionId),
    SessionRepaintAt(SessionId, Instant),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Reconnecting {
        server_name: String,
        attempt: u32,
        last_error: String,
    },
    Connected {
        server_name: String,
    },
    Error(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DaemonStatusInfo {
    pub queried: bool,
    pub online: bool,
    pub server_name: String,
    pub quic_port: u16,
    #[allow(dead_code)]
    pub udp_port: u16,
    pub screen_sharing_enabled: bool,
    pub file_sync_enabled: bool,
    pub recv_dir: String,
    pub active_streams: u32,
    pub qos_limit_bps: Option<u64>,
    pub sync_folders: usize,
    pub elevated: bool,
    pub running_as_service: bool,
    pub last_error: Option<String>,
    pub last_ipc_error: Option<String>,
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
    pub video_packets_rx: u64,
    pub reassembled_frames: u64,
    pub loss_evictions: u64,
    pub video_frames_rx: u64,
    pub last_video_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TransferStatus {
    pub transfer_id: String,
    pub file_name: String,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    pub done: bool,
    pub error: Option<String>,
    pub finished_at: Option<Instant>,
    pub auto_dismiss_remaining: Option<Duration>,
    pub dismissed: bool,
}

impl TransferStatus {
    pub const DONE_AUTO_DISMISS: Duration = Duration::from_secs(3);
    pub const ERROR_AUTO_DISMISS: Duration = Duration::from_secs(8);

    pub fn new_active(transfer_id: String, file_name: String, total_bytes: u64) -> Self {
        Self {
            transfer_id,
            file_name,
            transferred_bytes: 0,
            total_bytes,
            done: false,
            error: None,
            finished_at: None,
            auto_dismiss_remaining: None,
            dismissed: false,
        }
    }

    pub fn new_error(transfer_id: String, file_name: String, error: String) -> Self {
        Self {
            transfer_id,
            file_name,
            transferred_bytes: 0,
            total_bytes: 0,
            done: true,
            error: Some(error),
            finished_at: Some(Instant::now()),
            auto_dismiss_remaining: Some(Self::ERROR_AUTO_DISMISS),
            dismissed: false,
        }
    }

    pub fn mark_finished(&mut self, error: Option<String>) {
        let has_err = error.is_some();
        self.done = true;
        self.error = error;
        self.finished_at = Some(Instant::now());
        self.auto_dismiss_remaining = Some(if has_err {
            Self::ERROR_AUTO_DISMISS
        } else {
            Self::DONE_AUTO_DISMISS
        });
        self.dismissed = false;
    }
}

#[derive(Debug, Clone)]
pub struct ConnectRequest {
    pub addr: SocketAddr,
    pub server_key: String,
    pub password: String,
    pub config: StreamConfig,
    pub auto_reconnect: bool,
}

enum RemoteSessionCmd {
    Reconnect(ConnectRequest),
    Disconnect,
    SwitchMonitor(u32),
    Input(InputEventPayload),
    FlushMouseRel,
    SendFile {
        path: PathBuf,
        drop_target: Option<RemoteDropTarget>,
    },
}

/// Handle to one live remote desktop session (each rendered in its own dedicated window).
pub struct RemoteSessionHandle {
    pub id: SessionId,
    pub addr: SocketAddr,
    pub _server_key: String,
    pub display_name: RwLock<String>,
    pub state: Arc<RwLock<ConnectionState>>,
    pub metrics: Arc<RwLock<SessionMetrics>>,
    pub latest_frame: Arc<Mutex<Option<GpuNv12Frame>>>,
    pub transfers: Arc<RwLock<Vec<TransferStatus>>>,
    pending_mouse_dx: AtomicI32,
    pending_mouse_dy: AtomicI32,
    mouse_flush_pending: AtomicBool,
    cmd_tx: mpsc::UnboundedSender<RemoteSessionCmd>,
}

impl RemoteSessionHandle {
    pub fn is_connected(&self) -> bool {
        matches!(*self.state.read(), ConnectionState::Connected { .. })
    }

    pub fn disconnect(&self) {
        let _ = self.cmd_tx.send(RemoteSessionCmd::Disconnect);
    }

    pub fn reconnect(&self, req: ConnectRequest) {
        let _ = self.cmd_tx.send(RemoteSessionCmd::Reconnect(req));
    }

    pub fn switch_monitor(&self, monitor_index: u32) {
        let _ = self
            .cmd_tx
            .send(RemoteSessionCmd::SwitchMonitor(monitor_index));
    }

    pub fn send_input(&self, event: InputEventPayload) {
        if let InputEventPayload::MouseMoveRel { dx, dy } = event {
            if dx == 0 && dy == 0 {
                return;
            }
            self.pending_mouse_dx.fetch_add(dx, Ordering::SeqCst);
            self.pending_mouse_dy.fetch_add(dy, Ordering::SeqCst);
            if !self.mouse_flush_pending.swap(true, Ordering::SeqCst) {
                let _ = self.cmd_tx.send(RemoteSessionCmd::FlushMouseRel);
            }
            return;
        }
        let _ = self.cmd_tx.send(RemoteSessionCmd::Input(event));
    }

    fn take_pending_mouse_rel(&self) -> (i32, i32) {
        // Clear pending flag BEFORE swapping deltas so concurrent updates never get stranded.
        self.mouse_flush_pending.store(false, Ordering::SeqCst);
        let dx = self.pending_mouse_dx.swap(0, Ordering::SeqCst);
        let dy = self.pending_mouse_dy.swap(0, Ordering::SeqCst);
        (dx, dy)
    }

    pub fn send_file_at(&self, path: PathBuf, drop_target: Option<RemoteDropTarget>) {
        let _ = self
            .cmd_tx
            .send(RemoteSessionCmd::SendFile { path, drop_target });
    }

    pub fn push_local_transfer_error(&self, file_name: String, error: String) {
        let tid = format!(
            "local-err-{}-{}",
            self.id,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros()
        );
        self.transfers
            .write()
            .push(TransferStatus::new_error(tid, file_name, error));
    }
}

enum SupervisorCmd {
    StartSession {
        id: SessionId,
        req: ConnectRequest,
        handle: Arc<RemoteSessionHandle>,
        cmd_rx: mpsc::UnboundedReceiver<RemoteSessionCmd>,
    },
    StopSession(SessionId),
    StopAllSessions,
    RefreshIpc,
    SetHubVisible(bool),
    SendIpc(IpcRequest),
    SendIpcEnsuringSync {
        req: IpcRequest,
        screen_password: String,
        sync_password: String,
        quic_port: u16,
        udp_port: u16,
        recv_dir: String,
        run_as_admin: bool,
    },
    ApplyCapabilities {
        screen_sharing: bool,
        file_sync: bool,
        preserve_screen_sharing: bool,
        screen_password: String,
        sync_password: String,
        quic_port: u16,
        udp_port: u16,
        recv_dir: String,
        run_as_admin: bool,
    },
    RestartDaemon {
        screen_sharing: bool,
        file_sync: bool,
        screen_password: String,
        sync_password: String,
        quic_port: u16,
        udp_port: u16,
        recv_dir: String,
        elevated: bool,
    },
}

/// Shared handle between the Hub/Remote windows and the background Tokio network/media runtime.
pub struct SessionBridge {
    cmd_tx: mpsc::UnboundedSender<SupervisorCmd>,
    proxy: Option<EventLoopProxy<AppWakeup>>,
    next_session_id: AtomicU64,
    pub sessions: Arc<RwLock<HashMap<SessionId, Arc<RemoteSessionHandle>>>>,
    pub discovered: Arc<RwLock<Vec<DiscoveredServer>>>,
    pub daemon_info: Arc<RwLock<DaemonStatusInfo>>,
    pub sync_folders: Arc<RwLock<Vec<SyncFolderSummary>>>,
    pub daemon_transfers: Arc<RwLock<Vec<DaemonTransferSummary>>>,
    pub stop_flag: Arc<AtomicBool>,
    d3d11_ctx: Arc<RwLock<Option<D3D11Context>>>,
}

impl SessionBridge {
    pub fn start(d3d11_ctx: D3D11Context, proxy: EventLoopProxy<AppWakeup>) -> Self {
        let proxy_for_ui = proxy.clone();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let sessions = Arc::new(RwLock::new(HashMap::new()));
        let discovered = Arc::new(RwLock::new(Vec::new()));
        let daemon_info = Arc::new(RwLock::new(DaemonStatusInfo::default()));
        let sync_folders = Arc::new(RwLock::new(Vec::new()));
        let daemon_transfers = Arc::new(RwLock::new(Vec::new()));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let d3d11_slot = Arc::new(RwLock::new(Some(d3d11_ctx)));

        let disc_bg = discovered.clone();
        let status_bg = daemon_info.clone();
        let folders_bg = sync_folders.clone();
        let transfers_bg = daemon_transfers.clone();
        let stop_bg = stop_flag.clone();
        let d3d_bg = d3d11_slot.clone();

        std::thread::Builder::new()
            .name("zerocast-session-rt".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("tokio runtime");
                rt.block_on(run_session_supervisor(
                    d3d_bg,
                    proxy,
                    cmd_rx,
                    disc_bg,
                    status_bg,
                    folders_bg,
                    transfers_bg,
                    stop_bg,
                ));
            })
            .expect("spawn session thread");

        let bridge = Self {
            cmd_tx,
            proxy: Some(proxy_for_ui),
            next_session_id: AtomicU64::new(1),
            sessions,
            discovered,
            daemon_info,
            sync_folders,
            daemon_transfers,
            stop_flag,
            d3d11_ctx: d3d11_slot,
        };
        bridge.refresh_ipc();
        bridge
    }

    pub fn update_d3d11_context(&self, ctx: D3D11Context) {
        *self.d3d11_ctx.write() = Some(ctx);
    }

    pub fn clear_d3d11_context(&self) {
        *self.d3d11_ctx.write() = None;
    }

    pub fn open_session(
        &self,
        req: ConnectRequest,
        display_name: String,
    ) -> Arc<RemoteSessionHandle> {
        let id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let (sess_tx, sess_rx) = mpsc::unbounded_channel();
        let handle = Arc::new(RemoteSessionHandle {
            id,
            addr: req.addr,
            _server_key: req.server_key.clone(),
            display_name: RwLock::new(display_name),
            state: Arc::new(RwLock::new(ConnectionState::Connecting)),
            metrics: Arc::new(RwLock::new(SessionMetrics::default())),
            latest_frame: Arc::new(Mutex::new(None)),
            transfers: Arc::new(RwLock::new(Vec::new())),
            pending_mouse_dx: AtomicI32::new(0),
            pending_mouse_dy: AtomicI32::new(0),
            mouse_flush_pending: AtomicBool::new(false),
            cmd_tx: sess_tx,
        });
        self.sessions.write().insert(id, handle.clone());
        let _ = self.cmd_tx.send(SupervisorCmd::StartSession {
            id,
            req,
            handle: handle.clone(),
            cmd_rx: sess_rx,
        });
        handle
    }

    pub fn close_session(&self, id: SessionId) {
        if let Some(handle) = self.sessions.write().remove(&id) {
            handle.disconnect();
        }
        let _ = self.cmd_tx.send(SupervisorCmd::StopSession(id));
    }

    pub fn close_all_sessions(&self) {
        let ids: Vec<SessionId> = self.sessions.read().keys().copied().collect();
        for id in ids {
            if let Some(handle) = self.sessions.write().remove(&id) {
                handle.disconnect();
            }
        }
        let _ = self.cmd_tx.send(SupervisorCmd::StopAllSessions);
    }

    pub fn find_session_by_addr(&self, addr: SocketAddr) -> Option<Arc<RemoteSessionHandle>> {
        self.sessions
            .read()
            .values()
            .find(|s| s.addr == addr)
            .cloned()
    }

    pub fn active_sessions(&self) -> Vec<Arc<RemoteSessionHandle>> {
        let mut list: Vec<_> = self.sessions.read().values().cloned().collect();
        list.sort_by_key(|s| s.id);
        list
    }

    pub fn refresh_ipc(&self) {
        let _ = self.cmd_tx.send(SupervisorCmd::RefreshIpc);
    }

    pub fn send_ipc(&self, req: IpcRequest) {
        let _ = self.cmd_tx.send(SupervisorCmd::SendIpc(req));
    }

    pub fn set_hub_visible(&self, visible: bool) {
        let _ = self.cmd_tx.send(SupervisorCmd::SetHubVisible(visible));
    }

    pub fn proxy_clone(&self) -> Option<EventLoopProxy<AppWakeup>> {
        self.proxy.clone()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn send_ipc_ensuring_sync(
        &self,
        req: IpcRequest,
        screen_password: String,
        sync_password: String,
        quic_port: u16,
        udp_port: u16,
        recv_dir: String,
        run_as_admin: bool,
    ) {
        let _ = self.cmd_tx.send(SupervisorCmd::SendIpcEnsuringSync {
            req,
            screen_password,
            sync_password,
            quic_port,
            udp_port,
            recv_dir,
            run_as_admin,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_capabilities(
        &self,
        screen_sharing: bool,
        file_sync: bool,
        screen_password: String,
        sync_password: String,
        quic_port: u16,
        udp_port: u16,
        recv_dir: String,
        run_as_admin: bool,
    ) {
        let _ = self.cmd_tx.send(SupervisorCmd::ApplyCapabilities {
            screen_sharing,
            file_sync,
            preserve_screen_sharing: false,
            screen_password,
            sync_password,
            quic_port,
            udp_port,
            recv_dir,
            run_as_admin,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_sync_auto_start(
        &self,
        screen_password: String,
        sync_password: String,
        quic_port: u16,
        udp_port: u16,
        recv_dir: String,
        run_as_admin: bool,
    ) {
        let _ = self.cmd_tx.send(SupervisorCmd::ApplyCapabilities {
            screen_sharing: false,
            file_sync: true,
            preserve_screen_sharing: true,
            screen_password,
            sync_password,
            quic_port,
            udp_port,
            recv_dir,
            run_as_admin,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn restart_daemon_with_elevation(
        &self,
        screen_sharing: bool,
        file_sync: bool,
        screen_password: String,
        sync_password: String,
        quic_port: u16,
        udp_port: u16,
        recv_dir: String,
        elevated: bool,
    ) {
        let _ = self.cmd_tx.send(SupervisorCmd::RestartDaemon {
            screen_sharing,
            file_sync,
            screen_password,
            sync_password,
            quic_port,
            udp_port,
            recv_dir,
            elevated,
        });
    }

    pub fn clear_transfer_history(&self) {
        self.daemon_transfers
            .write()
            .retain(|t| !t.done && t.error.is_none());
        for sess in self.active_sessions() {
            sess.transfers
                .write()
                .retain(|t| !t.done && t.error.is_none());
        }
        self.send_ipc(IpcRequest::ClearTransfers);
    }

    pub fn shutdown(&self) {
        self.stop_flag.store(true, Ordering::Release);
        self.close_all_sessions();
    }

    #[cfg(test)]
    pub(crate) fn new_for_test() -> Self {
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        Self {
            cmd_tx,
            proxy: None,
            next_session_id: AtomicU64::new(1),
            sessions: Arc::new(RwLock::new(HashMap::new())),
            discovered: Arc::new(RwLock::new(Vec::new())),
            daemon_info: Arc::new(RwLock::new(DaemonStatusInfo::default())),
            sync_folders: Arc::new(RwLock::new(Vec::new())),
            daemon_transfers: Arc::new(RwLock::new(Vec::new())),
            stop_flag: Arc::new(AtomicBool::new(false)),
            d3d11_ctx: Arc::new(RwLock::new(None)),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_mock_session_for_test(
        &self,
        addr: SocketAddr,
        display_name: &str,
        state: ConnectionState,
    ) -> Arc<RemoteSessionHandle> {
        let id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let handle = Arc::new(RemoteSessionHandle {
            id,
            addr,
            _server_key: addr.to_string(),
            display_name: RwLock::new(display_name.to_string()),
            state: Arc::new(RwLock::new(state)),
            metrics: Arc::new(RwLock::new(SessionMetrics::default())),
            latest_frame: Arc::new(Mutex::new(None)),
            transfers: Arc::new(RwLock::new(Vec::new())),
            pending_mouse_dx: AtomicI32::new(0),
            pending_mouse_dy: AtomicI32::new(0),
            mouse_flush_pending: AtomicBool::new(false),
            cmd_tx,
        });
        self.sessions.write().insert(id, handle.clone());
        handle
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

const IPC_ACCESS_DENIED_MSG: &str = "ZeroCast daemon is already running with restricted permissions (IPC access denied). Stop the existing daemon/service or run ZeroCast as Administrator.";

fn is_ipc_permission_denied(err: &zerocast_net::NetError) -> bool {
    matches!(err, zerocast_net::NetError::Io(io_err) if io_err.kind() == std::io::ErrorKind::PermissionDenied)
}

fn format_daemon_launch_poll_error(last_err: Option<zerocast_net::NetError>) -> String {
    match last_err {
        Some(err) if is_ipc_permission_denied(&err) => IPC_ACCESS_DENIED_MSG.to_string(),
        Some(err) => format!("zerocast-daemon did not respond after launch: {err}"),
        None => "zerocast-daemon did not respond after launch.".to_string(),
    }
}

fn has_live_child(slot: &mut Option<Child>) -> bool {
    if let Some(mut child) = slot.take()
        && child.try_wait().ok().flatten().is_none()
    {
        *slot = Some(child);
        return true;
    }
    false
}

fn apply_status_poll_result(
    prev: &DaemonStatusInfo,
    resp: Result<IpcResponse, zerocast_net::NetError>,
) -> Option<DaemonStatusInfo> {
    match resp {
        Ok(IpcResponse::Status {
            server_name,
            quic_port,
            udp_port,
            screen_sharing_enabled,
            file_sync_enabled,
            recv_dir,
            active_streams,
            qos_limit_bps,
            sync_folders: folder_count,
            elevated,
            running_as_service,
        }) => Some(DaemonStatusInfo {
            queried: true,
            online: true,
            server_name,
            quic_port,
            udp_port,
            screen_sharing_enabled,
            file_sync_enabled,
            recv_dir,
            active_streams,
            qos_limit_bps,
            sync_folders: folder_count,
            elevated,
            running_as_service,
            last_error: None,
            last_ipc_error: prev.last_ipc_error.clone(),
        }),
        Ok(IpcResponse::Error { message }) => {
            let mut d = prev.clone();
            d.queried = true;
            d.online = false;
            d.screen_sharing_enabled = false;
            d.file_sync_enabled = false;
            d.elevated = false;
            d.running_as_service = false;
            d.last_error = Some(message);
            Some(d)
        }
        Ok(_) => None,
        Err(err) => {
            let mut d = prev.clone();
            d.queried = true;
            d.online = false;
            d.screen_sharing_enabled = false;
            d.file_sync_enabled = false;
            d.active_streams = 0;
            d.qos_limit_bps = None;
            d.sync_folders = 0;
            d.elevated = false;
            d.running_as_service = false;
            d.last_error = Some(err.to_string());
            Some(d)
        }
    }
}

async fn query_ipc_into(
    daemon_info: &Arc<RwLock<DaemonStatusInfo>>,
    sync_folders: &Arc<RwLock<Vec<SyncFolderSummary>>>,
    daemon_transfers: &Arc<RwLock<Vec<DaemonTransferSummary>>>,
    proxy: &EventLoopProxy<AppWakeup>,
) {
    let resp = send_ipc_request(IPC_PIPE_NAME, &IpcRequest::GetStatus).await;
    let next_status = {
        let prev = daemon_info.read();
        apply_status_poll_result(&prev, resp)
    };

    let mut changed = false;
    if let Some(next) = next_status
        && *daemon_info.read() != next
    {
        *daemon_info.write() = next;
        changed = true;
    }

    if daemon_info.read().online {
        if let Ok(IpcResponse::SyncFolders(list)) =
            send_ipc_request(IPC_PIPE_NAME, &IpcRequest::ListSyncFolders).await
            && *sync_folders.read() != list
        {
            *sync_folders.write() = list;
            changed = true;
        }
        if let Ok(IpcResponse::Transfers(list)) =
            send_ipc_request(IPC_PIPE_NAME, &IpcRequest::ListTransfers).await
            && *daemon_transfers.read() != list
        {
            *daemon_transfers.write() = list;
            changed = true;
        }
    } else if !sync_folders.read().is_empty() {
        sync_folders.write().clear();
        changed = true;
    }

    if changed {
        let _ = proxy.send_event(AppWakeup::HubStateChanged);
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_session_supervisor(
    d3d11_ctx: Arc<RwLock<Option<D3D11Context>>>,
    proxy: EventLoopProxy<AppWakeup>,
    mut cmd_rx: mpsc::UnboundedReceiver<SupervisorCmd>,
    discovered: Arc<RwLock<Vec<DiscoveredServer>>>,
    daemon_info: Arc<RwLock<DaemonStatusInfo>>,
    sync_folders: Arc<RwLock<Vec<SyncFolderSummary>>>,
    daemon_transfers: Arc<RwLock<Vec<DaemonTransferSummary>>>,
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
                let _ = p.send_event(AppWakeup::HubStateChanged);
            }
        });
    }

    let governor = Arc::new(BandwidthGovernor::default());
    let mut active_tasks: HashMap<SessionId, tokio::task::JoinHandle<()>> = HashMap::new();
    let daemon_lifecycle: Arc<tokio::sync::Mutex<Option<Child>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let mut hub_visible = true;
    let mut ipc_tick = tokio::time::interval(Duration::from_secs(2));
    ipc_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while !stop_flag.load(Ordering::Acquire) {
        tokio::select! {
            _ = ipc_tick.tick(), if hub_visible => {
                if daemon_info.read().online {
                    let d_w = daemon_info.clone();
                    let fl_w = sync_folders.clone();
                    let tr_w = daemon_transfers.clone();
                    let p = proxy.clone();
                    tokio::spawn(async move {
                        query_ipc_into(&d_w, &fl_w, &tr_w, &p).await;
                    });
                }
            }
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                match cmd {
                    SupervisorCmd::StartSession {
                        id,
                        req,
                        handle,
                        cmd_rx: mut sess_rx,
                    } => {
                        if let Some(prev) = active_tasks.remove(&id) {
                            prev.abort();
                        }
                        let ctx_slot = d3d11_ctx.clone();
                        let proxy_c = proxy.clone();
                        let gov_c = governor.clone();
                        let task = tokio::spawn(async move {
                            run_session_worker(ctx_slot, id, req, handle, &mut sess_rx, proxy_c, gov_c).await;
                        });
                        active_tasks.insert(id, task);
                    }
                    SupervisorCmd::StopSession(id) => {
                        if let Some(task) = active_tasks.remove(&id) {
                            task.abort();
                        }
                        let _ = proxy.send_event(AppWakeup::HubStateChanged);
                    }
                    SupervisorCmd::StopAllSessions => {
                        for (_, task) in active_tasks.drain() {
                            task.abort();
                        }
                        let _ = proxy.send_event(AppWakeup::HubStateChanged);
                    }
                    SupervisorCmd::RefreshIpc => {
                        let d_w = daemon_info.clone();
                        let fl_w = sync_folders.clone();
                        let tr_w = daemon_transfers.clone();
                        let p = proxy.clone();
                        tokio::spawn(async move {
                            query_ipc_into(&d_w, &fl_w, &tr_w, &p).await;
                        });
                    }
                    SupervisorCmd::SetHubVisible(vis) => {
                        if vis != hub_visible {
                            hub_visible = vis;
                            if hub_visible {
                                ipc_tick.reset();
                                if daemon_info.read().online {
                                    let d_w = daemon_info.clone();
                                    let fl_w = sync_folders.clone();
                                    let tr_w = daemon_transfers.clone();
                                    let p = proxy.clone();
                                    tokio::spawn(async move {
                                        query_ipc_into(&d_w, &fl_w, &tr_w, &p).await;
                                    });
                                }
                            }
                        }
                    }
                    SupervisorCmd::SendIpc(req) => {
                        let d_w = daemon_info.clone();
                        let fl_w = sync_folders.clone();
                        let tr_w = daemon_transfers.clone();
                        let p = proxy.clone();
                        tokio::spawn(async move {
                            match send_ipc_request(IPC_PIPE_NAME, &req).await {
                                Ok(IpcResponse::Error { message }) => {
                                    d_w.write().last_ipc_error = Some(message);
                                    let _ = p.send_event(AppWakeup::HubStateChanged);
                                }
                                Err(err) => {
                                    d_w.write().last_ipc_error = Some(err.to_string());
                                    let _ = p.send_event(AppWakeup::HubStateChanged);
                                }
                                Ok(_) => {
                                    d_w.write().last_ipc_error = None;
                                }
                            }
                            query_ipc_into(&d_w, &fl_w, &tr_w, &p).await;
                        });
                    }
                    SupervisorCmd::SendIpcEnsuringSync {
                        req,
                        screen_password,
                        sync_password,
                        quic_port,
                        udp_port,
                        recv_dir,
                        run_as_admin,
                    } => {
                        let lifecycle = daemon_lifecycle.clone();
                        let d_w = daemon_info.clone();
                        let fl_w = sync_folders.clone();
                        let tr_w = daemon_transfers.clone();
                        let p = proxy.clone();
                        tokio::spawn(async move {
                            let mut owned_child = lifecycle.lock().await;
                            let already_live = if has_live_child(&mut owned_child) {
                                true
                            } else {
                                match send_ipc_request(IPC_PIPE_NAME, &IpcRequest::GetStatus).await {
                                    Ok(_) => true,
                                    Err(err) if is_ipc_permission_denied(&err) => {
                                        d_w.write().last_ipc_error =
                                            Some(IPC_ACCESS_DENIED_MSG.to_string());
                                        let _ = p.send_event(AppWakeup::HubStateChanged);
                                        drop(owned_child);
                                        return;
                                    }
                                    Err(_) => false,
                                }
                            };
                            if !already_live {
                                let spawn_res = if run_as_admin {
                                    let sp = screen_password.clone();
                                    let syp = sync_password.clone();
                                    let rd = recv_dir.clone();
                                    tokio::task::spawn_blocking(move || {
                                        spawn_daemon_process_elevated(
                                            &sp, &syp, quic_port, udp_port, &rd, false, true,
                                        )
                                    })
                                    .await
                                    .unwrap_or_else(|e| Err(format!("Elevation task failed: {e}")))
                                    .map(|()| None)
                                } else {
                                    spawn_daemon_process(
                                        &screen_password,
                                        &sync_password,
                                        quic_port,
                                        udp_port,
                                        &recv_dir,
                                        false,
                                        true,
                                    )
                                    .map(Some)
                                };
                                match spawn_res {
                                    Ok(maybe_child) => {
                                        if let Some(child) = maybe_child {
                                            *owned_child = Some(child);
                                        }
                                    }
                                    Err(err) => {
                                        d_w.write().last_ipc_error = Some(err);
                                        let _ = p.send_event(AppWakeup::HubStateChanged);
                                        return;
                                    }
                                }
                                let attempts = if run_as_admin { 24 } else { 12 };
                                let mut reached = false;
                                let mut last_err = None;
                                for _ in 0..attempts {
                                    match send_ipc_request(IPC_PIPE_NAME, &IpcRequest::GetStatus)
                                        .await
                                    {
                                        Ok(_) => {
                                            reached = true;
                                            break;
                                        }
                                        Err(err) => last_err = Some(err),
                                    }
                                    tokio::time::sleep(Duration::from_millis(250)).await;
                                }
                                if !reached {
                                    d_w.write().last_ipc_error =
                                        Some(format_daemon_launch_poll_error(last_err));
                                    let _ = p.send_event(AppWakeup::HubStateChanged);
                                    drop(owned_child);
                                    query_ipc_into(&d_w, &fl_w, &tr_w, &p).await;
                                    return;
                                }
                            }
                            let _ = send_ipc_request(
                                IPC_PIPE_NAME,
                                &IpcRequest::SetPasswords {
                                    screen_password: Some(screen_password),
                                    sync_password: Some(sync_password),
                                },
                            )
                            .await;
                            if let Ok(IpcResponse::Status {
                                screen_sharing_enabled,
                                file_sync_enabled,
                                ..
                            }) = send_ipc_request(IPC_PIPE_NAME, &IpcRequest::GetStatus).await
                                && !file_sync_enabled
                            {
                                let _ = send_ipc_request(
                                    IPC_PIPE_NAME,
                                    &IpcRequest::SetCapabilities {
                                        screen_sharing_enabled,
                                        file_sync_enabled: true,
                                    },
                                )
                                .await;
                            }
                            match send_ipc_request(IPC_PIPE_NAME, &req).await {
                                Ok(IpcResponse::Error { message }) => {
                                    d_w.write().last_ipc_error = Some(message);
                                    let _ = p.send_event(AppWakeup::HubStateChanged);
                                }
                                Err(err) => {
                                    d_w.write().last_ipc_error = Some(err.to_string());
                                    let _ = p.send_event(AppWakeup::HubStateChanged);
                                }
                                Ok(_) => {
                                    d_w.write().last_ipc_error = None;
                                }
                            }
                            drop(owned_child);
                            query_ipc_into(&d_w, &fl_w, &tr_w, &p).await;
                        });
                    }
                    SupervisorCmd::ApplyCapabilities {
                        screen_sharing,
                        file_sync,
                        preserve_screen_sharing,
                        screen_password,
                        sync_password,
                        quic_port,
                        udp_port,
                        recv_dir,
                        run_as_admin,
                    } => {
                        let lifecycle = daemon_lifecycle.clone();
                        let d_w = daemon_info.clone();
                        let fl_w = sync_folders.clone();
                        let tr_w = daemon_transfers.clone();
                        let p = proxy.clone();
                        tokio::spawn(async move {
                            let mut owned_child = lifecycle.lock().await;
                            let _ = has_live_child(&mut owned_child);
                            if !screen_sharing && !file_sync {
                                let child_opt = owned_child.take();
                                let shutdown_res =
                                    send_ipc_request(IPC_PIPE_NAME, &IpcRequest::ShutdownDaemon)
                                        .await;
                                if let Some(mut c) = child_opt {
                                    tokio::time::sleep(Duration::from_millis(250)).await;
                                    let _ = tokio::task::spawn_blocking(move || {
                                        let _ = c.kill();
                                        let _ = c.wait();
                                    })
                                    .await;
                                }
                                if let Err(err) = shutdown_res
                                    && is_ipc_permission_denied(&err)
                                {
                                    d_w.write().last_ipc_error =
                                        Some(IPC_ACCESS_DENIED_MSG.to_string());
                                    let _ = p.send_event(AppWakeup::HubStateChanged);
                                } else {
                                    d_w.write().last_ipc_error = None;
                                }
                                tokio::time::sleep(Duration::from_millis(200)).await;
                                drop(owned_child);
                                query_ipc_into(&d_w, &fl_w, &tr_w, &p).await;
                            } else {
                                let mut live_caps: Option<(bool, bool)> = None;
                                let already_live = if has_live_child(&mut owned_child) {
                                    if preserve_screen_sharing
                                        && let Ok(IpcResponse::Status {
                                            screen_sharing_enabled,
                                            file_sync_enabled,
                                            ..
                                        }) =
                                            send_ipc_request(IPC_PIPE_NAME, &IpcRequest::GetStatus)
                                                .await
                                    {
                                        live_caps =
                                            Some((screen_sharing_enabled, file_sync_enabled));
                                    }
                                    true
                                } else {
                                    match send_ipc_request(IPC_PIPE_NAME, &IpcRequest::GetStatus)
                                        .await
                                    {
                                        Ok(IpcResponse::Status {
                                            screen_sharing_enabled,
                                            file_sync_enabled,
                                            ..
                                        }) => {
                                            live_caps =
                                                Some((screen_sharing_enabled, file_sync_enabled));
                                            true
                                        }
                                        Ok(_) => true,
                                        Err(err) if is_ipc_permission_denied(&err) => {
                                            d_w.write().last_ipc_error =
                                                Some(IPC_ACCESS_DENIED_MSG.to_string());
                                            let _ = p.send_event(AppWakeup::HubStateChanged);
                                            drop(owned_child);
                                            return;
                                        }
                                        Err(_) => false,
                                    }
                                };
                                if !already_live {
                                    let spawn_res = if run_as_admin {
                                        let sp = screen_password.clone();
                                        let syp = sync_password.clone();
                                        let rd = recv_dir.clone();
                                        tokio::task::spawn_blocking(move || {
                                            spawn_daemon_process_elevated(
                                                &sp,
                                                &syp,
                                                quic_port,
                                                udp_port,
                                                &rd,
                                                screen_sharing,
                                                file_sync,
                                            )
                                        })
                                        .await
                                        .unwrap_or_else(|e| {
                                            Err(format!("Elevation task failed: {e}"))
                                        })
                                        .map(|()| None)
                                    } else {
                                        spawn_daemon_process(
                                            &screen_password,
                                            &sync_password,
                                            quic_port,
                                            udp_port,
                                            &recv_dir,
                                            screen_sharing,
                                            file_sync,
                                        )
                                        .map(Some)
                                    };
                                    match spawn_res {
                                        Ok(maybe_child) => {
                                            if let Some(child) = maybe_child {
                                                *owned_child = Some(child);
                                            }
                                            d_w.write().last_ipc_error = None;
                                        }
                                        Err(err) => {
                                            d_w.write().last_ipc_error = Some(err);
                                            let _ = p.send_event(AppWakeup::HubStateChanged);
                                            return;
                                        }
                                    }
                                    let attempts = if run_as_admin { 24 } else { 12 };
                                    let mut reached = false;
                                    let mut last_err = None;
                                    for _ in 0..attempts {
                                        match send_ipc_request(
                                            IPC_PIPE_NAME,
                                            &IpcRequest::GetStatus,
                                        )
                                        .await
                                        {
                                            Ok(_) => {
                                                reached = true;
                                                break;
                                            }
                                            Err(err) => last_err = Some(err),
                                        }
                                        tokio::time::sleep(Duration::from_millis(250)).await;
                                    }
                                    if !reached {
                                        d_w.write().last_ipc_error =
                                            Some(format_daemon_launch_poll_error(last_err));
                                        let _ = p.send_event(AppWakeup::HubStateChanged);
                                    }
                                } else {
                                    if preserve_screen_sharing {
                                        let (live_screen, live_sync) =
                                            live_caps.unwrap_or((screen_sharing, false));
                                        if !live_sync {
                                            let _ = send_ipc_request(
                                                IPC_PIPE_NAME,
                                                &IpcRequest::SetCapabilities {
                                                    screen_sharing_enabled: live_screen,
                                                    file_sync_enabled: true,
                                                },
                                            )
                                            .await;
                                        }
                                    } else {
                                        let _ = send_ipc_request(
                                            IPC_PIPE_NAME,
                                            &IpcRequest::SetPasswords {
                                                screen_password: Some(screen_password),
                                                sync_password: Some(sync_password),
                                            },
                                        )
                                        .await;
                                        let _ = send_ipc_request(
                                            IPC_PIPE_NAME,
                                            &IpcRequest::SetCapabilities {
                                                screen_sharing_enabled: screen_sharing,
                                                file_sync_enabled: file_sync,
                                            },
                                        )
                                        .await;
                                    }
                                    d_w.write().last_ipc_error = None;
                                }
                                drop(owned_child);
                                query_ipc_into(&d_w, &fl_w, &tr_w, &p).await;
                            }
                        });
                    }
                    SupervisorCmd::RestartDaemon {
                        screen_sharing,
                        file_sync,
                        screen_password,
                        sync_password,
                        quic_port,
                        udp_port,
                        recv_dir,
                        elevated,
                    } => {
                        let lifecycle = daemon_lifecycle.clone();
                        let d_w = daemon_info.clone();
                        let fl_w = sync_folders.clone();
                        let tr_w = daemon_transfers.clone();
                        let p = proxy.clone();
                        tokio::spawn(async move {
                            let mut owned_child = lifecycle.lock().await;
                            let child_opt = owned_child.take();
                            let _ = send_ipc_request(IPC_PIPE_NAME, &IpcRequest::ShutdownDaemon)
                                .await;
                            if let Some(mut c) = child_opt {
                                tokio::time::sleep(Duration::from_millis(250)).await;
                                let _ = tokio::task::spawn_blocking(move || {
                                    let _ = c.kill();
                                    let _ = c.wait();
                                })
                                .await;
                            }
                            tokio::time::sleep(Duration::from_millis(350)).await;

                            let sp = screen_password.clone();
                            let syp = sync_password.clone();
                            let rd = recv_dir.clone();
                            let launch_res = if elevated {
                                tokio::task::spawn_blocking(move || {
                                    spawn_daemon_process_elevated(
                                        &sp,
                                        &syp,
                                        quic_port,
                                        udp_port,
                                        &rd,
                                        screen_sharing,
                                        file_sync,
                                    )
                                })
                                .await
                                .unwrap_or_else(|e| Err(format!("Elevation task failed: {e}")))
                                .map(|()| None)
                            } else {
                                spawn_daemon_process(
                                    &sp,
                                    &syp,
                                    quic_port,
                                    udp_port,
                                    &rd,
                                    screen_sharing,
                                    file_sync,
                                )
                                .map(Some)
                            };

                            match launch_res {
                                Ok(maybe_child) => {
                                    if let Some(child) = maybe_child {
                                        *owned_child = Some(child);
                                    }
                                    d_w.write().last_ipc_error = None;
                                    let mut reached = false;
                                    let mut last_err = None;
                                    for _ in 0..24 {
                                        match send_ipc_request(
                                            IPC_PIPE_NAME,
                                            &IpcRequest::GetStatus,
                                        )
                                        .await
                                        {
                                            Ok(_) => {
                                                reached = true;
                                                break;
                                            }
                                            Err(err) => last_err = Some(err),
                                        }
                                        tokio::time::sleep(Duration::from_millis(250)).await;
                                    }
                                    if !reached {
                                        d_w.write().last_ipc_error =
                                            Some(format_daemon_launch_poll_error(last_err));
                                        let _ = p.send_event(AppWakeup::HubStateChanged);
                                    }
                                    drop(owned_child);
                                    query_ipc_into(&d_w, &fl_w, &tr_w, &p).await;
                                }
                                Err(err) => {
                                    if elevated && (screen_sharing || file_sync)
                                        && let Ok(fallback_child) = spawn_daemon_process(
                                            &screen_password,
                                            &sync_password,
                                            quic_port,
                                            udp_port,
                                            &recv_dir,
                                            screen_sharing,
                                            file_sync,
                                        )
                                    {
                                        *owned_child = Some(fallback_child);
                                        tokio::time::sleep(Duration::from_millis(450)).await;
                                    }
                                    drop(owned_child);
                                    query_ipc_into(&d_w, &fl_w, &tr_w, &p).await;
                                    d_w.write().last_ipc_error = Some(err);
                                    let _ = p.send_event(AppWakeup::HubStateChanged);
                                }
                            }
                        });
                    }
                }
            }
        }
    }

    for (_, task) in active_tasks.drain() {
        task.abort();
    }
    if let Ok(mut guard) = daemon_lifecycle.try_lock()
        && let Some(mut child) = guard.take()
    {
        let _ = child.kill();
    }
    if let Some(b) = browser {
        b.shutdown();
    }
}

async fn run_session_worker(
    d3d11_ctx: Arc<RwLock<Option<D3D11Context>>>,
    session_id: SessionId,
    mut req: ConnectRequest,
    handle: Arc<RemoteSessionHandle>,
    sess_rx: &mut mpsc::UnboundedReceiver<RemoteSessionCmd>,
    proxy: EventLoopProxy<AppWakeup>,
    governor: Arc<BandwidthGovernor>,
) {
    loop {
        *handle.latest_frame.lock() = None;
        *handle.state.write() = ConnectionState::Connecting;
        let _ = proxy.send_event(AppWakeup::SessionStateChanged(session_id));
        let _ = proxy.send_event(AppWakeup::HubStateChanged);

        let mut attempt = 0u32;
        let mut backoff_secs = 1u64;
        let mut next_req: Option<ConnectRequest> = None;

        loop {
            let Some(active_d3d) = d3d11_ctx.read().clone() else {
                let wait = tokio::time::sleep(Duration::from_millis(100));
                tokio::pin!(wait);
                tokio::select! {
                    _ = &mut wait => continue,
                    cmd = sess_rx.recv() => match cmd {
                        Some(RemoteSessionCmd::Disconnect) | None => {
                            *handle.state.write() = ConnectionState::Disconnected;
                            let _ = proxy.send_event(AppWakeup::SessionStateChanged(session_id));
                            let _ = proxy.send_event(AppWakeup::HubStateChanged);
                            return;
                        }
                        Some(RemoteSessionCmd::Reconnect(r)) => {
                            next_req = Some(r);
                            break;
                        }
                        _ => continue,
                    }
                }
            };
            match run_active_session(
                active_d3d,
                session_id,
                req.clone(),
                &handle,
                sess_rx,
                proxy.clone(),
                governor.clone(),
            )
            .await
            {
                Ok(SessionOutcome::Disconnected) => {
                    *handle.latest_frame.lock() = None;
                    *handle.state.write() = ConnectionState::Disconnected;
                    let _ = proxy.send_event(AppWakeup::SessionStateChanged(session_id));
                    let _ = proxy.send_event(AppWakeup::HubStateChanged);
                    return;
                }
                Ok(SessionOutcome::Reconnect(new_req)) => {
                    next_req = Some(new_req);
                    break;
                }
                Err(err) => {
                    error!(?err, attempt, session_id, "session ended with error");
                    if !req.auto_reconnect || is_fatal_auth_error(&err) {
                        *handle.latest_frame.lock() = None;
                        *handle.state.write() = ConnectionState::Error(err.to_string());
                        let _ = proxy.send_event(AppWakeup::SessionStateChanged(session_id));
                        let _ = proxy.send_event(AppWakeup::HubStateChanged);
                        break;
                    }
                    attempt = attempt.saturating_add(1);
                    *handle.latest_frame.lock() = None;
                    *handle.state.write() = ConnectionState::Reconnecting {
                        server_name: handle.display_name.read().clone(),
                        attempt,
                        last_error: err.to_string(),
                    };
                    let _ = proxy.send_event(AppWakeup::SessionStateChanged(session_id));
                    let _ = proxy.send_event(AppWakeup::HubStateChanged);

                    let sleep = tokio::time::sleep(Duration::from_secs(backoff_secs));
                    tokio::pin!(sleep);
                    let mut reconnect_now = None;
                    let mut cancelled = false;
                    loop {
                        tokio::select! {
                            _ = &mut sleep => break,
                            cmd = sess_rx.recv() => match cmd {
                                Some(RemoteSessionCmd::Disconnect) | None => {
                                    cancelled = true;
                                    break;
                                }
                                Some(RemoteSessionCmd::Reconnect(r)) => {
                                    reconnect_now = Some(r);
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                    if cancelled {
                        *handle.state.write() = ConnectionState::Disconnected;
                        let _ = proxy.send_event(AppWakeup::SessionStateChanged(session_id));
                        let _ = proxy.send_event(AppWakeup::HubStateChanged);
                        return;
                    }
                    if let Some(r) = reconnect_now {
                        next_req = Some(r);
                        break;
                    }
                    backoff_secs = (backoff_secs * 2).min(10);
                }
            }
        }

        if let Some(r) = next_req {
            req = r;
            continue;
        }

        // Wait in Error state for user to click Retry or close window.
        while let Some(cmd) = sess_rx.recv().await {
            match cmd {
                RemoteSessionCmd::Reconnect(r) => {
                    req = r;
                    break;
                }
                RemoteSessionCmd::Disconnect => return,
                _ => {}
            }
        }
        if sess_rx.is_closed() {
            return;
        }
    }
}

enum SessionOutcome {
    Disconnected,
    Reconnect(ConnectRequest),
}

async fn run_active_session(
    d3d11_ctx: D3D11Context,
    session_id: SessionId,
    req: ConnectRequest,
    handle: &Arc<RemoteSessionHandle>,
    sess_rx: &mut mpsc::UnboundedReceiver<RemoteSessionCmd>,
    proxy: EventLoopProxy<AppWakeup>,
    governor: Arc<BandwidthGovernor>,
) -> anyhow::Result<SessionOutcome> {
    let config_dir = ServerIdentity::default_config_dir()?;
    let store = TofuStore::open(config_dir.join("known_servers.json"))?;

    let connect_fut = QuicClient::connect_and_authenticate(
        req.addr,
        &req.server_key,
        &req.password,
        ClientRole::Control,
        "ZeroCast-Client",
        store,
        true,
    );
    tokio::pin!(connect_fut);
    let mut client = loop {
        tokio::select! {
            res = &mut connect_fut => break res?,
            cmd = sess_rx.recv() => match cmd {
                Some(RemoteSessionCmd::Disconnect) | None => return Ok(SessionOutcome::Disconnected),
                Some(RemoteSessionCmd::Reconnect(r)) => return Ok(SessionOutcome::Reconnect(r)),
                Some(
                    RemoteSessionCmd::FlushMouseRel
                    | RemoteSessionCmd::Input(_)
                    | RemoteSessionCmd::SwitchMonitor(_)
                    | RemoteSessionCmd::SendFile { .. },
                ) => continue,
            }
        }
    };

    let server_name = client.session.peer_name.clone();
    *handle.display_name.write() = server_name.clone();
    let token = client.session.session_token;
    let udp_remote = SocketAddr::new(req.addr.ip(), client.session.server_udp_port);

    {
        let mut m = handle.metrics.write();
        m.monitors = client.session.monitors.clone();
        m.active_monitor = req.config.monitor_index;
        m.codec = Some(req.config.codec);
        m.width = 0;
        m.height = 0;
        m.fps = 0.0;
        m.decode_ms = 0.0;
        m.video_packets_rx = 0;
        m.reassembled_frames = 0;
        m.loss_evictions = 0;
        m.video_frames_rx = 0;
        m.last_video_error = None;
    }
    *handle.state.write() = ConnectionState::Connected {
        server_name: server_name.clone(),
    };
    let _ = proxy.send_event(AppWakeup::SessionStateChanged(session_id));
    let _ = proxy.send_event(AppWakeup::HubStateChanged);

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

    let _active_stream_guard = governor.track_active_stream();
    info!(session_id, %server_name, %udp_remote, "connected and streaming");

    let (vid_tx, mut vid_rx) = mpsc::channel::<EncodedVideoFrame>(4);
    let frame_slot = handle.latest_frame.clone();
    let metrics_dec = handle.metrics.clone();
    let proxy_dec = proxy.clone();
    let received_video_frame = Arc::new(AtomicBool::new(false));
    let received_dec = received_video_frame.clone();
    let codec = req.config.codec;
    std::thread::Builder::new()
        .name(format!("zerocast-dec-{session_id}"))
        .spawn(move || {
            zerocast_media::ensure_com_mta();
            let (mut decoder, mut using_software) = match MfVideoDecoder::new(&d3d11_ctx, codec) {
                Ok(d) => (d, false),
                Err(hw_err) => {
                    warn!(?hw_err, session_id, "MfVideoDecoder HW init failed; trying software MFT");
                    match MfVideoDecoder::new_software(&d3d11_ctx, codec) {
                        Ok(d) => (d, true),
                        Err(err) => {
                            error!(?err, session_id, "failed to initialize any MfVideoDecoder");
                            metrics_dec.write().last_video_error = Some(err.to_string());
                            let _ = proxy_dec.send_event(AppWakeup::SessionStateChanged(session_id));
                            return;
                        }
                    }
                }
            };
            let mut fps_frames = 0u32;
            let mut fps_window = Instant::now();
            let mut consecutive_decode_errors = 0u32;
            let mut logged_first_decoded = false;

            while let Some(frame) = vid_rx.blocking_recv() {
                let t0 = Instant::now();
                match decoder.decode_to_gpu(&frame) {
                    Ok(decoded) => {
                        consecutive_decode_errors = 0;
                        let decode_ms = t0.elapsed().as_secs_f32() * 1000.0;
                        for gpu_frame in decoded {
                            fps_frames += 1;
                            let w = gpu_frame.width;
                            let h = gpu_frame.height;
                            if !logged_first_decoded {
                                logged_first_decoded = true;
                                info!(
                                    session_id,
                                    width = w,
                                    height = h,
                                    decode_ms,
                                    "decoded first video frame on client"
                                );
                            }
                            received_dec.store(true, Ordering::Release);
                            *frame_slot.lock() = Some(gpu_frame);
                            let _ = proxy_dec.send_event(AppWakeup::SessionFrame(session_id));

                            let mut m = metrics_dec.write();
                            m.decode_ms = decode_ms;
                            m.width = w;
                            m.height = h;
                            m.video_frames_rx = m.video_frames_rx.saturating_add(1);
                            m.last_video_error = None;
                            let elapsed = fps_window.elapsed().as_secs_f32();
                            if elapsed >= 0.5 {
                                m.fps = fps_frames as f32 / elapsed;
                                fps_frames = 0;
                                fps_window = Instant::now();
                            }
                        }
                    }
                    Err(err) => {
                        consecutive_decode_errors += 1;
                        warn!(?err, session_id, consecutive_decode_errors, "MF decode_to_gpu error");
                        metrics_dec.write().last_video_error = Some(err.to_string());
                        if !using_software && consecutive_decode_errors >= 5 {
                            warn!(session_id, "switching video decoder to software MFT after consecutive errors");
                            match MfVideoDecoder::new_software(&d3d11_ctx, codec) {
                                Ok(sw) => {
                                    decoder = sw;
                                    using_software = true;
                                    consecutive_decode_errors = 0;
                                    received_dec.store(false, Ordering::Release);
                                    metrics_dec.write().last_video_error = None;
                                }
                                Err(sw_err) => {
                                    error!(?sw_err, session_id, "software decoder fallback failed");
                                    metrics_dec.write().last_video_error = Some(sw_err.to_string());
                                }
                            }
                        }
                    }
                }
            }
        })?;

    let mut audio_dec = OpusAudioDecoder::new().ok();
    let mut audio_player = if req.config.audio_enabled {
        WasapiAudioPlayer::new().ok()
    } else {
        None
    };

    let mut reassembler = VideoReassembler::new();
    let mut video_pkt_count = 0u64;
    let mut reassembled_count = 0u64;
    let mut loss_eviction_count = 0u64;
    let mut logged_first_pkt = false;
    let mut ping_ticks = 0u64;
    let epoch = Instant::now();
    let mut ping_tick = tokio::time::interval(Duration::from_millis(500));
    let mut clip_tick = tokio::time::interval(Duration::from_millis(300));
    let mut clipboard = ClipboardWatcher::new();
    let mut clip_seq = 1u64;
    let mut tx_seq = 0u64;
    let mut session_err: Option<anyhow::Error> = None;
    let mut outcome = SessionOutcome::Disconnected;
    let mut udp_rx_buf = [0u8; 2048];
    let mut udp_plaintext = Vec::with_capacity(2048);
    let mut udp_tx_datagram = Vec::with_capacity(UDP_MAX_PACKET_SIZE);
    let mut input_stack_buf = [0u8; 64];
    let _ = handle.take_pending_mouse_rel();
    const MOUSE_COALESCE_INTERVAL: Duration = Duration::from_millis(4);
    let mut last_mouse_rel_sent: Option<Instant> = None;
    let mut mouse_coalesce_deadline: Option<tokio::time::Instant> = None;
    let mut last_drop_idr_req: Option<Instant> = None;

    loop {
        tokio::select! {
            _ = async {
                match mouse_coalesce_deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending().await,
                }
            } => {
                mouse_coalesce_deadline = None;
                let (dx, dy) = handle.take_pending_mouse_rel();
                if dx != 0 || dy != 0 {
                    let evt = InputEventPayload::MouseMoveRel { dx, dy };
                    if let Ok(bytes) = encode_input_event_into(&evt, &mut input_stack_buf) {
                        let _ = udp
                            .send_packet_with_buf(
                                token,
                                UdpPacketType::InputEvent,
                                0,
                                0,
                                bytes,
                                &mut udp_tx_datagram,
                            )
                            .await;
                    }
                    last_mouse_rel_sent = Some(Instant::now());
                }
            }
            cmd = sess_rx.recv() => {
                match cmd {
                    Some(RemoteSessionCmd::Disconnect) | None => {
                        let _ = send_control_frame(&mut client.control_send, &ControlMessage::StopStream).await;
                        outcome = SessionOutcome::Disconnected;
                        break;
                    }
                    Some(RemoteSessionCmd::Reconnect(new_req)) => {
                        let _ = send_control_frame(&mut client.control_send, &ControlMessage::StopStream).await;
                        outcome = SessionOutcome::Reconnect(new_req);
                        break;
                    }
                    Some(RemoteSessionCmd::SwitchMonitor(monitor_index)) => {
                        received_video_frame.store(false, Ordering::Release);
                        reassembler.reset();
                        handle.metrics.write().active_monitor = monitor_index;
                        send_control_frame(
                            &mut client.control_send,
                            &ControlMessage::SwitchMonitor { monitor_index },
                        ).await?;
                    }
                    Some(RemoteSessionCmd::FlushMouseRel) => {
                        let elapsed = last_mouse_rel_sent.map(|t| t.elapsed());
                        if elapsed.is_none_or(|e| e >= MOUSE_COALESCE_INTERVAL) {
                            mouse_coalesce_deadline = None;
                            let (dx, dy) = handle.take_pending_mouse_rel();
                            if dx != 0 || dy != 0 {
                                let evt = InputEventPayload::MouseMoveRel { dx, dy };
                                if let Ok(bytes) = encode_input_event_into(&evt, &mut input_stack_buf) {
                                    let _ = udp
                                        .send_packet_with_buf(
                                            token,
                                            UdpPacketType::InputEvent,
                                            0,
                                            0,
                                            bytes,
                                            &mut udp_tx_datagram,
                                        )
                                        .await;
                                }
                                last_mouse_rel_sent = Some(Instant::now());
                            }
                        } else if mouse_coalesce_deadline.is_none()
                            && let Some(e) = elapsed
                        {
                            mouse_coalesce_deadline = Some(
                                tokio::time::Instant::now()
                                    + MOUSE_COALESCE_INTERVAL.saturating_sub(e),
                            );
                        }
                    }
                    Some(RemoteSessionCmd::Input(input_evt)) => {
                        mouse_coalesce_deadline = None;
                        let (dx, dy) = handle.take_pending_mouse_rel();
                        if dx != 0 || dy != 0 {
                            let rel_evt = InputEventPayload::MouseMoveRel { dx, dy };
                            if let Ok(bytes) = encode_input_event_into(&rel_evt, &mut input_stack_buf) {
                                let _ = udp
                                    .send_packet_with_buf(
                                        token,
                                        UdpPacketType::InputEvent,
                                        0,
                                        0,
                                        bytes,
                                        &mut udp_tx_datagram,
                                    )
                                    .await;
                            }
                            last_mouse_rel_sent = Some(Instant::now());
                        }
                        if let Ok(bytes) = encode_input_event_into(&input_evt, &mut input_stack_buf) {
                            let _ = udp
                                .send_packet_with_buf(
                                    token,
                                    UdpPacketType::InputEvent,
                                    0,
                                    0,
                                    bytes,
                                    &mut udp_tx_datagram,
                                )
                                .await;
                        }
                    }
                    Some(RemoteSessionCmd::SendFile {
                        path: file_path,
                        drop_target,
                    }) => {
                        tx_seq += 1;
                        let tid = format!("drop-{session_id}-{tx_seq}");
                        let file_name = file_path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("file")
                            .to_string();
                        let total_bytes = std::fs::metadata(&file_path).map(|m| m.len()).unwrap_or(0);
                        handle
                            .transfers
                            .write()
                            .push(TransferStatus::new_active(tid.clone(), file_name, total_bytes));
                        let qconn = client.connection.clone();
                        let gov_t = governor.clone();
                        let tx_list = handle.transfers.clone();
                        let p_tx = proxy.clone();
                        tokio::spawn(async move {
                            let mut last_notify = Instant::now() - Duration::from_millis(100);
                            let res = send_file_resumable_at(
                                &qconn,
                                &file_path,
                                &tid,
                                drop_target,
                                &gov_t,
                                |prog| {
                                    if last_notify.elapsed() < Duration::from_millis(100)
                                        && prog.transferred_bytes < prog.total_bytes
                                    {
                                        return;
                                    }
                                    last_notify = Instant::now();
                                    let mut list = tx_list.write();
                                    if let Some(entry) =
                                        list.iter_mut().find(|e| e.transfer_id == tid)
                                    {
                                        entry.transferred_bytes = prog.transferred_bytes;
                                        entry.total_bytes = prog.total_bytes;
                                    }
                                    let _ = p_tx.send_event(AppWakeup::SessionStateChanged(
                                        session_id,
                                    ));
                                },
                            )
                            .await;
                            let mut list = tx_list.write();
                            if let Some(entry) = list.iter_mut().find(|e| e.transfer_id == tid) {
                                entry.mark_finished(res.err().map(|e| e.to_string()));
                            }
                            let _ = p_tx.send_event(AppWakeup::SessionStateChanged(session_id));
                        });
                    }
                }
            }
            ctrl_in = recv_control_frame(&mut client.control_recv) => {
                match ctrl_in {
                    Ok(ControlMessage::ClipboardText { text, .. }) => {
                        let _ = clipboard.apply_remote_text(&text);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        warn!(?err, session_id, "QUIC control channel closed");
                        session_err = Some(anyhow::anyhow!("QUIC control channel closed: {err}"));
                        break;
                    }
                }
            }
            pkt = udp.recv_packet_into(&mut udp_rx_buf, &mut udp_plaintext) => {
                let (hdr, _) = match pkt {
                    Ok(p) => p,
                    Err(err) => {
                        session_err = Some(anyhow::anyhow!("UDP receive failed: {err}"));
                        break;
                    }
                };
                let payload = &udp_plaintext;
                match hdr.packet_type {
                    UdpPacketType::VideoData | UdpPacketType::VideoFecParity => {
                        video_pkt_count = video_pkt_count.saturating_add(1);
                        if video_pkt_count == 1 || video_pkt_count.is_multiple_of(30) {
                            handle.metrics.write().video_packets_rx = video_pkt_count;
                        }
                        if payload.len() >= VideoChunkHeader::SIZE {
                            let chunk_res = VideoChunkHeader::decode(&payload[..VideoChunkHeader::SIZE])
                                .and_then(|chunk_hdr| {
                                    if !logged_first_pkt {
                                        logged_first_pkt = true;
                                        info!(
                                            session_id,
                                            frame_id = chunk_hdr.frame_id,
                                            frag_total = chunk_hdr.frag_total,
                                            fec_total = chunk_hdr.fec_total,
                                            "received first encrypted UDP video packet"
                                        );
                                    }
                                    let is_parity = hdr.packet_type == UdpPacketType::VideoFecParity;
                                    reassembler.push_chunk(
                                        is_parity,
                                        chunk_hdr,
                                        &payload[VideoChunkHeader::SIZE..],
                                    )
                                });
                            match chunk_res {
                                Ok(out) => {
                                    if let Some(last_good) = out.unrecoverable_loss {
                                        loss_eviction_count = loss_eviction_count.saturating_add(1);
                                        handle.metrics.write().loss_evictions = loss_eviction_count;
                                        if loss_eviction_count == 1
                                            || loss_eviction_count.is_multiple_of(20)
                                        {
                                            warn!(
                                                session_id,
                                                last_good,
                                                loss_evictions = loss_eviction_count,
                                                "unrecoverable UDP video loss; requesting IDR"
                                            );
                                        }
                                        let _ = udp
                                            .send_feedback_with_buf(
                                                token,
                                                &FeedbackPayload::RequestIdr {
                                                    last_good_frame: last_good,
                                                },
                                                &mut udp_tx_datagram,
                                            )
                                            .await;
                                    }
                                    if let Some(frame) = out.completed {
                                        reassembled_count = reassembled_count.saturating_add(1);
                                        if reassembled_count == 1
                                            || reassembled_count.is_multiple_of(15)
                                        {
                                            handle.metrics.write().reassembled_frames =
                                                reassembled_count;
                                        }
                                        if reassembled_count == 1 {
                                            info!(
                                                session_id,
                                                frame_id = frame.frame_id,
                                                bytes = frame.data.len(),
                                                is_keyframe = frame.is_keyframe,
                                                "reassembled first video frame on client"
                                            );
                                        }
                                        let enc_frame = EncodedVideoFrame {
                                            frame_id: frame.frame_id,
                                            pts_us: frame.pts_us,
                                            is_keyframe: frame.is_keyframe,
                                            codec: frame.codec,
                                            data: frame.data.into(),
                                        };
                                        if let Err(mpsc::error::TrySendError::Full(dropped)) =
                                            vid_tx.try_send(enc_frame)
                                        {
                                            if dropped.is_keyframe {
                                                if tokio::time::timeout(
                                                    Duration::from_millis(50),
                                                    vid_tx.send(dropped),
                                                )
                                                .await
                                                .is_err()
                                                {
                                                    let _ = udp
                                                        .send_feedback_with_buf(
                                                            token,
                                                            &FeedbackPayload::RequestIdr {
                                                                last_good_frame: reassembler
                                                                    .last_good_frame(),
                                                            },
                                                            &mut udp_tx_datagram,
                                                        )
                                                        .await;
                                                }
                                            } else if last_drop_idr_req.is_none_or(|t| {
                                                t.elapsed() >= Duration::from_millis(250)
                                            }) {
                                                last_drop_idr_req = Some(Instant::now());
                                                warn!(
                                                    session_id,
                                                    frame_id = dropped.frame_id,
                                                    "video decoder queue full; dropping non-IDR frame and requesting IDR"
                                                );
                                                let _ = udp
                                                    .send_feedback_with_buf(
                                                        token,
                                                        &FeedbackPayload::RequestIdr {
                                                            last_good_frame: reassembler
                                                                .last_good_frame(),
                                                        },
                                                        &mut udp_tx_datagram,
                                                    )
                                                    .await;
                                            }
                                        }
                                    }
                                }
                                Err(err) => {
                                    warn!(?err, session_id, "video chunk reassembly error; resetting and requesting IDR");
                                    reassembler.reset();
                                    let _ = udp
                                        .send_feedback_with_buf(
                                            token,
                                            &FeedbackPayload::RequestIdr { last_good_frame: 0 },
                                            &mut udp_tx_datagram,
                                        )
                                        .await;
                                    let _ = send_control_frame(
                                        &mut client.control_send,
                                        &ControlMessage::RequestIdr { last_good_frame: 0 },
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                    UdpPacketType::AudioOpus => {
                        if let (Some(dec), Some(player)) = (&mut audio_dec, &mut audio_player)
                            && payload.len() > AudioOpusHeader::SIZE
                            && let Ok(pcm) = dec.decode_frame_ref(&payload[AudioOpusHeader::SIZE..])
                        {
                            player.write_f32(pcm);
                        }
                    }
                    UdpPacketType::Feedback => {
                        if let Ok(FeedbackPayload::Pong { echoed_sent_us, .. }) = postcard::from_bytes(payload) {
                            let now_us = epoch.elapsed().as_micros() as u64;
                            if now_us >= echoed_sent_us {
                                handle.metrics.write().rtt_ms = (now_us - echoed_sent_us) as f32 / 1000.0;
                            }
                        }
                    }
                    UdpPacketType::InputEvent => {}
                }
            }
            _ = ping_tick.tick() => {
                ping_ticks = ping_ticks.saturating_add(1);
                let sent_us = epoch.elapsed().as_micros() as u64;
                let _ = udp
                    .send_feedback_with_buf(
                        token,
                        &FeedbackPayload::Ping { sent_us },
                        &mut udp_tx_datagram,
                    )
                    .await;
                if !received_video_frame.load(Ordering::Acquire) {
                    {
                        let mut m = handle.metrics.write();
                        m.video_packets_rx = video_pkt_count;
                        m.reassembled_frames = reassembled_count;
                        m.loss_evictions = loss_eviction_count;
                    }
                    let _ = proxy.send_event(AppWakeup::SessionStateChanged(session_id));
                    if ping_ticks.is_multiple_of(6) {
                        let m = handle.metrics.read().clone();
                        warn!(
                            session_id,
                            rtt_ms = m.rtt_ms,
                            video_packets_rx = m.video_packets_rx,
                            reassembled_frames = m.reassembled_frames,
                            loss_evictions = m.loss_evictions,
                            video_frames_rx = m.video_frames_rx,
                            last_video_error = ?m.last_video_error,
                            "still waiting for first video frame"
                        );
                    }
                    let _ = udp
                        .send_feedback_with_buf(
                            token,
                            &FeedbackPayload::ClientHelloHolePunch,
                            &mut udp_tx_datagram,
                        )
                        .await;
                    let _ = udp
                        .send_feedback_with_buf(
                            token,
                            &FeedbackPayload::RequestIdr { last_good_frame: 0 },
                            &mut udp_tx_datagram,
                        )
                        .await;
                    let _ = send_control_frame(&mut client.control_send, &ControlMessage::RequestIdr { last_good_frame: 0 }).await;
                }
            }
            _ = clip_tick.tick() => {
                if let Ok(Some(text)) = clipboard.poll_local_change() {
                    clip_seq += 1;
                    let _ = send_control_frame(&mut client.control_send, &ControlMessage::ClipboardText { seq: clip_seq, text }).await;
                }
            }
        }
    }

    client.connection.close(0u32.into(), b"disconnect");
    if let Some(err) = session_err {
        return Err(err);
    }
    Ok(outcome)
}

#[cfg(test)]
mod status_tests {
    use super::*;

    #[test]
    fn daemon_status_preserves_last_ipc_error_across_status_update() {
        let prev = DaemonStatusInfo {
            queried: true,
            online: true,
            last_ipc_error: Some("UAC cancelled".to_string()),
            ..Default::default()
        };
        let next = apply_status_poll_result(
            &prev,
            Ok(IpcResponse::Status {
                server_name: "Host".to_string(),
                quic_port: 27800,
                udp_port: 27801,
                screen_sharing_enabled: false,
                file_sync_enabled: true,
                recv_dir: r"D:\Inbox".to_string(),
                active_streams: 0,
                qos_limit_bps: None,
                sync_folders: 1,
                elevated: false,
                running_as_service: false,
            }),
        )
        .expect("status response updates info");
        assert!(next.online);
        assert_eq!(next.last_error, None);
        assert_eq!(next.last_ipc_error.as_deref(), Some("UAC cancelled"));

        let offline = apply_status_poll_result(
            &next,
            Err(zerocast_net::NetError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "pipe closed",
            ))),
        )
        .expect("error response updates info");
        assert!(!offline.online);
        assert_eq!(offline.last_error.as_deref(), Some("I/O error: pipe closed"));
        assert_eq!(offline.last_ipc_error.as_deref(), Some("UAC cancelled"));
    }

    #[test]
    fn ipc_permission_denied_detection_and_poll_error_message() {
        let denied = zerocast_net::NetError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "access denied",
        ));
        let not_found = zerocast_net::NetError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "pipe missing",
        ));
        assert!(is_ipc_permission_denied(&denied));
        assert!(!is_ipc_permission_denied(&not_found));
        assert_eq!(
            format_daemon_launch_poll_error(Some(denied)),
            IPC_ACCESS_DENIED_MSG
        );
        assert_eq!(
            format_daemon_launch_poll_error(Some(not_found)),
            "zerocast-daemon did not respond after launch: I/O error: pipe missing"
        );
        assert_eq!(
            format_daemon_launch_poll_error(None),
            "zerocast-daemon did not respond after launch."
        );
    }
}
