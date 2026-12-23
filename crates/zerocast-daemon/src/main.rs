mod cli_commands;
mod drop_target;
mod service;

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use clap::{ArgAction, Parser, Subcommand};
use notify::RecommendedWatcher;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use zerocast_input::{ClipboardWatcher, MonitorRect, Win32InputInjector, decode_input_event};
use zerocast_media::{MediaFanoutBroker, enumerate_monitors};
use zerocast_net::{
    BandwidthGovernor, ClientConnection, IpcPipeServer, MdnsAdvertiser, QuicClient, QuicServer,
    ServerIdentity, TofuStore, UdpSessionState, UdpTransport, atomic_write_file,
    generate_random_secret, load_daemon_secrets, protect_secret_machine, protect_secret_user,
    recv_control_frame, save_daemon_secrets, send_control_frame, service_secrets_path,
    unprotect_secret,
};
use zerocast_protocol::{
    AudioOpusHeader, ClientRole, ControlMessage, DEFAULT_QUIC_PORT, DEFAULT_UDP_PORT,
    DaemonTransferSummary, FeedbackPayload, IPC_PIPE_NAME, IpcRequest, IpcResponse, MonitorInfo,
    StreamConfig, SyncFolderSummary, SyncPeerConfig, SyncPeerState, UdpPacketType,
    cert_fingerprint_prefix_hex,
};
use zerocast_sync::{
    FolderSyncEngine, SYNC_STREAM_MAGIC, SyncError, SyncFolderConfig, SyncIndex, SyncMessage,
    SyncMode, TRANSFER_STREAM_MAGIC, TransferMessage, receive_file_resumable_with_resolver,
    wire::{recv_sync_frame, send_sync_frame},
};
use crate::cli_commands::{
    run_discover, run_ping, run_send_file, run_status, run_sync_once, send_file_resumable_tracked,
};

#[derive(Parser)]
#[command(
    name = "zerocast-daemon",
    about = "ZeroCast background server daemon (Media, Input, Sync, QoS, Named Pipe IPC)"
)]
struct Cli {
    /// Run in user-session daemon mode (alias for `server` with defaults).
    #[arg(long, global = true)]
    user_daemon: bool,

    /// Run under Windows Service Control Manager (Session-0 Service).
    #[arg(long, global = true)]
    service: bool,

    /// Internal: run as Session-1 SYSTEM worker spawned by ZeroCastService.
    #[arg(long, global = true, hide = true)]
    service_worker: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the ZeroCast Server QUIC/UDP listener, media fan-out, sync engine, and IPC pipe.
    #[command(alias = "host")]
    Server {
        #[arg(long, default_value_t = SocketAddr::from(([0, 0, 0, 0], DEFAULT_QUIC_PORT)))]
        bind: SocketAddr,
        #[arg(long, default_value_t = DEFAULT_UDP_PORT)]
        udp_port: u16,
        #[arg(long)]
        password: Option<String>,
        #[arg(long)]
        sync_password: Option<String>,
        #[arg(long)]
        secrets_file: Option<PathBuf>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        no_mdns: bool,
        #[arg(long)]
        recv_dir: Option<PathBuf>,
        #[arg(long, default_value_t = true, action = ArgAction::Set)]
        screen_sharing: bool,
        #[arg(long, default_value_t = true, action = ArgAction::Set)]
        file_sync: bool,
    },
    /// Install ZeroCast as a Windows Session-0 Service (requires Administrator).
    InstallService {
        #[arg(long, default_value = "zerocast")]
        password: String,
        #[arg(long)]
        sync_password: Option<String>,
        #[arg(long, default_value_t = DEFAULT_QUIC_PORT)]
        quic_port: u16,
        #[arg(long, default_value_t = DEFAULT_UDP_PORT)]
        udp_port: u16,
    },
    /// Stop and remove the ZeroCast Windows Service (requires Administrator).
    UninstallService,
    /// Discover ZeroCast Servers on the local network via mDNS-SD.
    Discover {
        #[arg(long, default_value_t = 3)]
        timeout_secs: u64,
    },
    /// Connect to a ZeroCast Server via QUIC + PSK auth and measure encrypted UDP RTT.
    Ping {
        #[arg(long)]
        addr: SocketAddr,
        #[arg(long)]
        password: String,
        #[arg(long, default_value_t = 5)]
        count: u32,
    },
    /// Send a file to a ZeroCast Server with chunk-level resume and BLAKE3 verification.
    SendFile {
        #[arg(long)]
        addr: SocketAddr,
        #[arg(long)]
        password: String,
        #[arg(long)]
        file: PathBuf,
    },
    /// Run a folder sync pass with a ZeroCast Server.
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
    udp_peer: Option<SocketAddr>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct PersistedDaemonState {
    recv_dir: Option<String>,
    folders: Vec<PersistedSyncFolder>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSyncFolder {
    folder_id: String,
    root_dir: String,
    mode: String,
    paused: bool,
    peers: Vec<SyncPeerConfig>,
}

struct CachedPeerConn {
    password: String,
    client: ClientConnection,
}

/// Shared QUIC client endpoints, TOFU store, and persistent FileSync peer connections.
struct SyncPeerPool {
    tofu_store: TofuStore,
    endpoint_v4: tokio::sync::Mutex<Option<quinn::Endpoint>>,
    endpoint_v6: tokio::sync::Mutex<Option<quinn::Endpoint>>,
    conns: tokio::sync::Mutex<HashMap<SocketAddr, CachedPeerConn>>,
}

impl SyncPeerPool {
    fn new(tofu_store: TofuStore) -> Self {
        Self {
            tofu_store,
            endpoint_v4: tokio::sync::Mutex::new(None),
            endpoint_v6: tokio::sync::Mutex::new(None),
            conns: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    async fn get_endpoint(&self, is_v6: bool) -> Result<quinn::Endpoint, String> {
        let slot = if is_v6 {
            &self.endpoint_v6
        } else {
            &self.endpoint_v4
        };
        let mut guard = slot.lock().await;
        if let Some(ep) = guard.as_ref() {
            return Ok(ep.clone());
        }
        let bind_addr: SocketAddr = if is_v6 {
            "[::]:0".parse().expect("valid v6 unspecified")
        } else {
            "0.0.0.0:0".parse().expect("valid v4 unspecified")
        };
        let ep = quinn::Endpoint::client(bind_addr).map_err(|e| e.to_string())?;
        *guard = Some(ep.clone());
        Ok(ep)
    }

    async fn get_or_connect(
        &self,
        addr: SocketAddr,
        password: &str,
        server_name: &str,
    ) -> Result<(quinn::Connection, String, bool), String> {
        {
            let mut conns = self.conns.lock().await;
            if let Some(existing) = conns.get(&addr) {
                if existing.password == password
                    && existing.client.connection.close_reason().is_none()
                {
                    return Ok((
                        existing.client.connection.clone(),
                        existing.client.session.peer_name.clone(),
                        true,
                    ));
                }
                if let Some(removed) = conns.remove(&addr) {
                    removed.client.connection.close(0u32.into(), b"reconnect");
                }
            }
        }

        let endpoint = self.get_endpoint(addr.is_ipv6()).await?;
        let client = tokio::time::timeout(
            Duration::from_secs(10),
            QuicClient::connect_and_authenticate_on_endpoint(
                &endpoint,
                addr,
                &addr.to_string(),
                password,
                ClientRole::FileSync,
                server_name,
                self.tofu_store.clone(),
                true,
            ),
        )
        .await
        .map_err(|_| "Connection timed out".to_string())?
        .map_err(|e| e.to_string())?;

        let mut conns = self.conns.lock().await;
        if let Some(existing) = conns.get(&addr)
            && existing.password == password
            && existing.client.connection.close_reason().is_none()
        {
            client.connection.close(0u32.into(), b"duplicate");
            return Ok((
                existing.client.connection.clone(),
                existing.client.session.peer_name.clone(),
                true,
            ));
        }

        let conn = client.connection.clone();
        let peer_name = client.session.peer_name.clone();
        if let Some(old) = conns.insert(
            addr,
            CachedPeerConn {
                password: password.to_string(),
                client,
            },
        ) {
            old.client.connection.close(0u32.into(), b"replaced");
        }
        Ok((conn, peer_name, false))
    }

    async fn connect_adhoc(
        &self,
        addr: SocketAddr,
        password: &str,
        client_name: &str,
    ) -> Result<ClientConnection, String> {
        let endpoint = self.get_endpoint(addr.is_ipv6()).await?;
        QuicClient::connect_and_authenticate_on_endpoint(
            &endpoint,
            addr,
            &addr.to_string(),
            password,
            ClientRole::FileSync,
            client_name,
            self.tofu_store.clone(),
            true,
        )
        .await
        .map_err(|e| e.to_string())
    }

    async fn evict(&self, addr: SocketAddr, stable_id: usize) {
        let mut conns = self.conns.lock().await;
        if conns
            .get(&addr)
            .is_some_and(|c| c.client.connection.stable_id() == stable_id)
            && let Some(removed) = conns.remove(&addr)
        {
            removed.client.connection.close(0u32.into(), b"evicted");
        }
    }

    async fn close_all(&self) {
        let drained: Vec<CachedPeerConn> = {
            let mut conns = self.conns.lock().await;
            conns.drain().map(|(_, v)| v).collect()
        };
        for entry in drained {
            entry.client.connection.close(0u32.into(), b"sync-stopped");
        }
    }

    async fn shutdown(&self) {
        self.close_all().await;
        if let Some(ep) = self.endpoint_v4.lock().await.take() {
            ep.close(0u32.into(), b"daemon-shutdown");
        }
        if let Some(ep) = self.endpoint_v6.lock().await.take() {
            ep.close(0u32.into(), b"daemon-shutdown");
        }
    }
}

struct RegisteredSyncFolder {
    engine: Arc<FolderSyncEngine>,
    sync_lock: Arc<tokio::sync::Mutex<()>>,
    paused: Arc<AtomicBool>,
    peers: Arc<RwLock<Vec<SyncPeerConfig>>>,
    peer_states: Arc<RwLock<HashMap<String, SyncPeerState>>>,
    syncing: Arc<AtomicBool>,
    last_sync_unix: Arc<AtomicU64>,
    last_error: Arc<RwLock<Option<String>>>,
    trigger_notify: Arc<Notify>,
    cancel: CancellationToken,
    has_watcher: bool,
    _watcher: Option<RecommendedWatcher>,
}

impl RegisteredSyncFolder {
    fn to_persisted(&self) -> PersistedSyncFolder {
        PersistedSyncFolder {
            folder_id: self.engine.config.folder_id.clone(),
            root_dir: self.engine.config.root_dir.display().to_string(),
            mode: self.engine.config.mode.as_str().to_string(),
            paused: self.paused.load(Ordering::Acquire),
            peers: self.peers.read().clone(),
        }
    }

    fn to_summary(&self, file_count: usize) -> SyncFolderSummary {
        let folder_id = self.engine.config.folder_id.clone();
        let peer_configs: Vec<SyncPeerConfig> = self
            .peers
            .read()
            .iter()
            .cloned()
            .map(|mut p| {
                // Never expose stored peer sync passwords over IPC.
                p.password.clear();
                p
            })
            .collect();
        let states_map = self.peer_states.read();
        let peers = peer_configs
            .iter()
            .map(|cfg| {
                states_map.get(&cfg.addr).cloned().unwrap_or_else(|| SyncPeerState {
                    addr: cfg.addr.clone(),
                    display_name: if cfg.display_name.trim().is_empty() {
                        cfg.addr.clone()
                    } else {
                        cfg.display_name.clone()
                    },
                    state: "idle".to_string(),
                    last_sync_unix: None,
                    last_error: None,
                    last_downloaded: 0,
                    last_uploaded: 0,
                })
            })
            .collect();
        let last_ts = self.last_sync_unix.load(Ordering::Acquire);
        SyncFolderSummary {
            folder_id,
            root_dir: self.engine.config.root_dir.display().to_string(),
            mode: self.engine.config.mode.as_str().to_string(),
            paused: self.paused.load(Ordering::Acquire),
            peers,
            peer_configs,
            file_count,
            syncing: self.syncing.load(Ordering::Acquire),
            last_sync_unix: (last_ts > 0).then_some(last_ts),
            last_error: self.last_error.read().clone(),
        }
    }
}

fn default_server_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "ZeroCast-Server".to_string())
}

fn default_recv_dir(running_as_service: bool) -> PathBuf {
    let profile = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let is_system_profile = profile
        .as_ref()
        .is_some_and(|p| p.to_string_lossy().to_ascii_lowercase().contains("systemprofile"));
    if running_as_service || is_system_profile {
        return std::env::var_os("PUBLIC")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Users\Public"))
            .join("Downloads")
            .join("ZeroCast");
    }
    profile
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Downloads")
        .join("ZeroCast")
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct UserDaemonUiSettings {
    server_password: String,
    sync_server_password: String,
    server_quic_port: u16,
    server_udp_port: u16,
    server_recv_dir: String,
    sync_auto_start: bool,
}

impl Default for UserDaemonUiSettings {
    fn default() -> Self {
        Self {
            server_password: "zerocast".to_string(),
            sync_server_password: "zerocast".to_string(),
            server_quic_port: DEFAULT_QUIC_PORT,
            server_udp_port: DEFAULT_UDP_PORT,
            server_recv_dir: String::new(),
            sync_auto_start: false,
        }
    }
}

fn backup_corrupt_file(path: &Path, bytes: &[u8]) {
    let mut os = path.as_os_str().to_os_string();
    os.push(".bak");
    let bak_path = PathBuf::from(os);
    if let Err(err) = atomic_write_file(&bak_path, bytes) {
        warn!(?err, path = %bak_path.display(), "failed to write backup of unreadable config file");
    }
}

fn load_user_daemon_ui_settings() -> UserDaemonUiSettings {
    let Ok(dir) = ServerIdentity::default_config_dir() else {
        return UserDaemonUiSettings::default();
    };
    let path = dir.join("ui_settings.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return UserDaemonUiSettings::default();
    };
    match serde_json::from_slice::<UserDaemonUiSettings>(&bytes) {
        Ok(mut parsed) => {
            let mut backed_up = false;
            parsed.server_password = unprotect_secret(&parsed.server_password).unwrap_or_else(|e| {
                error!(
                    ?e,
                    path = %path.display(),
                    "failed to decrypt server_password from ui_settings.json; rotating to random fail-closed password"
                );
                if !backed_up {
                    backup_corrupt_file(&path, &bytes);
                    backed_up = true;
                }
                generate_random_secret()
            });
            parsed.sync_server_password =
                unprotect_secret(&parsed.sync_server_password).unwrap_or_else(|e| {
                    error!(
                        ?e,
                        path = %path.display(),
                        "failed to decrypt sync_server_password from ui_settings.json; rotating to random fail-closed password"
                    );
                    if !backed_up {
                        backup_corrupt_file(&path, &bytes);
                    }
                    generate_random_secret()
                });
            parsed
        }
        Err(err) => {
            error!(
                ?err,
                path = %path.display(),
                "failed to parse ui_settings.json; backing up and using random fail-closed passwords"
            );
            backup_corrupt_file(&path, &bytes);
            UserDaemonUiSettings {
                server_password: generate_random_secret(),
                sync_server_password: generate_random_secret(),
                ..UserDaemonUiSettings::default()
            }
        }
    }
}

fn load_daemon_state(config_dir: &Path) -> PersistedDaemonState {
    let path = config_dir.join("sync_state.json");
    if let Ok(bytes) = std::fs::read(&path)
        && let Ok(mut parsed) = serde_json::from_slice::<PersistedDaemonState>(&bytes)
    {
        for folder in &mut parsed.folders {
            for peer in &mut folder.peers {
                match unprotect_secret(&peer.password) {
                    Ok(pw) => peer.password = pw,
                    Err(err) => {
                        warn!(
                            ?err,
                            folder_id = %folder.folder_id,
                            peer = %peer.addr,
                            "failed to decrypt persisted sync peer password"
                        );
                        peer.password.clear();
                    }
                }
            }
        }
        return parsed;
    }
    PersistedDaemonState::default()
}

fn collect_persisted_folders(
    folders: &HashMap<String, Arc<RegisteredSyncFolder>>,
) -> Vec<PersistedSyncFolder> {
    let mut persisted_folders: Vec<PersistedSyncFolder> =
        folders.values().map(|f| f.to_persisted()).collect();
    persisted_folders.sort_by(|a, b| a.folder_id.cmp(&b.folder_id));
    persisted_folders
}

async fn save_daemon_state_async(
    save_lock: Arc<tokio::sync::Mutex<()>>,
    config_dir: PathBuf,
    recv_dir_lock: Arc<RwLock<PathBuf>>,
    folders: Arc<RwLock<HashMap<String, Arc<RegisteredSyncFolder>>>>,
    machine_scope: bool,
) {
    let _guard = save_lock.lock().await;
    let recv_dir = recv_dir_lock.read().clone();
    let mut persisted_folders = collect_persisted_folders(&folders.read());
    let _ = tokio::task::spawn_blocking(move || {
        for folder in &mut persisted_folders {
            for peer in &mut folder.peers {
                let encrypted = if machine_scope {
                    protect_secret_machine(&peer.password)
                } else {
                    protect_secret_user(&peer.password)
                };
                match encrypted {
                    Ok(enc) => peer.password = enc,
                    Err(err) => {
                        error!(
                            ?err,
                            folder_id = %folder.folder_id,
                            peer = %peer.addr,
                            "failed to encrypt sync peer password; aborting sync_state.json save to preserve existing secrets"
                        );
                        return;
                    }
                }
            }
        }
        let state = PersistedDaemonState {
            recv_dir: Some(recv_dir.display().to_string()),
            folders: persisted_folders,
        };
        let path = config_dir.join("sync_state.json");
        if let Ok(bytes) = serde_json::to_vec_pretty(&state)
            && let Err(err) = atomic_write_file(&path, &bytes)
        {
            warn!(?err, path = %path.display(), "failed to atomically save sync_state.json");
        }
    })
    .await;
}

fn merge_redacted_peer_passwords(
    mut incoming: Vec<SyncPeerConfig>,
    prev: &[SyncPeerConfig],
) -> Vec<SyncPeerConfig> {
    for peer in &mut incoming {
        if peer.password.is_empty()
            && let Some(old) = prev.iter().find(|p| p.addr == peer.addr)
            && !old.password.is_empty()
        {
            peer.password = old.password.clone();
        }
    }
    incoming
}

fn resolve_server_passwords(
    cli_password: Option<String>,
    cli_sync_password: Option<String>,
    secrets_path: &Path,
) -> (String, String) {
    let mut secrets_corrupt = false;
    let file_secrets = if secrets_path.exists() {
        match load_daemon_secrets(secrets_path) {
            Ok(s) => Some(s),
            Err(err) => {
                error!(
                    ?err,
                    path = %secrets_path.display(),
                    "failed to load daemon secrets file; using random fail-closed passwords"
                );
                secrets_corrupt = true;
                None
            }
        }
    } else {
        None
    };

    let cli_pw_set = cli_password.is_some();
    let screen_pw = cli_password
        .clone()
        .or_else(|| file_secrets.as_ref().map(|s| s.screen_password.clone()))
        .unwrap_or_else(|| {
            if secrets_corrupt {
                generate_random_secret()
            } else {
                "zerocast".to_string()
            }
        });
    let sync_pw = cli_sync_password
        .or_else(|| {
            if cli_pw_set {
                cli_password
            } else {
                file_secrets.as_ref().map(|s| s.sync_password.clone())
            }
        })
        .unwrap_or_else(|| {
            if secrets_corrupt && !cli_pw_set {
                generate_random_secret()
            } else {
                screen_pw.clone()
            }
        });
    (screen_pw, sync_pw)
}

fn upsert_daemon_transfer(
    transfers: &Arc<RwLock<Vec<DaemonTransferSummary>>>,
    item: DaemonTransferSummary,
) {
    let mut guard = transfers.write();
    if let Some(existing) = guard.iter_mut().find(|t| t.transfer_id == item.transfer_id) {
        *existing = item;
    } else {
        guard.insert(0, item);
        if guard.len() > 25 {
            guard.truncate(25);
        }
    }
}

fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

fn open_rolling_log_file(file_name: &str) -> Option<std::sync::Arc<std::sync::Mutex<std::fs::File>>> {
    let dir = ServerIdentity::default_config_dir().ok()?.join("logs");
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

fn main() -> Result<()> {
    zerocast_media::enable_per_monitor_dpi_awareness();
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

    let cmd = match cli.command {
        Some(c) => c,
        None if cli.user_daemon => {
            let ui_cfg = load_user_daemon_ui_settings();
            let default_secrets_path = ServerIdentity::default_config_dir()
                .ok()
                .map(|d| d.join("daemon_secrets.json"));
            let (password, sync_password) = if default_secrets_path
                .as_ref()
                .is_some_and(|p| p.exists())
            {
                (None, None)
            } else {
                if let Some(sp) = &default_secrets_path {
                    let _ = save_daemon_secrets(
                        sp,
                        &ui_cfg.server_password,
                        &ui_cfg.sync_server_password,
                        false,
                    );
                }
                (
                    Some(ui_cfg.server_password),
                    Some(ui_cfg.sync_server_password),
                )
            };
            let quic_port = if ui_cfg.server_quic_port > 0 {
                ui_cfg.server_quic_port
            } else {
                DEFAULT_QUIC_PORT
            };
            let udp_port = if ui_cfg.server_udp_port > 0 {
                ui_cfg.server_udp_port
            } else {
                DEFAULT_UDP_PORT
            };
            let recv_dir = {
                let trimmed = ui_cfg.server_recv_dir.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(PathBuf::from(trimmed))
                }
            };
            Commands::Server {
                bind: SocketAddr::from(([0, 0, 0, 0], quic_port)),
                udp_port,
                password,
                sync_password,
                secrets_file: default_secrets_path,
                name: None,
                no_mdns: false,
                recv_dir,
                screen_sharing: true,
                file_sync: ui_cfg.sync_auto_start,
            }
        }
        None => Commands::Server {
            bind: SocketAddr::from(([0, 0, 0, 0], DEFAULT_QUIC_PORT)),
            udp_port: DEFAULT_UDP_PORT,
            password: None,
            sync_password: None,
            secrets_file: None,
            name: None,
            no_mdns: false,
            recv_dir: None,
            screen_sharing: true,
            file_sync: true,
        },
    };

    if cli.service {
        let (bind, udp_port, name, no_mdns) = match cmd {
            Commands::Server {
                bind,
                udp_port,
                name,
                no_mdns,
                ..
            } => (bind, udp_port, name, no_mdns),
            _ => (
                SocketAddr::from(([0, 0, 0, 0], DEFAULT_QUIC_PORT)),
                DEFAULT_UDP_PORT,
                None,
                false,
            ),
        };
        return service::run_windows_service(service::ServiceLaunchConfig {
            bind,
            udp_port,
            name,
            no_mdns,
        });
    }

    match cmd {
        Commands::Server {
            bind,
            udp_port,
            password,
            sync_password,
            secrets_file,
            name,
            no_mdns,
            recv_dir,
            screen_sharing,
            file_sync,
        } => {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(3)
                .enable_all()
                .build()
                .context("build daemon server tokio runtime")?;
            rt.block_on(run_server(
                bind,
                udp_port,
                password,
                sync_password,
                secrets_file,
                name,
                no_mdns,
                recv_dir,
                screen_sharing,
                file_sync,
                cli.service_worker,
            ))
        }
        Commands::InstallService {
            password,
            sync_password,
            quic_port,
            udp_port,
        } => service::install_service(&password, sync_password.as_deref(), quic_port, udp_port),
        Commands::UninstallService => service::uninstall_service(),
        Commands::Discover { timeout_secs } => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("build cli tokio runtime")?;
            rt.block_on(run_discover(timeout_secs))
        }
        Commands::Ping {
            addr,
            password,
            count,
        } => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("build cli tokio runtime")?;
            rt.block_on(run_ping(addr, password, count))
        }
        Commands::SendFile {
            addr,
            password,
            file,
        } => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("build cli tokio runtime")?;
            rt.block_on(run_send_file(addr, password, file))
        }
        Commands::Sync {
            addr,
            password,
            folder_id,
            dir,
            mode,
        } => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("build cli tokio runtime")?;
            rt.block_on(run_sync_once(addr, password, folder_id, dir, mode))
        }
        Commands::Status => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("build cli tokio runtime")?;
            rt.block_on(run_status())
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_server(
    bind: SocketAddr,
    udp_port: u16,
    screen_password: Option<String>,
    sync_password: Option<String>,
    secrets_file: Option<PathBuf>,
    name: Option<String>,
    no_mdns: bool,
    recv_dir: Option<PathBuf>,
    screen_sharing: bool,
    file_sync: bool,
    running_as_service: bool,
) -> Result<()> {
    run_server_with_cancel(
        bind,
        udp_port,
        screen_password,
        sync_password,
        secrets_file,
        name,
        no_mdns,
        recv_dir,
        screen_sharing,
        file_sync,
        running_as_service,
        CancellationToken::new(),
    )
    .await
}

fn same_dir_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    let norm = |p: &std::path::Path| {
        let mut s = p.to_string_lossy().replace('\\', "/");
        while s.len() > 1 && s.ends_with('/') {
            s.pop();
        }
        #[cfg(windows)]
        {
            s.make_ascii_lowercase();
        }
        s
    };
    norm(a) == norm(b)
}

#[allow(clippy::too_many_arguments)]
async fn register_or_update_sync_folder(
    folders: &Arc<RwLock<HashMap<String, Arc<RegisteredSyncFolder>>>>,
    index: &Arc<SyncIndex>,
    server_name: &str,
    peer_pool: &Arc<SyncPeerPool>,
    governor: &Arc<BandwidthGovernor>,
    sync_enabled: &Arc<AtomicBool>,
    folder_id: String,
    root_dir: String,
    mode: String,
    paused: bool,
    peers: Vec<SyncPeerConfig>,
) -> Result<(), String> {
    let clean_id = folder_id.trim().to_string();
    if clean_id.is_empty() {
        return Err("Folder ID cannot be empty".into());
    }
    let clean_dir = root_dir.trim();
    if clean_dir.is_empty() {
        return Err("Local directory cannot be empty".into());
    }

    let new_root_dir = PathBuf::from(clean_dir);
    let cfg = SyncFolderConfig {
        folder_id: clean_id.clone(),
        root_dir: new_root_dir.clone(),
        mode: SyncMode::parse(&mode),
        peer_name: server_name.to_string(),
    };
    let engine = Arc::new(FolderSyncEngine::new(cfg, index.clone()).map_err(|e| e.to_string())?);

    let old_folder = folders.read().get(&clean_id).cloned();
    let (prev_states, prev_peers) = old_folder
        .as_ref()
        .map(|old| (old.peer_states.read().clone(), old.peers.read().clone()))
        .unwrap_or_default();
    let peers = merge_redacted_peer_passwords(peers, &prev_peers);

    let _old_sync_guard = if let Some(ref old) = old_folder {
        old.cancel.cancel();
        let guard = old.sync_lock.lock().await;
        if !same_dir_path(&old.engine.config.root_dir, &new_root_dir) {
            let idx_del = index.clone();
            let fid_del = clean_id.clone();
            tokio::task::spawn_blocking(move || idx_del.delete_folder(&fid_del))
                .await
                .map_err(|e| format!("reset index task failed: {e}"))?
                .map_err(|e| e.to_string())?;
        }
        Some(guard)
    } else {
        None
    };

    let mut initial_states = HashMap::new();
    for peer in &peers {
        let mut st = prev_states
            .get(&peer.addr)
            .cloned()
            .unwrap_or_else(|| SyncPeerState {
                addr: peer.addr.clone(),
                display_name: peer.display_name.clone(),
                state: "idle".to_string(),
                last_sync_unix: None,
                last_error: None,
                last_downloaded: 0,
                last_uploaded: 0,
            });
        if !peer.display_name.trim().is_empty() {
            st.display_name = peer.display_name.clone();
        }
        initial_states.insert(peer.addr.clone(), st);
    }

    let trigger_notify = Arc::new(Notify::new());
    let notify_watch = trigger_notify.clone();
    let watcher = match engine.spawn_watcher(move || {
        notify_watch.notify_one();
    }) {
        Ok(w) => Some(w),
        Err(err) => {
            warn!(?err, folder_id = %clean_id, "failed to start filesystem watcher");
            None
        }
    };
    let has_watcher = watcher.is_some();

    let folder_cancel = CancellationToken::new();
    let reg = Arc::new(RegisteredSyncFolder {
        engine,
        sync_lock: Arc::new(tokio::sync::Mutex::new(())),
        paused: Arc::new(AtomicBool::new(paused)),
        peers: Arc::new(RwLock::new(peers)),
        peer_states: Arc::new(RwLock::new(initial_states)),
        syncing: Arc::new(AtomicBool::new(false)),
        last_sync_unix: Arc::new(AtomicU64::new(0)),
        last_error: Arc::new(RwLock::new(None)),
        trigger_notify: trigger_notify.clone(),
        cancel: folder_cancel.clone(),
        has_watcher,
        _watcher: watcher,
    });

    if let Some(old) = folders.write().insert(clean_id.clone(), reg.clone()) {
        old.cancel.cancel();
    }
    drop(_old_sync_guard);

    tokio::spawn(run_folder_sync_worker(
        reg.clone(),
        peer_pool.clone(),
        server_name.to_string(),
        governor.clone(),
        sync_enabled.clone(),
    ));
    if !paused && sync_enabled.load(Ordering::Acquire) {
        trigger_notify.notify_one();
    } else {
        let reg_scan = reg;
        tokio::spawn(async move {
            let _guard = reg_scan.sync_lock.lock().await;
            let eng = reg_scan.engine.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = eng.scan_local();
            })
            .await;
        });
    }
    Ok(())
}

async fn run_folder_sync_worker(
    folder: Arc<RegisteredSyncFolder>,
    peer_pool: Arc<SyncPeerPool>,
    server_name: String,
    governor: Arc<BandwidthGovernor>,
    sync_enabled: Arc<AtomicBool>,
) {
    const DEFERRED_BACKOFF_SECS: [u64; 3] = [5, 15, 30];
    let mut periodic = tokio::time::interval(Duration::from_secs(60));
    periodic.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut deferred_step: usize = 0;
    let mut deferred_deadline: Option<tokio::time::Instant> = None;

    loop {
        let woke_by_trigger = tokio::select! {
            _ = folder.cancel.cancelled() => break,
            _ = folder.trigger_notify.notified() => {
                deferred_step = 0;
                deferred_deadline = None;
                true
            }
            _ = async {
                match deferred_deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending().await,
                }
            } => {
                deferred_deadline = None;
                true
            }
            _ = periodic.tick() => false,
        };

        if folder.cancel.is_cancelled() {
            break;
        }
        if folder.paused.load(Ordering::Acquire) || !sync_enabled.load(Ordering::Acquire) {
            continue;
        }
        let peers = folder.peers.read().clone();
        if peers.is_empty() {
            if !woke_by_trigger && folder.has_watcher {
                continue;
            }
            // Passive server mode: keep index updated on local FS changes without blocking Tokio.
            let _guard = folder.sync_lock.lock().await;
            let eng = folder.engine.clone();
            let skipped = tokio::task::spawn_blocking(move || eng.scan_local_with_skipped())
                .await
                .ok()
                .and_then(Result::ok)
                .map(|(_, s)| s)
                .unwrap_or_default();
            if !skipped.is_empty() {
                let wait = Duration::from_secs(DEFERRED_BACKOFF_SECS[deferred_step]);
                deferred_step = (deferred_step + 1).min(DEFERRED_BACKOFF_SECS.len() - 1);
                deferred_deadline = Some(tokio::time::Instant::now() + wait);
                info!(
                    folder_id = %folder.engine.config.folder_id,
                    deferred = ?skipped,
                    retry_secs = wait.as_secs(),
                    "scheduled deferred rescan for locked files"
                );
            } else {
                deferred_step = 0;
                deferred_deadline = None;
            }
            continue;
        }

        folder.syncing.store(true, Ordering::Release);
        let mut join_set = tokio::task::JoinSet::new();

        for peer in peers {
            let folder_c = folder.clone();
            let pool_c = peer_pool.clone();
            let server_name_c = server_name.clone();
            let gov_c = governor.clone();
            join_set.spawn(async move {
                sync_single_peer(folder_c, pool_c, server_name_c, gov_c, peer).await
            });
        }

        let mut any_deferred = false;
        while let Some(joined) = join_set.join_next().await {
            if matches!(joined, Ok(true)) {
                any_deferred = true;
            }
        }

        if any_deferred {
            let wait = Duration::from_secs(DEFERRED_BACKOFF_SECS[deferred_step]);
            deferred_step = (deferred_step + 1).min(DEFERRED_BACKOFF_SECS.len() - 1);
            deferred_deadline = Some(tokio::time::Instant::now() + wait);
            info!(
                folder_id = %folder.engine.config.folder_id,
                retry_secs = wait.as_secs(),
                "scheduled deferred folder sync retry for locked files"
            );
        } else {
            deferred_step = 0;
            deferred_deadline = None;
        }

        let states = folder.peer_states.read();
        let any_err = states.values().find_map(|s| s.last_error.clone());
        *folder.last_error.write() = any_err;
        folder.syncing.store(false, Ordering::Release);
    }
}

async fn sync_single_peer(
    folder: Arc<RegisteredSyncFolder>,
    peer_pool: Arc<SyncPeerPool>,
    server_name: String,
    governor: Arc<BandwidthGovernor>,
    peer: SyncPeerConfig,
) -> bool {
    {
        let mut guard = folder.peer_states.write();
        let entry = guard
            .entry(peer.addr.clone())
            .or_insert_with(|| SyncPeerState {
                addr: peer.addr.clone(),
                display_name: peer.display_name.clone(),
                state: "syncing".to_string(),
                last_sync_unix: None,
                last_error: None,
                last_downloaded: 0,
                last_uploaded: 0,
            });
        entry.state = "syncing".to_string();
        entry.last_error = None;
    }

    let res: Result<(usize, usize, Vec<String>), String> = async {
        if folder.cancel.is_cancelled() {
            return Err("sync folder removed".to_string());
        }
        let addr: SocketAddr = peer
            .addr
            .trim()
            .parse()
            .map_err(|e| format!("Invalid address '{}': {e}", peer.addr))?;

        let (conn, remote_peer_name, reused) = peer_pool
            .get_or_connect(addr, &peer.password, &server_name)
            .await?;
        let peer_key = if remote_peer_name.trim().is_empty() {
            peer.addr.clone()
        } else {
            remote_peer_name
        };

        let sync_res = {
            let _guard = folder.sync_lock.lock().await;
            if folder.cancel.is_cancelled() {
                return Err("sync folder removed".to_string());
            }
            folder
                .engine
                .sync_as_initiator_for_peer(&conn, &peer_key, &governor)
                .await
        };

        let stats = match sync_res {
            Ok(stats) => stats,
            Err(err) => {
                let should_retry = reused
                    && (conn.close_reason().is_some() || matches!(err, SyncError::Net(_)));
                if should_retry {
                    peer_pool.evict(addr, conn.stable_id()).await;
                    let (fresh_conn, fresh_peer_name, _) = peer_pool
                        .get_or_connect(addr, &peer.password, &server_name)
                        .await?;
                    let fresh_peer_key = if fresh_peer_name.trim().is_empty() {
                        peer.addr.clone()
                    } else {
                        fresh_peer_name
                    };
                    let _guard = folder.sync_lock.lock().await;
                    if folder.cancel.is_cancelled() {
                        return Err("sync folder removed".to_string());
                    }
                    match folder
                        .engine
                        .sync_as_initiator_for_peer(&fresh_conn, &fresh_peer_key, &governor)
                        .await
                    {
                        Ok(stats) => stats,
                        Err(retry_err) => {
                            if fresh_conn.close_reason().is_some() {
                                peer_pool.evict(addr, fresh_conn.stable_id()).await;
                            }
                            return Err(retry_err.to_string());
                        }
                    }
                } else {
                    if conn.close_reason().is_some() {
                        peer_pool.evict(addr, conn.stable_id()).await;
                    }
                    return Err(err.to_string());
                }
            }
        };

        Ok((stats.downloaded_files, stats.uploaded_files, stats.deferred_files))
    }
    .await;

    let now = now_unix_secs();
    let mut guard = folder.peer_states.write();
    let entry = guard
        .entry(peer.addr.clone())
        .or_insert_with(|| SyncPeerState {
            addr: peer.addr.clone(),
            display_name: peer.display_name.clone(),
            state: "idle".to_string(),
            last_sync_unix: None,
            last_error: None,
            last_downloaded: 0,
            last_uploaded: 0,
        });
    match res {
        Ok((dl, ul, deferred)) => {
            let has_deferred = !deferred.is_empty();
            if has_deferred {
                warn!(
                    folder_id = %folder.engine.config.folder_id,
                    peer = %peer.addr,
                    deferred = ?deferred,
                    "folder sync completed with locked files deferred for retry"
                );
            }
            entry.state = "synced".to_string();
            entry.last_sync_unix = Some(now);
            entry.last_error = None;
            entry.last_downloaded = dl;
            entry.last_uploaded = ul;
            folder.last_sync_unix.store(now, Ordering::Release);
            has_deferred
        }
        Err(err) => {
            warn!(
                folder_id = %folder.engine.config.folder_id,
                peer = %peer.addr,
                error = %err,
                "folder sync peer failed"
            );
            entry.state = "error".to_string();
            entry.last_error = Some(err);
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_server_with_cancel(
    bind: SocketAddr,
    udp_port: u16,
    cli_screen_password: Option<String>,
    cli_sync_password: Option<String>,
    secrets_file: Option<PathBuf>,
    name: Option<String>,
    no_mdns: bool,
    recv_dir: Option<PathBuf>,
    initial_screen_sharing: bool,
    initial_file_sync: bool,
    running_as_service: bool,
    shutdown_cancel: CancellationToken,
) -> Result<()> {
    let server_name = name.unwrap_or_else(default_server_name);
    let config_dir = ServerIdentity::default_config_dir()?;
    let identity = ServerIdentity::load_or_create(&config_dir, &server_name)?;
    let fp_prefix = cert_fingerprint_prefix_hex(&identity.cert_der);
    let is_elevated = service::is_process_elevated();
    // Only the Session-0/SYSTEM service is admin-only; a UAC-elevated user daemon shares the
    // owning user SID with the non-elevated GUI whose filtered token marks BA deny-only.
    let admin_only = running_as_service;
    let secrets_path = secrets_file.unwrap_or_else(|| {
        if running_as_service {
            service_secrets_path()
        } else {
            config_dir.join("daemon_secrets.json")
        }
    });
    let (screen_password, sync_password) =
        resolve_server_passwords(cli_screen_password, cli_sync_password, &secrets_path);

    let persisted = load_daemon_state(&config_dir);
    let initial_recv_dir = recv_dir
        .or_else(|| {
            persisted
                .recv_dir
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| default_recv_dir(running_as_service));
    let _ = std::fs::create_dir_all(&initial_recv_dir);
    let recv_dir_state = Arc::new(RwLock::new(initial_recv_dir));

    let sync_index = Arc::new(SyncIndex::open(&config_dir.join("sync_index.db"))?);
    let sync_tofu_store = TofuStore::open(config_dir.join("known_servers.json"))?;
    let sync_peer_pool = Arc::new(SyncPeerPool::new(sync_tofu_store));
    let sync_folders: Arc<RwLock<HashMap<String, Arc<RegisteredSyncFolder>>>> =
        Arc::new(RwLock::new(HashMap::new()));
    let daemon_transfers: Arc<RwLock<Vec<DaemonTransferSummary>>> =
        Arc::new(RwLock::new(Vec::new()));

    let screen_enabled = Arc::new(AtomicBool::new(initial_screen_sharing));
    let sync_enabled = Arc::new(AtomicBool::new(initial_file_sync));
    let screen_sessions_cancel = Arc::new(RwLock::new(CancellationToken::new()));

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
    let fallback_monitors = Arc::new(monitors.clone());

    let distinct_sync_password = screen_password != sync_password;
    let quic_server = Arc::new(QuicServer::bind_with_passwords(
        bind,
        &identity,
        &server_name,
        screen_password,
        sync_password,
        actual_udp_port,
        monitors,
    )?);
    quic_server.set_capabilities(initial_screen_sharing, initial_file_sync);
    let actual_quic_addr = quic_server.local_addr()?;

    let advertiser: Arc<Mutex<Option<MdnsAdvertiser>>> = Arc::new(Mutex::new(if no_mdns {
        None
    } else {
        Some(MdnsAdvertiser::register(
            &server_name,
            actual_quic_addr.port(),
            &fp_prefix,
            monitor_count,
            initial_screen_sharing,
            initial_file_sync,
        )?)
    }));

    let fanout = MediaFanoutBroker::new();
    let governor = Arc::new(BandwidthGovernor::default());
    let injector = Arc::new(Win32InputInjector::new());
    let session_meta: Arc<RwLock<HashMap<u32, SessionMeta>>> =
        Arc::new(RwLock::new(HashMap::new()));
    let state_save_lock = Arc::new(tokio::sync::Mutex::new(()));

    // Restore persisted sync folders.
    for pf in persisted.folders {
        if let Err(err) = register_or_update_sync_folder(
            &sync_folders,
            &sync_index,
            &server_name,
            &sync_peer_pool,
            &governor,
            &sync_enabled,
            pf.folder_id.clone(),
            pf.root_dir,
            pf.mode,
            pf.paused,
            pf.peers,
        )
        .await
        {
            warn!(%err, folder_id = %pf.folder_id, "failed to restore persisted sync folder");
        }
    }

    // Start Named Pipe IPC server for local GUI & CLI control.
    let ipc_server_name = server_name.clone();
    let ipc_quic_port = actual_quic_addr.port();
    let ipc_udp_port = actual_udp_port;
    let ipc_gov = governor.clone();
    let ipc_folders = sync_folders.clone();
    let ipc_index = sync_index.clone();
    let ipc_peer_pool = sync_peer_pool.clone();
    let ipc_cancel = shutdown_cancel.clone();
    let ipc_screen_enabled = screen_enabled.clone();
    let ipc_sync_enabled = sync_enabled.clone();
    let ipc_screen_cancel = screen_sessions_cancel.clone();
    let ipc_quic = quic_server.clone();
    let ipc_adv = advertiser.clone();
    let ipc_recv_dir = recv_dir_state.clone();
    let ipc_cfg_dir = config_dir.clone();
    let ipc_secrets_path = secrets_path.clone();
    let ipc_transfers = daemon_transfers.clone();
    let ipc_save_lock = state_save_lock.clone();

    let ipc_handler = Arc::new(move |req: IpcRequest| {
        let server_name = ipc_server_name.clone();
        let gov = ipc_gov.clone();
        let folders = ipc_folders.clone();
        let index = ipc_index.clone();
        let peer_pool = ipc_peer_pool.clone();
        let cancel = ipc_cancel.clone();
        let screen_en = ipc_screen_enabled.clone();
        let sync_en = ipc_sync_enabled.clone();
        let screen_cancel_lock = ipc_screen_cancel.clone();
        let quic = ipc_quic.clone();
        let adv_lock = ipc_adv.clone();
        let recv_dir_lock = ipc_recv_dir.clone();
        let cfg_dir = ipc_cfg_dir.clone();
        let secrets_path = ipc_secrets_path.clone();
        let transfers_lock = ipc_transfers.clone();
        let save_lock = ipc_save_lock.clone();

        async move {
            match req {
                IpcRequest::GetStatus => IpcResponse::Status {
                    server_name,
                    quic_port: ipc_quic_port,
                    udp_port: ipc_udp_port,
                    screen_sharing_enabled: screen_en.load(Ordering::Acquire),
                    file_sync_enabled: sync_en.load(Ordering::Acquire),
                    recv_dir: recv_dir_lock.read().display().to_string(),
                    active_streams: gov.active_streams(),
                    qos_limit_bps: gov.effective_limit_bps(),
                    sync_folders: folders.read().len(),
                    elevated: is_elevated,
                    running_as_service,
                },
                IpcRequest::SetCapabilities {
                    screen_sharing_enabled,
                    file_sync_enabled,
                } => {
                    screen_en.store(screen_sharing_enabled, Ordering::Release);
                    sync_en.store(file_sync_enabled, Ordering::Release);
                    quic.set_capabilities(screen_sharing_enabled, file_sync_enabled);
                    if let Some(adv) = adv_lock.lock().as_ref() {
                        let _ = adv.update_capabilities(screen_sharing_enabled, file_sync_enabled);
                    }
                    if !screen_sharing_enabled {
                        let old = {
                            let mut guard = screen_cancel_lock.write();
                            std::mem::replace(&mut *guard, CancellationToken::new())
                        };
                        old.cancel();
                    }
                    if file_sync_enabled {
                        let list: Vec<_> = folders.read().values().cloned().collect();
                        for f in list {
                            if !f.paused.load(Ordering::Acquire) {
                                f.trigger_notify.notify_one();
                            }
                        }
                    } else {
                        peer_pool.close_all().await;
                    }
                    IpcResponse::Ok {
                        message: format!(
                            "Capabilities updated (screen_sharing={screen_sharing_enabled}, file_sync={file_sync_enabled})"
                        ),
                    }
                }
                IpcRequest::SetPasswords {
                    screen_password,
                    sync_password,
                } => {
                    let updated_screen = screen_password.is_some();
                    let updated_sync = sync_password.is_some();
                    if let Some(pw) = screen_password {
                        quic.set_screen_password(pw);
                    }
                    if let Some(pw) = sync_password {
                        quic.set_sync_password(pw);
                    }
                    let (cur_screen, cur_sync) = quic.passwords_snapshot();
                    let sp = secrets_path.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Err(err) =
                            save_daemon_secrets(&sp, &cur_screen, &cur_sync, admin_only)
                        {
                            warn!(
                                ?err,
                                path = %sp.display(),
                                "failed to persist updated passwords to secrets file"
                            );
                        }
                    })
                    .await;
                    info!(
                        updated_screen,
                        updated_sync, "updated daemon access passwords via IPC"
                    );
                    IpcResponse::Ok {
                        message: "Passwords updated".into(),
                    }
                }
                IpcRequest::SetRecvDir { recv_dir } => {
                    let next = if recv_dir.trim().is_empty() {
                        default_recv_dir(running_as_service)
                    } else {
                        PathBuf::from(recv_dir.trim())
                    };
                    let next_mk = next.clone();
                    match tokio::task::spawn_blocking(move || std::fs::create_dir_all(&next_mk))
                        .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            return IpcResponse::Error {
                                message: format!("Cannot access directory {}: {err}", next.display()),
                            };
                        }
                        Err(err) => {
                            return IpcResponse::Error {
                                message: format!("Directory check task failed: {err}"),
                            };
                        }
                    }
                    *recv_dir_lock.write() = next.clone();
                    save_daemon_state_async(
                        save_lock,
                        cfg_dir,
                        recv_dir_lock,
                        folders,
                        admin_only,
                    )
                    .await;
                    IpcResponse::Ok {
                        message: format!("Receive folder set to {}", next.display()),
                    }
                }
                IpcRequest::ListSyncFolders => {
                    let folder_list: Vec<Arc<RegisteredSyncFolder>> =
                        folders.read().values().cloned().collect();
                    let folder_ids: Vec<String> = folder_list
                        .iter()
                        .map(|f| f.engine.config.folder_id.clone())
                        .collect();
                    let idx_c = index.clone();
                    let counts = tokio::task::spawn_blocking(move || {
                        folder_ids
                            .into_iter()
                            .map(|id| idx_c.count_active_files(&id).unwrap_or(0))
                            .collect::<Vec<_>>()
                    })
                    .await
                    .unwrap_or_else(|_| vec![0; folder_list.len()]);

                    let mut list: Vec<SyncFolderSummary> = folder_list
                        .iter()
                        .zip(counts)
                        .map(|(f, count)| f.to_summary(count))
                        .collect();
                    list.sort_by(|a, b| a.folder_id.cmp(&b.folder_id));
                    IpcResponse::SyncFolders(list)
                }
                IpcRequest::UpsertSyncFolder {
                    folder_id,
                    root_dir,
                    mode,
                    paused,
                    peers,
                } => {
                    match register_or_update_sync_folder(
                        &folders,
                        &index,
                        &server_name,
                        &peer_pool,
                        &gov,
                        &sync_en,
                        folder_id.clone(),
                        root_dir,
                        mode,
                        paused,
                        peers,
                    )
                    .await
                    {
                        Ok(()) => {
                            save_daemon_state_async(
                                save_lock,
                                cfg_dir,
                                recv_dir_lock,
                                folders,
                                admin_only,
                            )
                            .await;
                            IpcResponse::Ok {
                                message: format!("Saved sync folder '{}'", folder_id.trim()),
                            }
                        }
                        Err(message) => IpcResponse::Error { message },
                    }
                }
                IpcRequest::RemoveSyncFolder { folder_id } => {
                    let removed = folders.write().remove(&folder_id);
                    if let Some(removed) = removed {
                        removed.cancel.cancel();
                        let _guard = removed.sync_lock.lock().await;
                        let idx_del = index.clone();
                        let fid_del = folder_id.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = idx_del.delete_folder(&fid_del);
                        })
                        .await;
                    } else {
                        let idx_del = index.clone();
                        let fid_del = folder_id.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = idx_del.delete_folder(&fid_del);
                        })
                        .await;
                    }
                    save_daemon_state_async(
                        save_lock,
                        cfg_dir,
                        recv_dir_lock,
                        folders,
                        admin_only,
                    )
                    .await;
                    IpcResponse::Ok {
                        message: format!("Removed sync folder '{folder_id}'"),
                    }
                }
                IpcRequest::SetSyncFolderPaused { folder_id, paused } => {
                    let folder_opt = folders.read().get(&folder_id).cloned();
                    if let Some(f) = folder_opt {
                        f.paused.store(paused, Ordering::Release);
                        if !paused {
                            f.trigger_notify.notify_one();
                        }
                        save_daemon_state_async(
                            save_lock,
                            cfg_dir,
                            recv_dir_lock,
                            folders,
                            admin_only,
                        )
                        .await;
                        IpcResponse::Ok {
                            message: format!("Folder '{folder_id}' paused={paused}"),
                        }
                    } else {
                        IpcResponse::Error {
                            message: format!("Folder '{folder_id}' not found"),
                        }
                    }
                }
                IpcRequest::TriggerSyncNow { folder_id } => {
                    let targets: Vec<_> = match folder_id {
                        Some(id) => folders.read().get(&id).cloned().into_iter().collect(),
                        None => folders.read().values().cloned().collect(),
                    };
                    for f in &targets {
                        f.trigger_notify.notify_one();
                    }
                    IpcResponse::Ok {
                        message: format!("Triggered sync for {} folder(s)", targets.len()),
                    }
                }
                IpcRequest::ListTransfers => {
                    IpcResponse::Transfers(transfers_lock.read().clone())
                }
                IpcRequest::ClearTransfers => {
                    transfers_lock
                        .write()
                        .retain(|t| !t.done && t.error.is_none());
                    IpcResponse::Ok {
                        message: "Cleared completed and failed transfers".into(),
                    }
                }
                IpcRequest::TriggerAdHocSend {
                    peer_addr,
                    password,
                    file_path,
                } => {
                    let gov_tx = gov.clone();
                    let tr_lock = transfers_lock.clone();
                    let pool_tx = peer_pool.clone();
                    match peer_addr.parse::<SocketAddr>() {
                        Ok(addr) => {
                            let path_buf = PathBuf::from(&file_path);
                            let file_name = path_buf
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("file")
                                .to_string();
                            let tid = format!("tx-{}", now_micros());
                            let meta_path = path_buf.clone();
                            let total_bytes = tokio::task::spawn_blocking(move || {
                                std::fs::metadata(&meta_path).map(|m| m.len()).unwrap_or(0)
                            })
                            .await
                            .unwrap_or(0);
                            upsert_daemon_transfer(
                                &tr_lock,
                                DaemonTransferSummary {
                                    transfer_id: tid.clone(),
                                    peer_addr: peer_addr.clone(),
                                    file_name: file_name.clone(),
                                    direction: "send".to_string(),
                                    transferred_bytes: 0,
                                    total_bytes,
                                    done: false,
                                    error: None,
                                },
                            );
                            tokio::spawn(async move {
                                let res = send_file_resumable_tracked(
                                    pool_tx,
                                    addr,
                                    password,
                                    path_buf,
                                    tid.clone(),
                                    peer_addr.clone(),
                                    gov_tx,
                                    tr_lock.clone(),
                                )
                                .await;
                                if let Err(err) = res {
                                    warn!(
                                        transfer_id = %tid,
                                        peer = %peer_addr,
                                        file = %file_name,
                                        error = %err,
                                        "ad-hoc file transfer failed"
                                    );
                                    upsert_daemon_transfer(
                                        &tr_lock,
                                        DaemonTransferSummary {
                                            transfer_id: tid,
                                            peer_addr,
                                            file_name,
                                            direction: "send".to_string(),
                                            transferred_bytes: 0,
                                            total_bytes,
                                            done: false,
                                            error: Some(err.to_string()),
                                        },
                                    );
                                }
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

    let ipc_task = tokio::spawn(IpcPipeServer::run_restricted(
        IPC_PIPE_NAME.to_string(),
        admin_only,
        ipc_handler,
        shutdown_cancel.clone(),
    ));

    info!(
        version = env!("CARGO_PKG_VERSION"),
        %server_name,
        quic = %actual_quic_addr,
        udp_port = actual_udp_port,
        monitors = monitor_count,
        cert_fp = %fp_prefix,
        screen_sharing = initial_screen_sharing,
        file_sync = initial_file_sync,
        distinct_sync_password,
        elevated = is_elevated,
        running_as_service,
        recv_dir = %recv_dir_state.read().display(),
        ipc = IPC_PIPE_NAME,
        "ZeroCast Server listening"
    );

    let udp_rx = udp.clone();
    let fanout_udp = fanout.clone();
    let injector_udp = injector.clone();
    let meta_udp = session_meta.clone();
    let monitors_udp = fallback_monitors.clone();
    let udp_task = tokio::spawn(async move {
        let mut udp_rx_buf = [0u8; 2048];
        let mut payload = Vec::with_capacity(2048);
        let mut tx_datagram = Vec::with_capacity(zerocast_protocol::UDP_MAX_PACKET_SIZE);
        let mut last_input_err_log: Option<std::time::Instant> = None;
        let mut suppressed_input_errs: u64 = 0;
        loop {
            match udp_rx.recv_packet_into(&mut udp_rx_buf, &mut payload).await {
                Ok((header, src)) => {
                    let already_same = meta_udp
                        .read()
                        .get(&header.session_token)
                        .is_some_and(|m| m.udp_peer == Some(src));
                    if !already_same
                        && let Some(m) = meta_udp.write().get_mut(&header.session_token)
                        && m.udp_peer != Some(src)
                    {
                        m.udp_peer = Some(src);
                        info!(
                            session_token = header.session_token,
                            %src,
                            "learned client UDP endpoint"
                        );
                    }
                    match header.packet_type {
                        UdpPacketType::InputEvent => {
                            let session_info = meta_udp
                                .read()
                                .get(&header.session_token)
                                .filter(|m| m.role == ClientRole::Control)
                                .map(|m| m.active_monitor);
                            if let Some(active_mon) = session_info
                                && let Ok(evt) = decode_input_event(&payload)
                            {
                                let mon_rect = monitors_udp
                                    .iter()
                                    .find(|m| m.index == active_mon)
                                    .map(|m| MonitorRect {
                                        origin_x: m.origin_x,
                                        origin_y: m.origin_y,
                                        width: m.width,
                                        height: m.height,
                                    });
                                if let Err(err) = injector_udp.inject_for_session(
                                    header.session_token,
                                    &evt,
                                    mon_rect,
                                ) {
                                    let should_log = last_input_err_log.is_none_or(|t| {
                                        t.elapsed() >= Duration::from_secs(5)
                                    });
                                    if should_log {
                                        warn!(
                                            ?err,
                                            suppressed = suppressed_input_errs,
                                            elevated = is_elevated,
                                            "SendInput failed (check UIPI / Admin or Windows Service elevation)"
                                        );
                                        last_input_err_log = Some(std::time::Instant::now());
                                        suppressed_input_errs = 0;
                                    } else {
                                        suppressed_input_errs =
                                            suppressed_input_errs.saturating_add(1);
                                    }
                                }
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
                                        let _ = udp_rx
                                            .send_feedback_with_buf(
                                                header.session_token,
                                                &pong,
                                                &mut tx_datagram,
                                            )
                                            .await;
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
                    }
                }
                Err(err) => {
                    warn!(?err, "UDP receive error; continuing");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    continue;
                }
            }
        }
    });

    let quic_accept = quic_server.clone();
    let udp_sessions = udp.clone();
    let fanout_accept = fanout.clone();
    let gov_accept = governor.clone();
    let meta_accept = session_meta.clone();
    let folders_accept = sync_folders.clone();
    let recv_dir_accept = recv_dir_state.clone();
    let sync_en_accept = sync_enabled.clone();
    let screen_cancel_accept = screen_sessions_cancel.clone();
    let transfers_accept = daemon_transfers.clone();
    let injector_accept = injector.clone();
    let accept_task = tokio::spawn(async move {
        while let Some(incoming) = quic_accept.accept_incoming().await {
            let quic_auth = quic_accept.clone();
            let udp_sessions = udp_sessions.clone();
            let fanout_accept = fanout_accept.clone();
            let gov_accept = gov_accept.clone();
            let meta_accept = meta_accept.clone();
            let folders_accept = folders_accept.clone();
            let recv_dir_accept = recv_dir_accept.clone();
            let sync_en_accept = sync_en_accept.clone();
            let screen_cancel_accept = screen_cancel_accept.clone();
            let transfers_accept = transfers_accept.clone();
            let injector_accept = injector_accept.clone();
            let fallback_monitors = fallback_monitors.clone();

            tokio::spawn(async move {
                match quic_auth.authenticate_incoming(incoming).await {
                    Ok(mut conn) => {
                    let token = conn.session.session_token;
                    let role = conn.session.role;
                    let peer_remote = conn.connection.remote_address().to_string();
                    let state = Arc::new(UdpSessionState::new_server(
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
                            udp_peer: None,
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
                        let sync_en_bi = sync_en_accept.clone();
                        let transfers_bi = transfers_accept.clone();
                        let peer_remote_bi = peer_remote.clone();
                        let peer_session_name_bi = conn.session.peer_name.clone();
                        let monitors_bi = fallback_monitors.clone();
                        tokio::spawn(async move {
                            while let Ok((mut s, mut r)) = qconn.accept_bi().await {
                                let gov_st = gov_bi.clone();
                                let folders_st = folders_bi.clone();
                                let recv_st = recv_dir_bi.read().clone();
                                let sync_en_st = sync_en_bi.clone();
                                let transfers_st = transfers_bi.clone();
                                let peer_remote_st = peer_remote_bi.clone();
                                let peer_session_name_st = peer_session_name_bi.clone();
                                let monitors_st = monitors_bi.clone();
                                tokio::spawn(async move {
                                    let mut magic = [0u8; 1];
                                    if r.read_exact(&mut magic).await.is_err() {
                                        return;
                                    }
                                    match magic[0] {
                                        TRANSFER_STREAM_MAGIC => {
                                            if role != ClientRole::Control
                                                && !sync_en_st.load(Ordering::Acquire)
                                            {
                                                warn!("rejected incoming file transfer while sync is disabled");
                                                let transfer_id = tokio::time::timeout(
                                                    Duration::from_secs(2),
                                                    recv_sync_frame::<TransferMessage>(&mut r),
                                                )
                                                .await
                                                .ok()
                                                .and_then(Result::ok)
                                                .map(|m| match m {
                                                    TransferMessage::Offer {
                                                        transfer_id, ..
                                                    }
                                                    | TransferMessage::OfferAtDrop {
                                                        transfer_id, ..
                                                    } => transfer_id,
                                                    _ => String::new(),
                                                })
                                                .unwrap_or_default();
                                                let _ = send_sync_frame(
                                                    &mut s,
                                                    &TransferMessage::Error {
                                                        transfer_id,
                                                        reason: "Đồng bộ tệp đang tắt trên máy Server."
                                                            .to_string(),
                                                    },
                                                    &gov_st,
                                                )
                                                .await;
                                                let _ = s.finish();
                                                return;
                                            }
                                            let tr_cb = transfers_st.clone();
                                            let peer_cb = peer_remote_st.clone();
                                            let mut last_id = String::new();
                                            let mut last_name = String::new();
                                            let mut last_total = 0u64;
                                            let mut last_bytes = 0u64;
                                            let res = receive_file_resumable_with_resolver(
                                                &mut s,
                                                &mut r,
                                                |drop_target| match drop_target {
                                                    Some(dt) => {
                                                        if role != ClientRole::Control {
                                                            return Err("Remote drop transfer requires Control authentication".to_string());
                                                        }
                                                        tokio::task::block_in_place(|| {
                                                            drop_target::resolve_remote_drop_folder(
                                                                dt,
                                                                &monitors_st,
                                                            )
                                                        })
                                                    }
                                                    None => {
                                                        if role != ClientRole::FileSync {
                                                            return Err("Ad-hoc file transfer requires FileSync authentication".to_string());
                                                        }
                                                        if !sync_en_st.load(Ordering::Acquire) {
                                                            return Err("Đồng bộ tệp đang tắt trên máy Server.".to_string());
                                                        }
                                                        Ok(recv_st.clone())
                                                    }
                                                },
                                                &gov_st,
                                                |p| {
                                                    last_id = p.transfer_id.clone();
                                                    last_name = p.file_name.clone();
                                                    last_total = p.total_bytes;
                                                    last_bytes = p.transferred_bytes;
                                                    upsert_daemon_transfer(
                                                        &tr_cb,
                                                        DaemonTransferSummary {
                                                            transfer_id: p.transfer_id.clone(),
                                                            peer_addr: peer_cb.clone(),
                                                            file_name: p.file_name.clone(),
                                                            direction: "recv".to_string(),
                                                            transferred_bytes: p.transferred_bytes,
                                                            total_bytes: p.total_bytes,
                                                            done: false,
                                                            error: None,
                                                        },
                                                    );
                                                },
                                            )
                                            .await;
                                            match res {
                                                Ok((final_path, _)) => {
                                                    if !last_id.is_empty() {
                                                        let name = final_path
                                                            .file_name()
                                                            .and_then(|n| n.to_str())
                                                            .unwrap_or(&last_name)
                                                            .to_string();
                                                        upsert_daemon_transfer(
                                                            &transfers_st,
                                                            DaemonTransferSummary {
                                                                transfer_id: last_id,
                                                                peer_addr: peer_remote_st,
                                                                file_name: name,
                                                                direction: "recv".to_string(),
                                                                transferred_bytes: last_total,
                                                                total_bytes: last_total,
                                                                done: true,
                                                                error: None,
                                                            },
                                                        );
                                                    }
                                                }
                                                Err(err) => {
                                                    warn!(?err, "incoming file transfer failed");
                                                    if !last_id.is_empty() {
                                                        upsert_daemon_transfer(
                                                            &transfers_st,
                                                            DaemonTransferSummary {
                                                                transfer_id: last_id,
                                                                peer_addr: peer_remote_st,
                                                                file_name: last_name,
                                                                direction: "recv".to_string(),
                                                                transferred_bytes: last_bytes,
                                                                total_bytes: last_total,
                                                                done: false,
                                                                error: Some(err.to_string()),
                                                            },
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                        SYNC_STREAM_MAGIC => {
                                            if let Ok(SyncMessage::Hello {
                                                folder_id,
                                                peer_name,
                                                mode,
                                            }) = recv_sync_frame::<SyncMessage>(&mut r).await
                                            {
                                                if role != ClientRole::FileSync {
                                                    warn!(
                                                        ?role,
                                                        %folder_id,
                                                        peer = %peer_remote_st,
                                                        "rejected folder sync stream on non-FileSync session"
                                                    );
                                                    let _ = send_sync_frame(
                                                        &mut s,
                                                        &SyncMessage::Error {
                                                            folder_id,
                                                            reason: "Folder sync requires FileSync authentication".into(),
                                                        },
                                                        &gov_st,
                                                    )
                                                    .await;
                                                    return;
                                                }
                                                if !sync_en_st.load(Ordering::Acquire) {
                                                    let _ = send_sync_frame(
                                                        &mut s,
                                                        &SyncMessage::Error {
                                                            folder_id,
                                                            reason: "File sync is disabled on this server".into(),
                                                        },
                                                        &gov_st,
                                                    )
                                                    .await;
                                                    return;
                                                }
                                                let folder_opt =
                                                    folders_st.read().get(&folder_id).cloned();
                                                let Some(folder) = folder_opt else {
                                                    let _ = send_sync_frame(
                                                        &mut s,
                                                        &SyncMessage::Error {
                                                            folder_id: folder_id.clone(),
                                                            reason: format!("Folder ID '{folder_id}' is not registered on this server"),
                                                        },
                                                        &gov_st,
                                                    )
                                                    .await;
                                                    return;
                                                };
                                                if folder.paused.load(Ordering::Acquire) {
                                                    let _ = send_sync_frame(
                                                        &mut s,
                                                        &SyncMessage::Error {
                                                            folder_id: folder_id.clone(),
                                                            reason: format!("Folder ID '{folder_id}' is paused"),
                                                        },
                                                        &gov_st,
                                                    )
                                                    .await;
                                                    return;
                                                }
                                                let _guard = folder.sync_lock.lock().await;
                                                if folder.cancel.is_cancelled()
                                                    || !folders_st
                                                        .read()
                                                        .get(&folder_id)
                                                        .is_some_and(|cur| Arc::ptr_eq(cur, &folder))
                                                {
                                                    let _ = send_sync_frame(
                                                        &mut s,
                                                        &SyncMessage::Error {
                                                            folder_id: folder_id.clone(),
                                                            reason: format!(
                                                                "Folder ID '{folder_id}' was removed"
                                                            ),
                                                        },
                                                        &gov_st,
                                                    )
                                                    .await;
                                                    return;
                                                }
                                                let peer_key = if peer_session_name_st.trim().is_empty() {
                                                    peer_name.as_str()
                                                } else {
                                                    peer_session_name_st.as_str()
                                                };
                                                match folder
                                                    .engine
                                                    .handle_sync_responder_for_peer(
                                                        &mut s,
                                                        &mut r,
                                                        &peer_name,
                                                        peer_key,
                                                        mode,
                                                        &gov_st,
                                                    )
                                                    .await
                                                {
                                                    Ok(stats) => {
                                                        folder.last_sync_unix.store(
                                                            now_unix_secs(),
                                                            Ordering::Release,
                                                        );
                                                        if !stats.deferred_files.is_empty() {
                                                            warn!(
                                                                %folder_id,
                                                                deferred = ?stats.deferred_files,
                                                                "responder sync deferred locked files; scheduling retry"
                                                            );
                                                            folder.trigger_notify.notify_one();
                                                        }
                                                    }
                                                    Err(err) => {
                                                        warn!(?err, %folder_id, "folder sync failed");
                                                    }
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
                    let injector_s = injector_accept.clone();
                    let sess_screen_cancel = if matches!(role, ClientRole::Control | ClientRole::ObsViewOnly) {
                        Some(screen_cancel_accept.read().clone())
                    } else {
                        None
                    };

                    tokio::spawn(async move {
                        let mut stream_task: Option<tokio::task::JoinHandle<()>> = None;
                        let mut current_cfg: Option<StreamConfig> = None;
                        let mut clipboard = ClipboardWatcher::new();
                        let mut clip_tick = tokio::time::interval(Duration::from_millis(300));
                        let mut clip_seq = 1u64;

                        loop {
                            tokio::select! {
                                _ = async {
                                    match &sess_screen_cancel {
                                        Some(tok) => tok.cancelled().await,
                                        None => std::future::pending::<()>().await,
                                    }
                                } => {
                                    info!(session_token = token, "screen sharing disabled; closing active remote session");
                                    conn.connection.close(0u32.into(), b"screen sharing disabled");
                                    break;
                                }
                                frame = recv_control_frame(&mut conn.control_recv) => {
                                    let Ok(msg) = frame else { break; };
                                    match msg {
                                        ControlMessage::StartStream(cfg) => {
                                            if !matches!(role, ClientRole::Control | ClientRole::ObsViewOnly) {
                                                warn!(
                                                    ?role,
                                                    session_token = token,
                                                    "rejected screen stream command on non-screen session"
                                                );
                                                continue;
                                            }
                                            stop_stream_task(&mut stream_task);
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
                                            if !matches!(role, ClientRole::Control | ClientRole::ObsViewOnly) {
                                                warn!(
                                                    ?role,
                                                    session_token = token,
                                                    "rejected screen stream command on non-screen session"
                                                );
                                                continue;
                                            }
                                            if let Some(mut cfg) = current_cfg.clone() {
                                                stop_stream_task(&mut stream_task);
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
                                            stop_stream_task(&mut stream_task);
                                            injector_s.release_session(token);
                                            current_cfg = None;
                                        }
                                        ControlMessage::RequestIdr { .. } => {
                                            if !matches!(role, ClientRole::Control | ClientRole::ObsViewOnly) {
                                                warn!(
                                                    ?role,
                                                    session_token = token,
                                                    "rejected screen stream command on non-screen session"
                                                );
                                                continue;
                                            }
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

                        stop_stream_task(&mut stream_task);
                        injector_s.release_session(token);
                        meta_s.write().remove(&token);
                        udp_s.unregister_session(token);
                        info!(session_token = token, "client session disconnected");
                    });
                    }
                    Err(err) => {
                        warn!(?err, "QUIC incoming authentication failed");
                    }
                }
            });
        }
    });

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = shutdown_cancel.cancelled() => {}
    }
    info!("shutting down ZeroCast Server");

    shutdown_cancel.cancel();
    for folder in sync_folders.read().values() {
        folder.cancel.cancel();
    }
    sync_peer_pool.shutdown().await;
    accept_task.abort();
    udp_task.abort();
    ipc_task.abort();
    quic_server.close();
    if let Some(adv) = advertiser.lock().take() {
        adv.shutdown();
    }
    Ok(())
}

fn stop_stream_task(task: &mut Option<tokio::task::JoinHandle<()>>) {
    if let Some(h) = task.take() {
        h.abort();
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

    let active_stream_guard = governor.track_active_stream();
    let udp_tx = udp.clone();
    let fec = cfg.fec_parity_packets.min(2);
    let stream_id = cfg.monitor_index as u8;

    info!(
        token,
        monitor = cfg.monitor_index,
        codec = ?cfg.codec,
        fps = cfg.target_fps,
        bitrate_kbps = cfg.target_bitrate_kbps,
        "started server video stream task"
    );

    Some(tokio::spawn(async move {
        let _active_stream_guard = active_stream_guard;
        let mut sub = sub;
        let mut sent_first_frame = false;
        let mut logged_no_remote = false;
        let mut video_datagram = Vec::with_capacity(zerocast_protocol::UDP_MAX_PACKET_SIZE);
        let mut audio_datagram = Vec::with_capacity(zerocast_protocol::UDP_MAX_PACKET_SIZE);
        loop {
            tokio::select! {
                vid = sub.video_rx.recv() => {
                    match vid {
                        Ok(frame) => {
                            match udp_tx.send_video_frame_with_buf(
                                token,
                                stream_id,
                                frame.frame_id,
                                frame.pts_us,
                                frame.is_keyframe,
                                frame.codec,
                                &frame.data,
                                fec,
                                &mut video_datagram,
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
                                    // Client hole-punch packet hasn't arrived yet; udp_task requests an IDR when it does.
                                    if !logged_no_remote {
                                        logged_no_remote = true;
                                        info!(
                                            token,
                                            "waiting for client UDP hole-punch packet before sending video frames"
                                        );
                                    }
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
                            let hdr_bytes = hdr.encode();
                            let _ = udp_tx
                                .send_packet_parts_with_buf(
                                    token,
                                    UdpPacketType::AudioOpus,
                                    0,
                                    stream_id,
                                    &hdr_bytes,
                                    &pkt.data,
                                    &mut audio_datagram,
                                )
                                .await;
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => {
                            sub.audio_rx = None;
                        }
                    }
                }
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserve_existing_peer_passwords_when_upsert_omits_password() {
        let prev = vec![
            SyncPeerConfig {
                addr: "192.168.1.10:27800".to_string(),
                password: "secret-a".to_string(),
                display_name: "PC-A".to_string(),
            },
            SyncPeerConfig {
                addr: "192.168.1.20:27800".to_string(),
                password: "secret-b".to_string(),
                display_name: "PC-B".to_string(),
            },
        ];
        let incoming = vec![
            SyncPeerConfig {
                addr: "192.168.1.10:27800".to_string(),
                password: String::new(), // redacted round-trip from IPC ListSyncFolders
                display_name: "PC-A-Renamed".to_string(),
            },
            SyncPeerConfig {
                addr: "192.168.1.20:27800".to_string(),
                password: "new-secret-b".to_string(), // explicit update wins
                display_name: "PC-B".to_string(),
            },
        ];
        let merged = merge_redacted_peer_passwords(incoming, &prev);
        assert_eq!(merged[0].password, "secret-a");
        assert_eq!(merged[0].display_name, "PC-A-Renamed");
        assert_eq!(merged[1].password, "new-secret-b");
    }

    #[test]
    fn to_summary_redacts_peer_passwords() {
        let tmp = std::env::temp_dir().join(format!("zc-daemon-summary-test-{}", now_micros()));
        std::fs::create_dir_all(&tmp).unwrap();
        let index = Arc::new(SyncIndex::open(&tmp.join("idx.db")).unwrap());
        let engine = Arc::new(
            FolderSyncEngine::new(
                SyncFolderConfig {
                    folder_id: "docs".to_string(),
                    root_dir: tmp.clone(),
                    mode: SyncMode::TwoWay,
                    peer_name: "host".to_string(),
                },
                index,
            )
            .unwrap(),
        );
        let reg = RegisteredSyncFolder {
            engine,
            sync_lock: Arc::new(tokio::sync::Mutex::new(())),
            paused: Arc::new(AtomicBool::new(false)),
            peers: Arc::new(RwLock::new(vec![SyncPeerConfig {
                addr: "10.0.0.5:27800".to_string(),
                password: "super-secret-peer-pw".to_string(),
                display_name: "Peer".to_string(),
            }])),
            peer_states: Arc::new(RwLock::new(HashMap::new())),
            syncing: Arc::new(AtomicBool::new(false)),
            last_sync_unix: Arc::new(AtomicU64::new(0)),
            last_error: Arc::new(RwLock::new(None)),
            trigger_notify: Arc::new(Notify::new()),
            cancel: CancellationToken::new(),
            has_watcher: false,
            _watcher: None,
        };
        let summary = reg.to_summary(0);
        assert_eq!(summary.peer_configs.len(), 1);
        assert!(summary.peer_configs[0].password.is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_server_passwords_prefers_cli_then_secrets_file() {
        let tmp = std::env::temp_dir().join(format!("zc-daemon-secrets-test-{}", now_micros()));
        std::fs::create_dir_all(&tmp).unwrap();
        let secrets = tmp.join("secrets.json");
        save_daemon_secrets(&secrets, "file-screen", "file-sync", false).unwrap();

        assert_eq!(
            resolve_server_passwords(None, None, &secrets),
            ("file-screen".to_string(), "file-sync".to_string())
        );
        assert_eq!(
            resolve_server_passwords(Some("cli-screen".into()), None, &secrets),
            ("cli-screen".to_string(), "cli-screen".to_string())
        );
        assert_eq!(
            resolve_server_passwords(
                Some("cli-screen".into()),
                Some("cli-sync".into()),
                &secrets
            ),
            ("cli-screen".to_string(), "cli-sync".to_string())
        );

        // Corrupt existing secrets file fails closed with random passwords instead of "zerocast"/"".
        std::fs::write(&secrets, b"{corrupt-json").unwrap();
        let (sp, syp) = resolve_server_passwords(None, None, &secrets);
        assert!(!sp.is_empty() && sp != "zerocast");
        assert!(!syp.is_empty() && syp != "zerocast");
        assert_eq!(
            resolve_server_passwords(Some("override".into()), None, &secrets),
            ("override".to_string(), "override".to_string())
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn register_or_update_sync_folder_clears_index_when_root_dir_changes() {
        let base = std::env::temp_dir().join(format!("zc-daemon-root-change-{}", now_micros()));
        let dir_old = base.join("old");
        let dir_new = base.join("new");
        std::fs::create_dir_all(&dir_old).unwrap();
        std::fs::create_dir_all(&dir_new).unwrap();
        std::fs::write(dir_old.join("stale.txt"), b"old-data").unwrap();

        let folders = Arc::new(RwLock::new(HashMap::new()));
        let index = Arc::new(SyncIndex::open_in_memory().unwrap());
        let peer_pool = Arc::new(SyncPeerPool::new(TofuStore::in_memory()));
        let gov = Arc::new(BandwidthGovernor::default());
        let sync_enabled = Arc::new(AtomicBool::new(false));

        register_or_update_sync_folder(
            &folders,
            &index,
            "host",
            &peer_pool,
            &gov,
            &sync_enabled,
            "proj".into(),
            dir_old.display().to_string(),
            "two-way".into(),
            true,
            vec![],
        )
        .await
        .unwrap();

        let old_eng = folders.read().get("proj").unwrap().engine.clone();
        assert_eq!(old_eng.scan_local().unwrap().len(), 1);
        assert_eq!(index.list_files("proj").unwrap().len(), 1);

        // Switching root_dir to an empty folder must wipe old rows so zero tombstones are emitted.
        register_or_update_sync_folder(
            &folders,
            &index,
            "host",
            &peer_pool,
            &gov,
            &sync_enabled,
            "proj".into(),
            dir_new.display().to_string(),
            "two-way".into(),
            true,
            vec![],
        )
        .await
        .unwrap();

        let new_eng = folders.read().get("proj").unwrap().engine.clone();
        let entries = new_eng.scan_local().unwrap();
        assert!(
            entries.is_empty(),
            "expected empty index after root_dir change, got {entries:?}"
        );
        if let Some(removed) = folders.write().remove("proj") {
            removed.cancel.cancel();
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn stop_stream_task_aborts_and_releases_active_stream_guard() {
        let gov = Arc::new(BandwidthGovernor::default());
        let guard = gov.track_active_stream();
        assert_eq!(gov.active_streams(), 1);

        let mut task = Some(tokio::spawn(async move {
            let _active_stream_guard = guard;
            tokio::time::sleep(Duration::from_secs(60)).await;
        }));
        tokio::task::yield_now().await;

        stop_stream_task(&mut task);
        assert!(task.is_none());
        for _ in 0..20 {
            if gov.active_streams() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(gov.active_streams(), 0);
    }

    #[test]
    fn same_dir_path_matches_case_and_trailing_separators() {
        assert!(same_dir_path(
            Path::new(r"D:\Projects\ZeroCast\"),
            Path::new(r"d:/projects/zerocast")
        ));
        assert!(!same_dir_path(
            Path::new(r"D:\Projects\Alpha"),
            Path::new(r"D:\Projects\Beta")
        ));
    }
}
