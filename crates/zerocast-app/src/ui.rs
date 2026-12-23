use std::{
    collections::HashSet,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use egui::{Align, Margin, Stroke, TextWrapMode};
use shadcn_egui::components::alert::{Alert, AlertVariant};
use shadcn_egui::components::badge::{Badge, BadgeVariant};
use shadcn_egui::components::button::{Button, ButtonSize, ButtonVariant};
use shadcn_egui::components::card::{
    Card, CardSize, card_content, card_description, card_header, card_header_with_action,
    card_title,
};
use shadcn_egui::components::checkbox::Checkbox;
use shadcn_egui::components::dialog::{self, Dialog};
use shadcn_egui::components::field::{Field, FieldGroup, FieldSeparator, field_label};
use shadcn_egui::components::icon::IconView;
use shadcn_egui::components::input::Input;
use shadcn_egui::components::item::{Item, ItemGroup, ItemSize, ItemVariant, item_separator};
use shadcn_egui::components::kbd::{KbdGroup, kbd};
use shadcn_egui::components::label::label;
use shadcn_egui::components::progress::Progress;
use shadcn_egui::components::scroll_area::ScrollArea;
use shadcn_egui::components::select::Select;
use shadcn_egui::components::separator::{Separator, separator};
use shadcn_egui::components::slider::Slider;
use shadcn_egui::components::spinner::Spinner;
use shadcn_egui::components::switch::{Switch, SwitchSize};
use shadcn_egui::components::tabs::{Tabs, TabsVariant};
use shadcn_egui::components::text::TextLook;
use shadcn_egui::components::tooltip::tooltip;
use shadcn_egui::icons::lucide;
use shadcn_egui::style::{Paint, Prop, Recipe, Role, State, TextSize, Weight};
use shadcn_egui::{Theme, layout};
use winit::keyboard::{KeyCode, PhysicalKey};
use zerocast_net::ServerIdentity;
use zerocast_protocol::{
    DEFAULT_QUIC_PORT, InputEventPayload, IpcRequest, SyncFolderSummary, SyncPeerConfig,
    VideoCodec,
};

use crate::brand;
use crate::i18n::{Language, Strings, tr};
use crate::session::{
    ConnectRequest, ConnectionState, RemoteSessionHandle, SessionBridge, SessionId, TransferStatus,
    detect_local_lan_ip, install_obs_plugin_from_app, obs_plugin_installed_path, open_in_explorer,
};
use crate::settings::{ServerStreamSettings, StreamPreset, ThemeMode, UiSettings};
use crate::theme::{
    BADGE_SUCCESS, BADGE_TELEMETRY, BADGE_WARNING, DANGER_OUTLINE, NAV_ITEM, apply_theme_mode,
};

const PAGE_PADDING: i8 = 24; // p-6
const SIDEBAR_PADDING: i8 = 16; // p-4
const SIDEBAR_WIDTH: f32 = 244.0;
const CONTENT_MAX_WIDTH: f32 = 880.0;
const HEADER_ACTION_INLINE_MIN_W: f32 = 560.0;
const HEADER_MULTI_BTN_INLINE_MIN_W: f32 = 580.0;
const LAN_BAR_INLINE_MIN_W: f32 = 540.0;
const FOLDER_FOOTER_INLINE_MIN_W: f32 = 620.0;
const DIALOG_PATH_INPUT_W: f32 = 220.0;
const DIALOG_PW_INPUT_W: f32 = 160.0;
const CONTROL_W: f32 = 300.0;
const ICON_BTN_W: f32 = 32.0; // Nova ButtonSize::Icon
const ITEM_GAP: f32 = 8.0; // gap-2
const PW_INPUT_W: f32 = CONTROL_W - ICON_BTN_W - ITEM_GAP; // 260.0
const PORT_FIELD_W: f32 = 128.0;
const TRANSFER_PROGRESS_W: f32 = 140.0;
const SECTION_GAP: f32 = 16.0; // gap-4
const CARD_GAP: f32 = 12.0; // gap-3
const COMPACT_GAP: f32 = 4.0; // gap-1
const HUD_MARGIN_X: i8 = 12;
const HUD_MARGIN_Y: i8 = 6;
const HUD_FLOATING_TOP_OFFSET: f32 = 8.0;
const HUD_FLOATING_INSET_X: f32 = 12.0;
const HUD_MIN_WIDTH: f32 = 320.0;
const HUD_SINGLE_ROW_MIN_W: f32 = 860.0;
const HUD_SINGLE_ROW_MULTI_MON_MIN_W: f32 = 1000.0;
const HUD_EDGE_HOTZONE_Y: f32 = 14.0;
const HUD_AUTO_HIDE_DELAY: Duration = Duration::from_millis(450);
const TOAST_OFFSET: f32 = 16.0; // bottom-4 right-4
const TOAST_WIDTH: f32 = 300.0;
const OVERLAY_CARD_W: f32 = 420.0;
const AUTH_DIALOG_W: f32 = 430.0;
const STREAM_DIALOG_W: f32 = 520.0;
const SYNC_DIALOG_W: f32 = 580.0;
const SPINNER_LG_PX: f32 = 24.0; // size-6
const COPY_FEEDBACK_DURATION: Duration = Duration::from_secs(2);
const TWO_COL_BREAKPOINT: f32 = 580.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashboardTab {
    RemoteDesktop,
    ServerMode,
    FilesAndSync,
    ObsPlugin,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyTarget {
    LanAddr,
    ObsPath,
    ConfigDir,
}

#[derive(Default)]
pub struct UiFrameActions {
    pub open_remote: Option<(ConnectRequest, String)>,
    pub focus_session: Option<SessionId>,
    pub close_session: Option<SessionId>,
    pub close_all_sessions: bool,
    pub apply_server_stream_settings: Option<(String, ServerStreamSettings, bool)>,
    pub new_language: Option<Language>,
    pub new_theme_mode: Option<ThemeMode>,
}

#[derive(Debug, Clone)]
pub struct AuthDialogState {
    pub open: bool,
    pub server_name: String,
    pub addr: String,
    pub password: String,
    pub remember_password: bool,
    pub show_password: bool,
    pub monitors: u32,
    pub error: Option<String>,
}

impl Default for AuthDialogState {
    fn default() -> Self {
        Self {
            open: false,
            server_name: String::new(),
            addr: String::new(),
            password: String::new(),
            remember_password: true,
            show_password: false,
            monitors: 1,
            error: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct StreamSettingsDialogState {
    pub open: bool,
    pub server_name: String,
    pub addr: String,
    pub monitors: u32,
    pub has_custom: bool,
    pub draft: ServerStreamSettings,
}

#[derive(Debug, Clone)]
pub struct SyncFolderDialogState {
    pub open: bool,
    pub is_edit: bool,
    pub original_folder_id: Option<String>,
    pub folder_id: String,
    pub folder_id_auto: bool,
    pub root_dir: String,
    pub mode_idx: usize,
    pub paused: bool,
    pub peers: Vec<SyncPeerConfig>,
    pub selected_preset_idx: usize,
    pub draft_peer_addr: String,
    pub draft_peer_name: String,
    pub draft_peer_password: String,
    pub show_draft_password: bool,
    pub error: Option<String>,
}

impl Default for SyncFolderDialogState {
    fn default() -> Self {
        Self {
            open: false,
            is_edit: false,
            original_folder_id: None,
            folder_id: String::new(),
            folder_id_auto: true,
            root_dir: String::new(),
            mode_idx: 0,
            paused: false,
            peers: Vec::new(),
            selected_preset_idx: 0,
            draft_peer_addr: String::new(),
            draft_peer_name: String::new(),
            draft_peer_password: "zerocast".to_string(),
            show_draft_password: false,
            error: None,
        }
    }
}

enum FileDialogKind {
    SyncFolderRoot,
    AdHocFiles,
    RecvDir,
}

enum FileDialogResult {
    SyncFolderRoot(PathBuf),
    AdHocFiles(Vec<PathBuf>),
    RecvDir(PathBuf),
}

enum UacTaskResult {
    ObsInstall(Result<PathBuf, String>),
    AutostartToggle {
        target_enabled: bool,
        res: Result<(), String>,
    },
    RunAsAdminToggle {
        target_admin: bool,
        res: Result<(), String>,
    },
}

pub struct AppUiState {
    pub active_tab: DashboardTab,
    pub settings: UiSettings,
    pub show_server_password: bool,
    pub show_sync_server_password: bool,
    pub auth_dialog: AuthDialogState,
    pub stream_dialog: StreamSettingsDialogState,
    pub sync_dialog: SyncFolderDialogState,
    pub files_sub_tab: usize,
    pub adhoc_files: Vec<PathBuf>,
    pub adhoc_target_idx: usize,
    pub adhoc_target_addr: String,
    pub adhoc_target_password: String,
    pub show_adhoc_password: bool,
    pub server_quic_port_str: String,
    pub server_udp_port_str: String,
    pub autostart_feedback: Option<String>,
    pub copied_feedback: Option<(CopyTarget, Instant)>,
    pub copied_folder_id: Option<(String, Instant)>,
    pub obs_install_feedback: Option<(bool, String)>,
    pub obs_plugin_path: PathBuf,
    pub obs_installed: bool,
    pub config_dir_cached: String,
    pub lan_ip_cached: String,
    pub settings_dirty_at: Option<Instant>,
    pending_dialog_rx: Option<std::sync::mpsc::Receiver<Option<FileDialogResult>>>,
    pending_uac_rx: Option<std::sync::mpsc::Receiver<UacTaskResult>>,
}

impl Default for AppUiState {
    fn default() -> Self {
        let settings = UiSettings::load();
        let adhoc_target_addr = settings.manual_addr.clone();
        let adhoc_target_password = settings.sync_client_password.clone();
        let server_quic_port_str = settings.server_quic_port.to_string();
        let server_udp_port_str = settings.server_udp_port.to_string();
        let obs_plugin_path = obs_plugin_installed_path();
        let obs_installed = obs_plugin_path.exists();
        let config_dir_cached = ServerIdentity::default_config_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        Self {
            active_tab: DashboardTab::RemoteDesktop,
            settings,
            show_server_password: false,
            show_sync_server_password: false,
            auth_dialog: AuthDialogState::default(),
            stream_dialog: StreamSettingsDialogState::default(),
            sync_dialog: SyncFolderDialogState::default(),
            files_sub_tab: 0,
            adhoc_files: Vec::new(),
            adhoc_target_idx: 0,
            adhoc_target_addr,
            adhoc_target_password,
            show_adhoc_password: false,
            server_quic_port_str,
            server_udp_port_str,
            autostart_feedback: None,
            copied_feedback: None,
            copied_folder_id: None,
            obs_install_feedback: None,
            obs_plugin_path,
            obs_installed,
            config_dir_cached,
            lan_ip_cached: detect_local_lan_ip(),
            settings_dirty_at: None,
            pending_dialog_rx: None,
            pending_uac_rx: None,
        }
    }
}

impl AppUiState {
    pub fn mark_settings_dirty(&mut self) {
        self.settings_dirty_at = Some(Instant::now());
    }

    pub fn flush_settings_if_due(&mut self, debounce: Duration) -> Option<Instant> {
        let dirty_at = self.settings_dirty_at?;
        let due = dirty_at + debounce;
        if Instant::now() >= due {
            self.settings.save();
            self.settings_dirty_at = None;
            None
        } else {
            Some(due)
        }
    }

    pub fn flush_settings_now(&mut self) {
        if self.settings_dirty_at.take().is_some() {
            self.settings.save();
        }
    }

    fn spawn_file_dialog(&mut self, bridge: &SessionBridge, kind: FileDialogKind) {
        if self.pending_dialog_rx.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::sync_channel::<Option<FileDialogResult>>(1);
        let proxy = bridge.proxy_clone();
        self.pending_dialog_rx = Some(rx);
        let _ = std::thread::Builder::new()
            .name("zerocast-file-dialog".into())
            .spawn(move || {
                let res = match kind {
                    FileDialogKind::SyncFolderRoot => rfd::FileDialog::new()
                        .pick_folder()
                        .map(FileDialogResult::SyncFolderRoot),
                    FileDialogKind::AdHocFiles => rfd::FileDialog::new()
                        .pick_files()
                        .map(FileDialogResult::AdHocFiles),
                    FileDialogKind::RecvDir => rfd::FileDialog::new()
                        .pick_folder()
                        .map(FileDialogResult::RecvDir),
                };
                let _ = tx.send(res);
                if let Some(p) = proxy {
                    let _ = p.send_event(crate::session::AppWakeup::HubRepaint);
                }
            });
    }

    fn poll_file_dialog(&mut self, bridge: &SessionBridge) {
        let Some(rx) = &self.pending_dialog_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(Some(FileDialogResult::SyncFolderRoot(dir))) => {
                self.pending_dialog_rx = None;
                self.sync_dialog.root_dir = dir.display().to_string();
                if !self.sync_dialog.is_edit
                    && (self.sync_dialog.folder_id_auto
                        || self.sync_dialog.folder_id.trim().is_empty())
                {
                    self.sync_dialog.folder_id = sanitize_folder_id_slug(&dir);
                    self.sync_dialog.folder_id_auto = true;
                }
            }
            Ok(Some(FileDialogResult::AdHocFiles(picked))) => {
                self.pending_dialog_rx = None;
                for path in picked {
                    if !self.adhoc_files.contains(&path) {
                        self.adhoc_files.push(path);
                    }
                }
            }
            Ok(Some(FileDialogResult::RecvDir(dir))) => {
                self.pending_dialog_rx = None;
                self.apply_recv_dir_change(dir.display().to_string(), bridge);
            }
            Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.pending_dialog_rx = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }

    fn spawn_uac_task(
        &mut self,
        bridge: &SessionBridge,
        work: impl FnOnce() -> UacTaskResult + Send + 'static,
    ) {
        if self.pending_uac_rx.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::sync_channel::<UacTaskResult>(1);
        let proxy = bridge.proxy_clone();
        self.pending_uac_rx = Some(rx);
        let _ = std::thread::Builder::new()
            .name("zerocast-uac-task".into())
            .spawn(move || {
                let res = work();
                let _ = tx.send(res);
                if let Some(p) = proxy {
                    let _ = p.send_event(crate::session::AppWakeup::HubRepaint);
                }
            });
    }

    fn poll_uac_task(&mut self, bridge: &SessionBridge) {
        let Some(rx) = &self.pending_uac_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(UacTaskResult::ObsInstall(res)) => {
                self.pending_uac_rx = None;
                match res {
                    Ok(p) => {
                        self.obs_installed = p.exists();
                        self.obs_install_feedback = Some((true, p.display().to_string()));
                    }
                    Err(err) => {
                        self.obs_installed = self.obs_plugin_path.exists();
                        self.obs_install_feedback = Some((false, err));
                    }
                }
            }
            Ok(UacTaskResult::AutostartToggle {
                target_enabled,
                res,
            }) => {
                self.pending_uac_rx = None;
                match res {
                    Ok(()) => {
                        self.settings.start_server_with_windows = target_enabled;
                        self.autostart_feedback = None;
                        self.mark_settings_dirty();
                    }
                    Err(err) => {
                        self.autostart_feedback = Some(err);
                    }
                }
            }
            Ok(UacTaskResult::RunAsAdminToggle { target_admin, res }) => {
                self.pending_uac_rx = None;
                match res {
                    Ok(()) => {
                        self.settings.run_server_as_admin = target_admin;
                        self.autostart_feedback = None;
                        self.mark_settings_dirty();
                        let d = bridge.daemon_info.read().clone();
                        if d.online && !d.running_as_service {
                            bridge.restart_daemon_with_elevation(
                                d.screen_sharing_enabled,
                                d.file_sync_enabled,
                                self.settings.server_password.clone(),
                                self.settings.sync_server_password.clone(),
                                self.settings.server_quic_port,
                                self.settings.server_udp_port,
                                self.settings.server_recv_dir.clone(),
                                target_admin,
                            );
                        }
                    }
                    Err(err) => {
                        self.autostart_feedback = Some(err);
                    }
                }
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.pending_uac_rx = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }
}

pub fn parse_server_addr(raw: &str) -> Result<SocketAddr, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty address".to_string());
    }
    if let Ok(addr) = trimmed.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if !trimmed.contains(':') {
        let with_port = format!("{trimmed}:{DEFAULT_QUIC_PORT}");
        return with_port.parse::<SocketAddr>().map_err(|e| e.to_string());
    }
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        let with_port = format!("{trimmed}:{DEFAULT_QUIC_PORT}");
        return with_port.parse::<SocketAddr>().map_err(|e| e.to_string());
    }
    trimmed.parse::<SocketAddr>().map_err(|e| e.to_string())
}

struct AddressBookEntry {
    name: String,
    addr: String,
    monitors: u32,
    is_lan_online: bool,
    is_saved: bool,
    remember_password: bool,
    custom_stream_summary: Option<String>,
    cert_fp_prefix: Option<String>,
}

struct ServerPresetItem {
    label: String,
    addr: String,
    display_name: String,
    saved_sync_password: Option<String>,
}

fn sanitize_folder_id_slug(dir: &Path) -> String {
    let raw = dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("shared-folder");
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "shared-folder".to_string()
    } else {
        trimmed
    }
}

fn format_sync_time(ts_unix: Option<u64>, s: &Strings) -> String {
    let Some(ts) = ts_unix.filter(|&v| v > 0) else {
        return s.never_synced_label.to_string();
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let diff = now.saturating_sub(ts);
    if diff < 10 {
        "<10s".to_string()
    } else if diff < 60 {
        format!("{diff}s")
    } else if diff < 3600 {
        format!("{}m", diff / 60)
    } else {
        format!("{}h", diff / 3600)
    }
}

impl AppUiState {
    fn is_copied(&self, ctx: &egui::Context, target: CopyTarget) -> bool {
        if let Some((t, until)) = self.copied_feedback
            && t == target
        {
            let now = Instant::now();
            if until > now {
                ctx.request_repaint_after(until.saturating_duration_since(now));
                return true;
            }
        }
        false
    }

    fn is_folder_id_copied(&self, ctx: &egui::Context, folder_id: &str) -> bool {
        if let Some((id, until)) = &self.copied_folder_id
            && id == folder_id
        {
            let now = Instant::now();
            if *until > now {
                ctx.request_repaint_after(until.saturating_duration_since(now));
                return true;
            }
        }
        false
    }

    fn set_copied(&mut self, ctx: &egui::Context, target: CopyTarget, text: String) {
        ctx.copy_text(text);
        self.copied_feedback = Some((target, Instant::now() + COPY_FEEDBACK_DURATION));
        ctx.request_repaint_after(COPY_FEEDBACK_DURATION);
    }

    fn set_copied_folder_id(&mut self, ctx: &egui::Context, folder_id: String) {
        ctx.copy_text(folder_id.clone());
        self.copied_folder_id = Some((folder_id, Instant::now() + COPY_FEEDBACK_DURATION));
        ctx.request_repaint_after(COPY_FEEDBACK_DURATION);
    }

    fn build_server_presets(&self, bridge: &SessionBridge) -> Vec<ServerPresetItem> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for srv in bridge.discovered.read().iter() {
            if !srv.file_sync {
                continue;
            }
            let Some(ip) = srv.addresses.first() else {
                continue;
            };
            let addr = format!("{ip}:{}", srv.port);
            if !seen.insert(addr.clone()) {
                continue;
            }
            let saved_sync_pw = self.settings.saved_sync_passwords.get(&addr).cloned();
            out.push(ServerPresetItem {
                label: format!("{} ({addr}) • LAN", srv.server_name),
                addr,
                display_name: srv.server_name.clone(),
                saved_sync_password: saved_sync_pw,
            });
        }
        for saved in &self.settings.saved_servers {
            if !seen.insert(saved.addr.clone()) {
                continue;
            }
            out.push(ServerPresetItem {
                label: format!("{} ({})", saved.name, saved.addr),
                addr: saved.addr.clone(),
                display_name: saved.name.clone(),
                saved_sync_password: self.settings.saved_sync_passwords.get(&saved.addr).cloned(),
            });
        }
        out
    }

    fn apply_recv_dir_change(&mut self, new_dir: String, bridge: &SessionBridge) {
        let trimmed = new_dir.trim().to_string();
        if trimmed.is_empty() {
            self.settings.server_recv_dir.clear();
        } else {
            self.settings.server_recv_dir = trimmed;
        }
        self.mark_settings_dirty();
        if bridge.daemon_info.read().online {
            bridge.send_ipc(IpcRequest::SetRecvDir {
                recv_dir: self.settings.server_recv_dir.clone(),
            });
        }
    }

    fn build_connect_request(&self, addr: SocketAddr, password: String) -> ConnectRequest {
        let addr_key = addr.to_string();
        let effective = self.settings.effective_stream_settings(&addr_key);
        ConnectRequest {
            addr,
            server_key: addr_key,
            password,
            config: effective.to_stream_config(0),
            auto_reconnect: effective.auto_reconnect,
        }
    }

    fn open_auth_dialog(&mut self, server_name: String, addr_norm: String, monitors: u32) {
        let saved = self
            .settings
            .saved_servers
            .iter()
            .find(|h| h.addr == addr_norm);
        let (pw, remember) = match saved {
            Some(entry) => (
                entry.saved_password.clone().unwrap_or_default(),
                entry.remember_password,
            ),
            None => (String::new(), true),
        };
        self.auth_dialog = AuthDialogState {
            open: true,
            server_name: if server_name.trim().is_empty() {
                addr_norm.clone()
            } else {
                server_name
            },
            addr: addr_norm,
            password: pw,
            remember_password: remember,
            show_password: false,
            monitors: monitors.max(1),
            error: None,
        };
    }

    pub fn open_stream_settings_dialog(
        &mut self,
        server_name: String,
        addr_norm: String,
        monitors: u32,
    ) {
        let has_custom = self.settings.has_custom_stream_settings(&addr_norm);
        let draft = self.settings.effective_stream_settings(&addr_norm);
        self.stream_dialog = StreamSettingsDialogState {
            open: true,
            server_name: if server_name.trim().is_empty() {
                addr_norm.clone()
            } else {
                server_name
            },
            addr: addr_norm,
            monitors: monitors.max(1),
            has_custom,
            draft,
        };
    }

    fn open_add_sync_dialog(&mut self) {
        self.sync_dialog = SyncFolderDialogState {
            open: true,
            is_edit: false,
            original_folder_id: None,
            folder_id: String::new(),
            folder_id_auto: true,
            root_dir: String::new(),
            mode_idx: 0,
            paused: false,
            peers: Vec::new(),
            selected_preset_idx: 0,
            draft_peer_addr: String::new(),
            draft_peer_name: String::new(),
            draft_peer_password: self.settings.sync_client_password.clone(),
            show_draft_password: false,
            error: None,
        };
    }

    fn open_edit_sync_dialog(&mut self, summary: &SyncFolderSummary) {
        let mode_idx = match summary.mode.as_str() {
            "send-only" => 1,
            "receive-only" => 2,
            _ => 0,
        };
        self.sync_dialog = SyncFolderDialogState {
            open: true,
            is_edit: true,
            original_folder_id: Some(summary.folder_id.clone()),
            folder_id: summary.folder_id.clone(),
            folder_id_auto: false,
            root_dir: summary.root_dir.clone(),
            mode_idx,
            paused: summary.paused,
            peers: summary.peer_configs.clone(),
            selected_preset_idx: 0,
            draft_peer_addr: String::new(),
            draft_peer_name: String::new(),
            draft_peer_password: self.settings.sync_client_password.clone(),
            show_draft_password: false,
            error: None,
        };
    }

    fn connect_or_prompt(
        &mut self,
        server_name: String,
        addr_raw: &str,
        monitors: u32,
        force_prompt: bool,
        bridge: &SessionBridge,
        actions: &mut UiFrameActions,
    ) {
        let s = tr(self.settings.language);
        let parsed = match parse_server_addr(addr_raw) {
            Ok(a) => a,
            Err(err) => {
                self.open_auth_dialog(server_name, addr_raw.trim().to_string(), monitors);
                self.auth_dialog.error = Some(format!("{}: {err}", s.err_invalid_addr));
                return;
            }
        };
        let addr_norm = parsed.to_string();
        if let Some(existing) = bridge.find_session_by_addr(parsed) {
            actions.focus_session = Some(existing.id);
            return;
        }

        self.settings.manual_addr = addr_norm.clone();
        self.mark_settings_dirty();

        if !force_prompt
            && let Some(saved) = self
                .settings
                .saved_servers
                .iter()
                .find(|h| h.addr == addr_norm && h.remember_password)
                .cloned()
            && let Some(pw) = saved.saved_password
            && !pw.is_empty()
        {
            let name = if server_name.trim().is_empty() {
                saved.name
            } else {
                server_name
            };
            self.settings
                .upsert_saved_server(name.clone(), addr_norm, true, Some(pw.clone()), monitors);
            let req = self.build_connect_request(parsed, pw);
            actions.open_remote = Some((req, name));
            return;
        }

        self.open_auth_dialog(server_name, addr_norm, monitors);
    }

    pub fn draw(&mut self, ui: &mut egui::Ui, bridge: &SessionBridge) -> UiFrameActions {
        self.poll_file_dialog(bridge);
        self.poll_uac_task(bridge);
        let mut actions = UiFrameActions::default();
        self.draw_dashboard_shell(ui, bridge, &mut actions);
        self.draw_auth_dialog(ui.ctx(), &mut actions);
        self.draw_stream_settings_dialog(ui.ctx(), &mut actions);
        self.draw_sync_folder_dialog(ui.ctx(), bridge);
        actions
    }

    fn draw_auth_dialog(&mut self, ctx: &egui::Context, actions: &mut UiFrameActions) {
        if !self.auth_dialog.open {
            return;
        }
        let s = tr(self.settings.language);
        let mut open = self.auth_dialog.open;
        let mut submit = false;
        let mut cancel = false;

        Dialog::new("zc_auth_dialog", s.auth_dialog_title)
            .description(s.auth_dialog_desc)
            .width(AUTH_DIALOG_W)
            .show(ctx, &mut open, |ui| {
                layout::vstack(ui, CARD_GAP, |ui| {
                    Item::new()
                        .id_salt("zc_auth_target_card")
                        .variant(ItemVariant::Muted)
                        .size(ItemSize::Sm)
                        .icon(lucide::MONITOR)
                        .title(&self.auth_dialog.server_name)
                        .description(format!("{} (QUIC / UDP)", self.auth_dialog.addr))
                        .show(ui, |_| {});

                    Field::new().label(s.password_label).show(ui, |ui| {
                        layout::row(ui, ITEM_GAP, |ui| {
                            let resp = ui.add(
                                Input::new(&mut self.auth_dialog.password)
                                    .password(!self.auth_dialog.show_password)
                                    .hint(s.password_hint)
                                    .max_width(CONTROL_W),
                            );
                            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                submit = true;
                            }
                            let eye_icon = if self.auth_dialog.show_password {
                                lucide::EYE_OFF
                            } else {
                                lucide::EYE
                            };
                            let eye_btn = ui.add(
                                Button::new(s.show_pw_tooltip)
                                    .icon(eye_icon)
                                    .variant(ButtonVariant::Outline)
                                    .size(ButtonSize::Icon),
                            );
                            tooltip(eye_btn.clone(), s.show_pw_tooltip);
                            if eye_btn.clicked() {
                                self.auth_dialog.show_password = !self.auth_dialog.show_password;
                            }
                        });
                    });

                    Field::new().horizontal().show(ui, |ui| {
                        ui.add(Checkbox::new(&mut self.auth_dialog.remember_password));
                        field_label(ui, s.auth_remember_pw);
                    });

                    if let Some(err) = &self.auth_dialog.error {
                        ui.add(
                            Alert::new()
                                .variant(AlertVariant::Destructive)
                                .icon(lucide::CIRCLE_ALERT)
                                .title(s.err_prefix)
                                .description(err),
                        );
                    }
                });

                dialog::footer(ui, |ui| {
                    if ui
                        .add(Button::new(s.cancel_btn).variant(ButtonVariant::Outline))
                        .clicked()
                    {
                        cancel = true;
                    }
                    if ui
                        .add(Button::new(s.connect_btn).icon(lucide::PLUG))
                        .clicked()
                    {
                        submit = true;
                    }
                });
            });

        if cancel {
            self.auth_dialog.open = false;
            return;
        }
        if submit {
            match parse_server_addr(&self.auth_dialog.addr) {
                Ok(addr) => {
                    let addr_norm = addr.to_string();
                    let name = if self.auth_dialog.server_name.trim().is_empty() {
                        addr_norm.clone()
                    } else {
                        self.auth_dialog.server_name.clone()
                    };
                    let pw = self.auth_dialog.password.clone();
                    let remember = self.auth_dialog.remember_password;
                    let monitors = self.auth_dialog.monitors;
                    self.settings.manual_addr = addr_norm.clone();
                    self.settings.upsert_saved_server(
                        name.clone(),
                        addr_norm,
                        remember,
                        Some(pw.clone()),
                        monitors,
                    );
                    let req = self.build_connect_request(addr, pw);
                    actions.open_remote = Some((req, name));
                    self.auth_dialog.open = false;
                    self.auth_dialog.error = None;
                }
                Err(err) => {
                    self.auth_dialog.error = Some(format!("{}: {err}", s.err_invalid_addr));
                    self.auth_dialog.open = true;
                }
            }
        } else {
            self.auth_dialog.open = open;
        }
    }

    fn draw_stream_settings_dialog(&mut self, ctx: &egui::Context, actions: &mut UiFrameActions) {
        if !self.stream_dialog.open {
            return;
        }
        let s = tr(self.settings.language);
        let mut open = self.stream_dialog.open;
        let mut save_clicked = false;
        let mut reset_clicked = false;
        let mut cancel_clicked = false;

        Dialog::new("zc_server_stream_dialog", s.server_stream_dialog_title)
            .description(s.server_stream_dialog_desc)
            .width(STREAM_DIALOG_W)
            .show(ctx, &mut open, |ui| {
                layout::vstack(ui, CARD_GAP, |ui| {
                    Item::new()
                        .id_salt("zc_stream_target_card")
                        .variant(ItemVariant::Muted)
                        .size(ItemSize::Sm)
                        .icon(lucide::MONITOR)
                        .title(&self.stream_dialog.server_name)
                        .description(format!("{} (QUIC / UDP)", self.stream_dialog.addr))
                        .show(ui, |ui| {
                            if self.stream_dialog.has_custom {
                                ui.add(
                                    Badge::new(s.server_stream_mode_custom_badge)
                                        .variant(BADGE_TELEMETRY),
                                );
                            } else {
                                ui.add(
                                    Badge::new(s.server_stream_mode_default_badge)
                                        .variant(BadgeVariant::Outline),
                                );
                            }
                        });

                    FieldGroup::new().show(ui, |ui| {
                        draw_stream_settings_fields(
                            ui,
                            "zc_srv_dlg",
                            &mut self.stream_dialog.draft,
                            s,
                        );
                    });
                });

                dialog::footer(ui, |ui| {
                    layout::space_between(
                        ui,
                        |ui| {
                            if ui
                                .add(
                                    Button::new(s.reset_to_default_btn)
                                        .icon(lucide::REFRESH_CW)
                                        .variant(ButtonVariant::Outline),
                                )
                                .clicked()
                            {
                                reset_clicked = true;
                            }
                        },
                        |ui| {
                            layout::row(ui, ITEM_GAP, |ui| {
                                if ui
                                    .add(Button::new(s.cancel_btn).variant(ButtonVariant::Outline))
                                    .clicked()
                                {
                                    cancel_clicked = true;
                                }
                                if ui
                                    .add(Button::new(s.save_settings_btn).icon(lucide::CHECK))
                                    .clicked()
                                {
                                    save_clicked = true;
                                }
                            });
                        },
                    );
                });
            });

        if cancel_clicked {
            self.stream_dialog.open = false;
            return;
        }
        if reset_clicked {
            let addr = self.stream_dialog.addr.clone();
            let name = self.stream_dialog.server_name.clone();
            let monitors = self.stream_dialog.monitors;
            self.settings
                .set_server_stream_settings(name, addr.clone(), monitors, None);
            let default_cfg = self.settings.default_stream_settings();
            actions.apply_server_stream_settings = Some((addr, default_cfg, false));
            self.stream_dialog.open = false;
        } else if save_clicked {
            let addr = self.stream_dialog.addr.clone();
            let name = self.stream_dialog.server_name.clone();
            let monitors = self.stream_dialog.monitors;
            let draft = self.stream_dialog.draft;
            self.settings
                .set_server_stream_settings(name, addr.clone(), monitors, Some(draft));
            actions.apply_server_stream_settings = Some((addr, draft, true));
            self.stream_dialog.open = false;
        } else {
            self.stream_dialog.open = open;
        }
    }

    fn draw_sync_folder_dialog(&mut self, ctx: &egui::Context, bridge: &SessionBridge) {
        if !self.sync_dialog.open {
            return;
        }
        let s = tr(self.settings.language);
        let presets = self.build_server_presets(bridge);
        let mut preset_labels: Vec<String> = vec![s.manual_entry_option.to_string()];
        preset_labels.extend(presets.iter().map(|p| p.label.clone()));
        let preset_refs: Vec<&str> = preset_labels.iter().map(String::as_str).collect();
        if self.sync_dialog.selected_preset_idx >= preset_refs.len() {
            self.sync_dialog.selected_preset_idx = 0;
        }

        let mut open = self.sync_dialog.open;
        let mut submit = false;
        let mut cancel = false;
        let title = if self.sync_dialog.is_edit {
            s.sync_dialog_edit_title
        } else {
            s.sync_dialog_add_title
        };

        Dialog::new("zc_sync_folder_dialog", title)
            .description(s.sync_dialog_desc)
            .width(SYNC_DIALOG_W)
            .show(ctx, &mut open, |ui| {
                layout::vstack(ui, CARD_GAP, |ui| {
                    FieldGroup::new().show(ui, |ui| {
                        Field::new().responsive(true).label(s.local_dir_label).show(ui, |ui| {
                            layout::row(ui, ITEM_GAP, |ui| {
                                ui.add(
                                    Input::new(&mut self.sync_dialog.root_dir)
                                        .monospace(true)
                                        .max_width(DIALOG_PATH_INPUT_W)
                                        .hint(s.local_dir_hint),
                                );
                                if ui
                                    .add(
                                        Button::new(s.browse_btn)
                                            .icon(lucide::FOLDER_OPEN)
                                            .variant(ButtonVariant::Outline),
                                    )
                                    .clicked()
                                {
                                    self.spawn_file_dialog(bridge, FileDialogKind::SyncFolderRoot);
                                }
                            });
                        });

                        Field::new().responsive(true).label(s.folder_id_label).show(ui, |ui| {
                            if ui
                                .add(
                                    Input::new(&mut self.sync_dialog.folder_id)
                                        .monospace(true)
                                        .max_width(CONTROL_W)
                                        .hint(s.folder_id_hint),
                                )
                                .changed()
                            {
                                self.sync_dialog.folder_id_auto = false;
                            }
                        });

                        Field::new().responsive(true).label(s.sync_mode_label).show(ui, |ui| {
                            ui.add(
                                Select::new(
                                    "zc_dlg_sync_mode",
                                    &mut self.sync_dialog.mode_idx,
                                    &[s.sync_two_way, s.sync_send_only, s.sync_recv_only],
                                )
                                .width(CONTROL_W),
                            );
                        });
                    });

                    ui.add(FieldSeparator::new().content(s.sync_dialog_peers_title));

                    FieldGroup::new().show(ui, |ui| {
                        if !presets.is_empty() {
                            Field::new()
                                .responsive(true)
                                .label(s.sync_dialog_pick_server)
                                .show(ui, |ui| {
                                    if ui
                                        .add(
                                            Select::new(
                                                "zc_dlg_peer_preset",
                                                &mut self.sync_dialog.selected_preset_idx,
                                                &preset_refs,
                                            )
                                            .width(CONTROL_W),
                                        )
                                        .changed()
                                        && self.sync_dialog.selected_preset_idx > 0
                                        && let Some(p) =
                                            presets.get(self.sync_dialog.selected_preset_idx - 1)
                                    {
                                        self.sync_dialog.draft_peer_addr = p.addr.clone();
                                        self.sync_dialog.draft_peer_name = p.display_name.clone();
                                        self.sync_dialog.draft_peer_password = p
                                            .saved_sync_password
                                            .clone()
                                            .unwrap_or_else(|| {
                                                self.settings.sync_client_password.clone()
                                            });
                                    }
                                });
                        }

                        Field::new().responsive(true).label(s.peer_addr_label).show(ui, |ui| {
                            ui.add(
                                Input::new(&mut self.sync_dialog.draft_peer_addr)
                                    .monospace(true)
                                    .max_width(CONTROL_W)
                                    .hint(s.server_addr_hint),
                            );
                        });

                        Field::new().responsive(true).label(s.peer_password_label).show(ui, |ui| {
                            layout::wrap_row(ui, ITEM_GAP, |ui| {
                                ui.add(
                                    Input::new(&mut self.sync_dialog.draft_peer_password)
                                        .password(!self.sync_dialog.show_draft_password)
                                        .max_width(DIALOG_PW_INPUT_W)
                                        .hint(s.sync_password_hint),
                                );
                                let eye_icon = if self.sync_dialog.show_draft_password {
                                    lucide::EYE_OFF
                                } else {
                                    lucide::EYE
                                };
                                let eye_btn = ui.add(
                                    Button::new(s.show_pw_tooltip)
                                        .icon(eye_icon)
                                        .variant(ButtonVariant::Outline)
                                        .size(ButtonSize::Icon),
                                );
                                tooltip(eye_btn.clone(), s.show_pw_tooltip);
                                if eye_btn.clicked() {
                                    self.sync_dialog.show_draft_password =
                                        !self.sync_dialog.show_draft_password;
                                }
                                if ui
                                    .add(
                                        Button::new(s.add_peer_btn)
                                            .icon(lucide::PLUS)
                                            .variant(ButtonVariant::Secondary)
                                            .size(ButtonSize::Sm),
                                    )
                                    .clicked()
                                {
                                    match parse_server_addr(&self.sync_dialog.draft_peer_addr) {
                                        Ok(addr) => {
                                            let addr_norm = addr.to_string();
                                            let display_name =
                                                if self.sync_dialog.draft_peer_name.trim().is_empty()
                                                {
                                                    presets
                                                        .iter()
                                                        .find(|p| p.addr == addr_norm)
                                                        .map(|p| p.display_name.clone())
                                                        .unwrap_or_else(|| addr_norm.clone())
                                                } else {
                                                    self.sync_dialog.draft_peer_name.clone()
                                                };
                                            let peer_pw = self.sync_dialog.draft_peer_password.clone();
                                            self.settings.sync_client_password = peer_pw.clone();
                                            self.settings
                                                .saved_sync_passwords
                                                .insert(addr_norm.clone(), peer_pw.clone());
                                            self.mark_settings_dirty();
                                            let new_peer = SyncPeerConfig {
                                                addr: addr_norm.clone(),
                                                password: peer_pw,
                                                display_name,
                                            };
                                            if let Some(existing) = self
                                                .sync_dialog
                                                .peers
                                                .iter_mut()
                                                .find(|p| p.addr == addr_norm)
                                            {
                                                *existing = new_peer;
                                            } else {
                                                self.sync_dialog.peers.push(new_peer);
                                            }
                                            self.sync_dialog.draft_peer_addr.clear();
                                            self.sync_dialog.draft_peer_name.clear();
                                            self.sync_dialog.selected_preset_idx = 0;
                                            self.sync_dialog.error = None;
                                        }
                                        Err(err) => {
                                            self.sync_dialog.error =
                                                Some(format!("{}: {err}", s.err_invalid_addr));
                                        }
                                    }
                                }
                            });
                        });
                    });

                    if self.sync_dialog.peers.is_empty() {
                        muted_or_destructive_text(ui, s.passive_server_hint, false);
                    } else {
                        let mut remove_idx: Option<usize> = None;
                        ItemGroup::new().variant(ItemVariant::Outline).show(ui, |ui| {
                            for (idx, peer) in self.sync_dialog.peers.iter().enumerate() {
                                if idx > 0 {
                                    item_separator(ui);
                                }
                                Item::new()
                                    .id_salt(("zc_dlg_peer_row", idx))
                                    .size(ItemSize::Xs)
                                    .icon(lucide::SERVER)
                                    .title(&peer.display_name)
                                    .description(&peer.addr)
                                    .show(ui, |ui| {
                                        if ui
                                            .add(
                                                Button::new(s.remove_btn)
                                                    .icon(lucide::TRASH_2)
                                                    .variant(DANGER_OUTLINE)
                                                    .size(ButtonSize::IconSm),
                                            )
                                            .clicked()
                                        {
                                            remove_idx = Some(idx);
                                        }
                                    });
                            }
                        });
                        if let Some(idx) = remove_idx {
                            self.sync_dialog.peers.remove(idx);
                        }
                    }

                    if let Some(err) = &self.sync_dialog.error {
                        ui.add(
                            Alert::new()
                                .variant(AlertVariant::Destructive)
                                .icon(lucide::CIRCLE_ALERT)
                                .title(s.err_prefix)
                                .description(err),
                        );
                    }
                });

                dialog::footer(ui, |ui| {
                    if ui
                        .add(Button::new(s.cancel_btn).variant(ButtonVariant::Outline))
                        .clicked()
                    {
                        cancel = true;
                    }
                    if ui
                        .add(Button::new(s.save_folder_btn).icon(lucide::CHECK))
                        .clicked()
                    {
                        submit = true;
                    }
                });
            });

        if cancel {
            self.sync_dialog.open = false;
            return;
        }
        if submit {
            let folder_id = self.sync_dialog.folder_id.trim().to_string();
            let root_dir = self.sync_dialog.root_dir.trim().to_string();
            if folder_id.is_empty() || root_dir.is_empty() {
                self.sync_dialog.error = Some(s.err_folder_required.to_string());
                self.sync_dialog.open = true;
                return;
            }
            // If user typed a draft peer address and forgot to click "+ Add Peer", include it seamlessly!
            if !self.sync_dialog.draft_peer_addr.trim().is_empty() {
                match parse_server_addr(&self.sync_dialog.draft_peer_addr) {
                    Ok(addr) => {
                        let addr_norm = addr.to_string();
                        let display_name = if self.sync_dialog.draft_peer_name.trim().is_empty() {
                            addr_norm.clone()
                        } else {
                            self.sync_dialog.draft_peer_name.clone()
                        };
                        let peer_pw = self.sync_dialog.draft_peer_password.clone();
                        self.settings.sync_client_password = peer_pw.clone();
                        self.settings
                            .saved_sync_passwords
                            .insert(addr_norm.clone(), peer_pw.clone());
                        if !self.sync_dialog.peers.iter().any(|p| p.addr == addr_norm) {
                            self.sync_dialog.peers.push(SyncPeerConfig {
                                addr: addr_norm,
                                password: peer_pw,
                                display_name,
                            });
                        }
                    }
                    Err(err) => {
                        self.sync_dialog.error = Some(format!("{}: {err}", s.err_invalid_addr));
                        self.sync_dialog.open = true;
                        return;
                    }
                }
            }

            if let Some(orig) = &self.sync_dialog.original_folder_id
                && orig != &folder_id
            {
                // When renaming a folder, restore saved peer passwords since ListSyncFolders redacts them.
                for peer in &mut self.sync_dialog.peers {
                    if peer.password.is_empty()
                        && let Some(saved_pw) = self.settings.saved_sync_passwords.get(&peer.addr)
                    {
                        peer.password = saved_pw.clone();
                    }
                }
                bridge.send_ipc(IpcRequest::RemoveSyncFolder {
                    folder_id: orig.clone(),
                });
            }

            let mode_str = match self.sync_dialog.mode_idx {
                1 => "send-only",
                2 => "receive-only",
                _ => "two-way",
            };
            self.settings.sync_auto_start = true;
            self.mark_settings_dirty();
            bridge.send_ipc_ensuring_sync(
                IpcRequest::UpsertSyncFolder {
                    folder_id,
                    root_dir,
                    mode: mode_str.to_string(),
                    paused: self.sync_dialog.paused,
                    peers: self.sync_dialog.peers.clone(),
                },
                self.settings.server_password.clone(),
                self.settings.sync_server_password.clone(),
                self.settings.server_quic_port,
                self.settings.server_udp_port,
                self.settings.server_recv_dir.clone(),
                self.settings.run_server_as_admin,
            );
            self.sync_dialog.open = false;
            self.sync_dialog.error = None;
        } else {
            self.sync_dialog.open = open;
        }
    }

    fn draw_dashboard_shell(
        &mut self,
        ui: &mut egui::Ui,
        bridge: &SessionBridge,
        actions: &mut UiFrameActions,
    ) {
        let s = tr(self.settings.language);
        let t = Theme::current(ui.ctx());
        let p = t.palette();

        let sidebar_resp = egui::Panel::left("zc_sidebar")
            .resizable(false)
            .exact_size(SIDEBAR_WIDTH)
            .frame(
                egui::Frame::new()
                    .fill(p.card)
                    .inner_margin(Margin::same(SIDEBAR_PADDING)),
            )
            .show(ui, |ui| {
                // Top: Brand header + Primary navigation
                layout::vstack(ui, SECTION_GAP, |ui| {
                    layout::space_between(
                        ui,
                        |ui| {
                            layout::row(ui, ITEM_GAP, |ui| {
                                brand::draw_logo_mark(ui, 22.0);
                                brand::draw_wordmark(ui, TextSize::Base);
                            });
                        },
                        |ui| {
                            ui.add(
                                Badge::new(concat!("v", env!("CARGO_PKG_VERSION")))
                                    .variant(BadgeVariant::Secondary),
                            );
                        },
                    );

                    separator(ui);

                    layout::vstack(ui, COMPACT_GAP, |ui| {
                        let nav_items = [
                            (DashboardTab::RemoteDesktop, lucide::MONITOR, s.nav_remote),
                            (DashboardTab::ServerMode, lucide::RADIO, s.nav_server),
                            (DashboardTab::FilesAndSync, lucide::FOLDER_SYNC, s.nav_files),
                            (DashboardTab::ObsPlugin, lucide::CLAPPERBOARD, s.nav_obs),
                            (DashboardTab::Settings, lucide::SETTINGS, s.nav_settings),
                        ];
                        for (idx, (tab, icon, text)) in nav_items.into_iter().enumerate() {
                            let active = self.active_tab == tab;
                            if ui
                                .add(
                                    Item::new()
                                        .id_salt(("zc_nav", idx))
                                        .variant(NAV_ITEM)
                                        .size(ItemSize::Xs)
                                        .icon(icon)
                                        .title(text)
                                        .link(true)
                                        .selected(active),
                                )
                                .clicked()
                            {
                                self.active_tab = tab;
                                match tab {
                                    DashboardTab::ServerMode | DashboardTab::FilesAndSync => {
                                        bridge.refresh_ipc();
                                    }
                                    DashboardTab::ObsPlugin => {
                                        self.obs_installed = self.obs_plugin_path.exists();
                                    }
                                    _ => {}
                                }
                            }
                        }
                    });
                });

                // Bottom: Independent Server & Sync statuses + Language / Theme quick controls
                ui.with_layout(egui::Layout::bottom_up(Align::Min), |ui| {
                    layout::vstack(ui, ITEM_GAP, |ui| {
                        separator(ui);

                        let d = bridge.daemon_info.read().clone();
                        let screen_on = d.online && d.screen_sharing_enabled;
                        let sync_on = d.online && d.file_sync_enabled;

                        layout::wrap_row(ui, COMPACT_GAP, |ui| {
                            let srv_badge = if screen_on {
                                Badge::new(s.server_online_badge)
                                    .icon(lucide::RADIO)
                                    .variant(BADGE_SUCCESS)
                                    .link(true)
                            } else {
                                Badge::new(s.server_offline_badge)
                                    .icon(lucide::RADIO)
                                    .variant(BadgeVariant::Outline)
                                    .link(true)
                            };
                            if ui.add(srv_badge).clicked() {
                                self.active_tab = DashboardTab::ServerMode;
                                bridge.refresh_ipc();
                            }

                            let sync_badge = if sync_on {
                                Badge::new(s.sync_online_badge)
                                    .icon(lucide::FOLDER_SYNC)
                                    .variant(BADGE_TELEMETRY)
                                    .link(true)
                            } else {
                                Badge::new(s.sync_offline_badge)
                                    .icon(lucide::FOLDER_SYNC)
                                    .variant(BadgeVariant::Outline)
                                    .link(true)
                            };
                            if ui.add(sync_badge).clicked() {
                                self.active_tab = DashboardTab::FilesAndSync;
                                bridge.refresh_ipc();
                            }
                        });

                        let cur_lang = self.settings.language;
                        let is_dark = ui.ctx().theme() == egui::Theme::Dark;
                        let mut toggle_lang = false;
                        let mut toggle_theme = false;
                        layout::space_between(
                            ui,
                            |ui| {
                                let lang_btn = ui.add(
                                    Button::new(cur_lang.code())
                                        .icon(lucide::LANGUAGES)
                                        .variant(ButtonVariant::Outline)
                                        .size(ButtonSize::Sm),
                                );
                                tooltip(lang_btn.clone(), s.toggle_lang_tooltip);
                                if lang_btn.clicked() {
                                    toggle_lang = true;
                                }
                            },
                            |ui| {
                                let theme_icon = if is_dark { lucide::SUN } else { lucide::MOON };
                                let theme_btn = ui.add(
                                    Button::new(s.toggle_theme_tooltip)
                                        .icon(theme_icon)
                                        .variant(ButtonVariant::Outline)
                                        .size(ButtonSize::IconSm),
                                );
                                tooltip(theme_btn.clone(), s.toggle_theme_tooltip);
                                if theme_btn.clicked() {
                                    toggle_theme = true;
                                }
                            },
                        );
                        if toggle_lang {
                            let next = cur_lang.toggle();
                            self.settings.language = next;
                            self.mark_settings_dirty();
                            actions.new_language = Some(next);
                        }
                        if toggle_theme {
                            let next_mode = if is_dark {
                                ThemeMode::Light
                            } else {
                                ThemeMode::Dark
                            };
                            self.settings.theme_mode = next_mode;
                            self.mark_settings_dirty();
                            apply_theme_mode(ui.ctx(), next_mode);
                            actions.new_theme_mode = Some(next_mode);
                        }
                    });
                });
            });

        let sidebar_rect = sidebar_resp.response.rect;
        ui.ctx()
            .layer_painter(sidebar_resp.response.layer_id)
            .vline(
                sidebar_rect.right(),
                sidebar_rect.y_range(),
                Stroke::new(t.metrics.border, p.border),
            );

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(p.background)
                    .inner_margin(Margin::ZERO),
            )
            .show(ui, |ui| {
                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Frame::new()
                            .inner_margin(Margin::same(PAGE_PADDING))
                            .show(ui, |ui| {
                                ui.vertical_centered(|ui| {
                                    let w = layout::capped_width(ui, CONTENT_MAX_WIDTH, 0.0);
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(w, 0.0),
                                        egui::Layout::top_down(Align::Min),
                                        |ui| match self.active_tab {
                                            DashboardTab::RemoteDesktop => {
                                                self.draw_remote_desktop_tab(ui, bridge, actions);
                                            }
                                            DashboardTab::ServerMode => {
                                                self.draw_server_tab(ui, bridge);
                                            }
                                            DashboardTab::FilesAndSync => {
                                                self.draw_files_sync_tab(ui, bridge);
                                            }
                                            DashboardTab::ObsPlugin => {
                                                self.draw_obs_tab(ui, bridge);
                                            }
                                            DashboardTab::Settings => {
                                                self.draw_settings_tab(ui, bridge, actions);
                                            }
                                        },
                                    );
                                });
                            });
                    });
            });
    }

    fn draw_remote_desktop_tab(
        &mut self,
        ui: &mut egui::Ui,
        bridge: &SessionBridge,
        actions: &mut UiFrameActions,
    ) {
        let s = tr(self.settings.language);
        let active_sessions = bridge.active_sessions();

        layout::vstack(ui, SECTION_GAP, |ui| {
            page_header(ui, s.remote_title, s.remote_desc);

            // Card 1: VNC-style Quick Connect Bar
            let mut quick_submit_enter = false;
            let mut quick_submit_btn = false;
            Card::new().size(CardSize::Sm).show(ui, |ui| {
                card_content(ui, |ui| {
                    layout::vstack(ui, ITEM_GAP, |ui| {
                        let addr_trimmed = self.settings.manual_addr.trim();
                        let addr_invalid =
                            !addr_trimmed.is_empty() && parse_server_addr(addr_trimmed).is_err();
                        layout::space_between(
                            ui,
                            |ui| {
                                let resp = ui.add(
                                    Input::new(&mut self.settings.manual_addr)
                                        .monospace(true)
                                        .invalid(addr_invalid)
                                        .max_width(CONTROL_W + PORT_FIELD_W)
                                        .hint(s.quick_connect_hint),
                                );
                                if resp.changed() {
                                    self.mark_settings_dirty();
                                }
                                if resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                {
                                    quick_submit_enter = true;
                                }
                            },
                            |ui| {
                                if ui
                                    .add(Button::new(s.connect_btn).icon(lucide::PLUG))
                                    .clicked()
                                {
                                    quick_submit_btn = true;
                                }
                            },
                        );
                    });
                });
            });
            if quick_submit_enter || quick_submit_btn {
                let target_addr = self.settings.manual_addr.clone();
                self.connect_or_prompt(
                    target_addr.clone(),
                    &target_addr,
                    1,
                    false,
                    bridge,
                    actions,
                );
            }

            // Card 2: Active Remote Windows (shown when >= 1 session is open)
            if !active_sessions.is_empty() {
                Card::new().show(ui, |ui| {
                    responsive_card_header(
                        ui,
                        s.active_sessions_title,
                        s.active_sessions_desc,
                        HEADER_ACTION_INLINE_MIN_W,
                        |ui| {
                            ui.add(
                                Badge::new(active_sessions.len().to_string())
                                    .variant(BADGE_SUCCESS),
                            );
                            if active_sessions.len() >= 2
                                && ui
                                    .add(
                                        Button::new(s.disconnect_all_btn)
                                            .variant(DANGER_OUTLINE)
                                            .size(ButtonSize::Sm),
                                    )
                                    .clicked()
                            {
                                actions.close_all_sessions = true;
                            }
                        },
                    );
                    separator(ui);
                    card_content(ui, |ui| {
                        ItemGroup::new().variant(ItemVariant::Outline).show(ui, |ui| {
                            for (idx, sess) in active_sessions.iter().enumerate() {
                                if idx > 0 {
                                    item_separator(ui);
                                }
                                let st = sess.state.read().clone();
                                let m = sess.metrics.read().clone();
                                let server_name = sess.display_name.read().clone();
                                let desc = match &st {
                                    ConnectionState::Connected { .. } if m.width > 0 => format!(
                                        "{} • {}x{} • {:.0} FPS • {:.1} ms",
                                        sess.addr, m.width, m.height, m.fps, m.rtt_ms
                                    ),
                                    ConnectionState::Connected { .. } => {
                                        format!("{} • {}", sess.addr, s.status_connected)
                                    }
                                    ConnectionState::Connecting => {
                                        format!("{} • {}", sess.addr, s.connecting_title)
                                    }
                                    ConnectionState::Reconnecting { attempt, .. } => {
                                        format!(
                                            "{} • {} #{attempt}",
                                            sess.addr, s.reconnecting_attempt
                                        )
                                    }
                                    ConnectionState::Error(e) => {
                                        format!("{} • {e}", sess.addr)
                                    }
                                    ConnectionState::Disconnected => sess.addr.to_string(),
                                };
                                Item::new()
                                    .id_salt(("zc_active_sess", sess.id))
                                    .size(ItemSize::Sm)
                                    .icon(lucide::MONITOR)
                                    .title(&server_name)
                                    .description(desc)
                                    .show(ui, |ui| {
                                        if ui
                                            .add(
                                                Button::new(s.focus_window_btn)
                                                    .icon(lucide::EXTERNAL_LINK)
                                                    .variant(ButtonVariant::Outline)
                                                    .size(ButtonSize::Sm),
                                            )
                                            .clicked()
                                        {
                                            actions.focus_session = Some(sess.id);
                                        }
                                        if ui
                                            .add(
                                                Button::new(s.hud_disconnect)
                                                    .variant(DANGER_OUTLINE)
                                                    .size(ButtonSize::Sm),
                                            )
                                            .clicked()
                                        {
                                            actions.close_session = Some(sess.id);
                                        }
                                    });
                            }
                        });
                    });
                });
            }

            // Card 3: VNC Address Book & LAN Servers Grid
            let discovered = bridge.discovered.read().clone();
            let mut entries: Vec<AddressBookEntry> = Vec::new();
            let mut seen_addrs: HashSet<String> = HashSet::new();

            for srv in &discovered {
                if !srv.screen_sharing {
                    continue;
                }
                let Some(ip) = srv.addresses.first() else {
                    continue;
                };
                let addr = format!("{ip}:{}", srv.port);
                let saved = self.settings.saved_servers.iter().find(|h| h.addr == addr);
                seen_addrs.insert(addr.clone());
                entries.push(AddressBookEntry {
                    name: srv.server_name.clone(),
                    addr,
                    monitors: srv.monitors,
                    is_lan_online: true,
                    is_saved: saved.is_some(),
                    remember_password: saved.is_some_and(|h| h.remember_password),
                    custom_stream_summary: saved
                        .and_then(|h| h.stream_settings)
                        .map(|cfg| cfg.summary_badge()),
                    cert_fp_prefix: Some(srv.cert_fp_prefix.clone()),
                });
            }

            for saved in &self.settings.saved_servers {
                if seen_addrs.insert(saved.addr.clone()) {
                    entries.push(AddressBookEntry {
                        name: saved.name.clone(),
                        addr: saved.addr.clone(),
                        monitors: saved.monitors.max(1),
                        is_lan_online: false,
                        is_saved: true,
                        remember_password: saved.remember_password,
                        custom_stream_summary: saved
                            .stream_settings
                            .map(|cfg| cfg.summary_badge()),
                        cert_fp_prefix: None,
                    });
                }
            }

            Card::new().show(ui, |ui| {
                responsive_card_header(
                    ui,
                    s.address_book_title,
                    s.address_book_desc,
                    420.0,
                    |ui| {
                        if discovered.is_empty() {
                            ui.add(IconView::new(&lucide::RADAR).color(ui.visuals().weak_text_color()));
                        }
                        ui.add(
                            Badge::new(entries.len().to_string()).variant(BadgeVariant::Secondary),
                        );
                    },
                );
                separator(ui);
                card_content(ui, |ui| {
                    if entries.is_empty() {
                        layout::row(ui, ITEM_GAP, |ui| {
                            muted_or_destructive_text(ui, s.scanning_mdns, false);
                        });
                    } else {
                        let cols = if layout::container_at_least(ui, TWO_COL_BREAKPOINT) {
                            2
                        } else {
                            1
                        };
                        let mut to_remove: Option<String> = None;
                        let mut auth_click: Option<(String, String, u32)> = None;
                        let mut settings_click: Option<(String, String, u32)> = None;
                        let mut direct_click: Option<(String, String, u32)> = None;

                        layout::vstack(ui, CARD_GAP, |ui| {
                            for chunk in entries.chunks(cols) {
                                ui.columns(cols, |columns| {
                                    for (col_idx, entry) in chunk.iter().enumerate() {
                                        let col_ui = &mut columns[col_idx];
                                        let active_sess = parse_server_addr(&entry.addr)
                                            .ok()
                                            .and_then(|a| bridge.find_session_by_addr(a));

                                        Card::new()
                                            .size(CardSize::Sm)
                                            .footer(|ui| {
                                                layout::space_between(
                                                    ui,
                                                    |ui| {
                                                        layout::row(ui, COMPACT_GAP, |ui| {
                                                            let key_btn = ui.add(
                                                                Button::new(s.edit_auth_tooltip)
                                                                    .icon(lucide::KEY_ROUND)
                                                                    .variant(ButtonVariant::Outline)
                                                                    .size(ButtonSize::IconSm),
                                                            );
                                                            tooltip(
                                                                key_btn.clone(),
                                                                s.edit_auth_tooltip,
                                                            );
                                                            if key_btn.clicked() {
                                                                auth_click = Some((
                                                                    entry.name.clone(),
                                                                    entry.addr.clone(),
                                                                    entry.monitors,
                                                                ));
                                                            }

                                                            let gear_variant = if entry
                                                                .custom_stream_summary
                                                                .is_some()
                                                            {
                                                                ButtonVariant::Secondary
                                                            } else {
                                                                ButtonVariant::Outline
                                                            };
                                                            let gear_btn = ui.add(
                                                                Button::new(
                                                                    s.server_stream_settings_tooltip,
                                                                )
                                                                .icon(lucide::SETTINGS)
                                                                .variant(gear_variant)
                                                                .size(ButtonSize::IconSm),
                                                            );
                                                            tooltip(
                                                                gear_btn.clone(),
                                                                s.server_stream_settings_tooltip,
                                                            );
                                                            if gear_btn.clicked() {
                                                                settings_click = Some((
                                                                    entry.name.clone(),
                                                                    entry.addr.clone(),
                                                                    entry.monitors,
                                                                ));
                                                            }

                                                            if entry.is_saved
                                                                && !entry.is_lan_online
                                                            {
                                                                let del_btn = ui.add(
                                                                    Button::new(
                                                                        s.remove_saved_tooltip,
                                                                    )
                                                                    .icon(lucide::TRASH_2)
                                                                    .variant(DANGER_OUTLINE)
                                                                    .size(ButtonSize::IconSm),
                                                                );
                                                                tooltip(
                                                                    del_btn.clone(),
                                                                    s.remove_saved_tooltip,
                                                                );
                                                                if del_btn.clicked() {
                                                                    to_remove =
                                                                        Some(entry.addr.clone());
                                                                }
                                                            }
                                                        });
                                                    },
                                                    |ui| {
                                                        if let Some(sess) = &active_sess {
                                                            layout::row(ui, ITEM_GAP, |ui| {
                                                                if ui
                                                                    .add(
                                                                        Button::new(
                                                                            s.focus_window_btn,
                                                                        )
                                                                        .icon(
                                                                            lucide::EXTERNAL_LINK,
                                                                        )
                                                                        .variant(
                                                                            ButtonVariant::Outline,
                                                                        )
                                                                        .size(ButtonSize::Sm),
                                                                    )
                                                                    .clicked()
                                                                {
                                                                    actions.focus_session =
                                                                        Some(sess.id);
                                                                }
                                                                if ui
                                                                    .add(
                                                                        Button::new(
                                                                            s.hud_disconnect,
                                                                        )
                                                                        .variant(DANGER_OUTLINE)
                                                                        .size(ButtonSize::Sm),
                                                                    )
                                                                    .clicked()
                                                                {
                                                                    actions.close_session =
                                                                        Some(sess.id);
                                                                }
                                                            });
                                                        } else if ui
                                                            .add(
                                                                Button::new(s.connect_btn)
                                                                    .icon(lucide::PLUG)
                                                                    .size(ButtonSize::Sm),
                                                            )
                                                            .clicked()
                                                        {
                                                            direct_click = Some((
                                                                entry.name.clone(),
                                                                entry.addr.clone(),
                                                                entry.monitors,
                                                            ));
                                                        }
                                                    },
                                                );
                                            })
                                            .show(col_ui, |ui| {
                                                card_header_with_action(
                                                    ui,
                                                    &entry.name,
                                                    &entry.addr,
                                                    |ui| {
                                                        if active_sess.is_some() {
                                                            ui.add(
                                                                Badge::new(s.status_connected)
                                                                    .icon(lucide::CHECK)
                                                                    .variant(BADGE_SUCCESS),
                                                            );
                                                        } else if entry.is_lan_online {
                                                            ui.add(
                                                                Badge::new(s.status_online_lan)
                                                                    .icon(lucide::WIFI)
                                                                    .variant(BADGE_TELEMETRY),
                                                            );
                                                        } else {
                                                            ui.add(
                                                                Badge::new(s.status_saved)
                                                                    .variant(BadgeVariant::Outline),
                                                            );
                                                        }
                                                    },
                                                );
                                                separator(ui);
                                                card_content(ui, |ui| {
                                                    layout::wrap_row(ui, ITEM_GAP, |ui| {
                                                        ui.add(
                                                            Badge::new(format!(
                                                                "{} {}",
                                                                entry.monitors, s.monitors_suffix
                                                            ))
                                                            .icon(lucide::MONITOR)
                                                            .variant(BadgeVariant::Secondary),
                                                        );
                                                        if entry.remember_password {
                                                            ui.add(
                                                                Badge::new(s.auth_remember_pw)
                                                                    .icon(lucide::KEY_ROUND)
                                                                    .variant(BadgeVariant::Outline),
                                                            );
                                                        }
                                                        if let Some(summary) =
                                                            &entry.custom_stream_summary
                                                        {
                                                            let custom_badge = ui.add(
                                                                Badge::new(summary)
                                                                    .icon(lucide::SETTINGS)
                                                                    .variant(BADGE_TELEMETRY),
                                                            );
                                                            tooltip(
                                                                custom_badge,
                                                                s.server_stream_mode_custom_badge,
                                                            );
                                                        }
                                                        if let Some(fp) = &entry.cert_fp_prefix {
                                                            ui.add(
                                                                Badge::new(format!("fp:{fp}"))
                                                                    .variant(BadgeVariant::Outline),
                                                            );
                                                        }
                                                    });
                                                });
                                            });
                                    }
                                });
                            }
                        });

                        if let Some(addr) = to_remove {
                            self.settings.remove_saved_server(&addr);
                        }
                        if let Some((name, addr, monitors)) = settings_click {
                            self.open_stream_settings_dialog(name, addr, monitors);
                        } else if let Some((name, addr, monitors)) = auth_click {
                            self.connect_or_prompt(name, &addr, monitors, true, bridge, actions);
                        } else if let Some((name, addr, monitors)) = direct_click {
                            self.connect_or_prompt(name, &addr, monitors, false, bridge, actions);
                        }
                    }
                });
            });

            // Card 4: Default Stream Quality Settings (applied to servers without custom settings)
            Card::new().show(ui, |ui| {
                card_header(ui, s.connect_settings_title, s.connect_settings_desc);
                separator(ui);
                card_content(ui, |ui| {
                    FieldGroup::new().show(ui, |ui| {
                        let mut default_cfg = self.settings.default_stream_settings();
                        if draw_stream_settings_fields(ui, "zc_default", &mut default_cfg, s) {
                            self.settings.set_default_stream_settings(default_cfg);
                            self.mark_settings_dirty();
                        }
                    });
                });
            });
        });
    }

    fn draw_server_tab(&mut self, ui: &mut egui::Ui, bridge: &SessionBridge) {
        let s = tr(self.settings.language);
        let d = bridge.daemon_info.read().clone();
        let screen_on = d.online && d.screen_sharing_enabled;
        let sync_on = d.online && d.file_sync_enabled;

        let parse_port = |text: &str| text.trim().parse::<u16>().ok().filter(|&p| p > 0);
        let quic_port = parse_port(&self.server_quic_port_str);
        let udp_port = parse_port(&self.server_udp_port_str);
        let ports_valid = quic_port.is_some() && udp_port.is_some();

        let mut do_refresh = false;
        let mut do_start_server = false;
        let mut do_stop_server = false;
        let mut do_restart_admin = false;

        layout::vstack(ui, SECTION_GAP, |ui| {
            page_header(ui, s.server_title, s.server_desc);

            Card::new()
                .footer(|ui| {
                    layout::space_between(
                        ui,
                        |ui| {
                            if ui
                                .add(
                                    Button::new(s.refresh_btn)
                                        .icon(lucide::REFRESH_CW)
                                        .variant(ButtonVariant::Outline),
                                )
                                .clicked()
                            {
                                do_refresh = true;
                            }
                        },
                        |ui| {
                            if screen_on {
                                if ui
                                    .add(
                                        Button::new(s.stop_server_btn)
                                            .icon(lucide::SQUARE)
                                            .variant(DANGER_OUTLINE),
                                    )
                                    .clicked()
                                {
                                    do_stop_server = true;
                                }
                            } else if ui
                                .add_enabled(
                                    ports_valid,
                                    Button::new(s.start_server_btn).icon(lucide::PLAY),
                                )
                                .clicked()
                            {
                                do_start_server = true;
                            }
                        },
                    );
                })
                .show(ui, |ui| {
                    responsive_card_header(
                        ui,
                        s.server_status_card_title,
                        s.server_status_card_desc,
                        HEADER_ACTION_INLINE_MIN_W,
                        |ui| {
                            if screen_on {
                                ui.add(
                                    Badge::new(s.server_running_label)
                                        .icon(lucide::WIFI)
                                        .variant(BADGE_SUCCESS),
                                );
                            } else {
                                ui.add(
                                    Badge::new(s.server_stopped_label)
                                        .variant(BadgeVariant::Outline),
                                );
                            }
                            if sync_on {
                                ui.add(
                                    Badge::new(s.sync_online_badge)
                                        .icon(lucide::FOLDER_SYNC)
                                        .variant(BADGE_TELEMETRY),
                                );
                            }
                        },
                    );
                    separator(ui);
                    card_content(ui, |ui| {
                        layout::vstack(ui, CARD_GAP, |ui| {
                            let port = if d.online {
                                d.quic_port
                            } else {
                                self.settings.server_quic_port
                            };
                            let lan_addr = format!("{}:{port}", self.lan_ip_cached);
                            let recently_copied = self.is_copied(ui.ctx(), CopyTarget::LanAddr);

                            Field::new()
                                .horizontal()
                                .label(s.lan_address_label)
                                .show(ui, |ui| {
                                    layout::row(ui, ITEM_GAP, |ui| {
                                        ui.label(egui::RichText::new(&lan_addr).code());
                                        let copy_btn = if recently_copied {
                                            Button::new(s.copied_btn)
                                                .icon(lucide::CHECK)
                                                .variant(ButtonVariant::Outline)
                                                .size(ButtonSize::Sm)
                                        } else {
                                            Button::new(s.copy_btn)
                                                .icon(lucide::COPY)
                                                .variant(ButtonVariant::Outline)
                                                .size(ButtonSize::Sm)
                                        };
                                        if ui.add(copy_btn).clicked() {
                                            self.set_copied(
                                                ui.ctx(),
                                                CopyTarget::LanAddr,
                                                lan_addr,
                                            );
                                        }
                                    });
                                });

                            if d.online {
                                let qos_text = d
                                    .qos_limit_bps
                                    .map(|b| format!("{:.1} Mbps", b as f64 / 1_000_000.0))
                                    .unwrap_or_else(|| s.qos_uncapped.to_string());
                                let qos_variant = if d.qos_limit_bps.is_some() {
                                    BadgeVariant::from(BADGE_WARNING)
                                } else {
                                    BadgeVariant::Secondary
                                };
                                layout::wrap_row(ui, ITEM_GAP, |ui| {
                                    if !d.server_name.is_empty() {
                                        ui.add(
                                            Badge::new(format!(
                                                "{}: {}",
                                                s.server_name_label, d.server_name
                                            ))
                                            .variant(BadgeVariant::Secondary),
                                        );
                                    }
                                    ui.add(
                                        Badge::new(format!(
                                            "{}: {}",
                                            s.active_streams_label, d.active_streams
                                        ))
                                        .variant(BadgeVariant::Outline),
                                    );
                                    ui.add(
                                        Badge::new(format!("{}: {qos_text}", s.qos_limit_label))
                                            .variant(qos_variant),
                                    );
                                    ui.add(
                                        Badge::new(format!(
                                            "{}: {}",
                                            s.tracked_folders_label, d.sync_folders
                                        ))
                                        .variant(BadgeVariant::Outline),
                                    );
                                    if d.running_as_service {
                                        ui.add(
                                            Badge::new(s.daemon_service_badge)
                                                .icon(lucide::CHECK)
                                                .variant(BADGE_SUCCESS),
                                        );
                                    } else if d.elevated {
                                        ui.add(
                                            Badge::new(s.daemon_admin_badge)
                                                .icon(lucide::CHECK)
                                                .variant(BADGE_SUCCESS),
                                        );
                                    } else {
                                        ui.add(
                                            Badge::new(s.daemon_standard_badge)
                                                .icon(lucide::CIRCLE_ALERT)
                                                .variant(BADGE_WARNING),
                                        );
                                    }
                                });
                            }
                        });
                    });
                });

            if let Some(warn_msg) = self.settings.secret_load_warning.as_deref() {
                ui.add(
                    Alert::new()
                        .variant(AlertVariant::Destructive)
                        .icon(lucide::CIRCLE_ALERT)
                        .title(s.err_prefix)
                        .description(warn_msg),
                );
            }
            if let Some(err) = d
                .last_ipc_error
                .as_deref()
                .or_else(|| d.online.then_some(d.last_error.as_deref()).flatten())
            {
                ui.add(
                    Alert::new()
                        .variant(AlertVariant::Destructive)
                        .icon(lucide::CIRCLE_ALERT)
                        .title(s.err_prefix)
                        .description(err),
                );
            }

            Card::new().show(ui, |ui| {
                card_header(ui, s.server_config_title, s.server_config_desc);
                separator(ui);
                card_content(ui, |ui| {
                    FieldGroup::new().show(ui, |ui| {
                        Field::new()
                            .horizontal()
                            .label(s.server_password_label)
                            .show(ui, |ui| {
                                layout::row(ui, ITEM_GAP, |ui| {
                                    let pw_resp = ui.add(
                                        Input::new(&mut self.settings.server_password)
                                            .password(!self.show_server_password)
                                            .max_width(PW_INPUT_W),
                                    );
                                    if pw_resp.changed() {
                                        self.mark_settings_dirty();
                                    }
                                    if d.online && pw_resp.lost_focus() {
                                        bridge.send_ipc(IpcRequest::SetPasswords {
                                            screen_password: Some(
                                                self.settings.server_password.clone(),
                                            ),
                                            sync_password: None,
                                        });
                                    }
                                    let eye_icon = if self.show_server_password {
                                        lucide::EYE_OFF
                                    } else {
                                        lucide::EYE
                                    };
                                    let eye_btn = ui.add(
                                        Button::new(s.show_pw_tooltip)
                                            .icon(eye_icon)
                                            .variant(ButtonVariant::Outline)
                                            .size(ButtonSize::Icon),
                                    );
                                    tooltip(eye_btn.clone(), s.show_pw_tooltip);
                                    if eye_btn.clicked() {
                                        self.show_server_password = !self.show_server_password;
                                    }
                                });
                            });

                        let mut quic_field = Field::new().horizontal().label(s.quic_port_label);
                        if quic_port.is_none() {
                            quic_field = quic_field.invalid(true).error(s.err_invalid_port);
                        }
                        quic_field.show(ui, |ui| {
                            ui.add(
                                Input::new(&mut self.server_quic_port_str)
                                    .monospace(true)
                                    .max_width(PORT_FIELD_W),
                            );
                        });

                        let mut udp_field = Field::new().horizontal().label(s.udp_port_label);
                        if udp_port.is_none() {
                            udp_field = udp_field.invalid(true).error(s.err_invalid_port);
                        }
                        udp_field.show(ui, |ui| {
                            ui.add(
                                Input::new(&mut self.server_udp_port_str)
                                    .monospace(true)
                                    .max_width(PORT_FIELD_W),
                            );
                        });
                    });
                });
            });

            if d.online && !d.elevated {
                Card::new().show(ui, |ui| {
                    card_content(ui, |ui| {
                        layout::vstack(ui, ITEM_GAP, |ui| {
                            ui.add(
                                Alert::new()
                                    .icon(lucide::CIRCLE_ALERT)
                                    .title(s.uipi_warning_title)
                                    .description(s.uipi_warning_desc),
                            );
                            if ui
                                .add(
                                    Button::new(s.restart_admin_btn)
                                        .icon(lucide::KEY_ROUND)
                                        .variant(ButtonVariant::Outline)
                                        .size(ButtonSize::Sm),
                                )
                                .clicked()
                            {
                                do_restart_admin = true;
                            }
                        });
                    });
                });
            }

            if !d.running_as_service {
                ui.add(
                    Alert::new()
                        .icon(lucide::CIRCLE_ALERT)
                        .title(s.service_tip_title)
                        .description(s.service_tip_desc),
                );
            }
        });

        if do_refresh {
            self.lan_ip_cached = detect_local_lan_ip();
            bridge.refresh_ipc();
        }
        if do_restart_admin {
            bridge.restart_daemon_with_elevation(
                screen_on,
                sync_on,
                self.settings.server_password.clone(),
                self.settings.sync_server_password.clone(),
                quic_port.unwrap_or(self.settings.server_quic_port),
                udp_port.unwrap_or(self.settings.server_udp_port),
                self.settings.server_recv_dir.clone(),
                true,
            );
        }
        if do_stop_server {
            bridge.apply_capabilities(
                false,
                sync_on,
                self.settings.server_password.clone(),
                self.settings.sync_server_password.clone(),
                self.settings.server_quic_port,
                self.settings.server_udp_port,
                self.settings.server_recv_dir.clone(),
                self.settings.run_server_as_admin,
            );
        }
        if do_start_server
            && let (Some(qp), Some(up)) = (quic_port, udp_port)
        {
            self.settings.server_quic_port = qp;
            self.settings.server_udp_port = up;
            self.mark_settings_dirty();
            bridge.apply_capabilities(
                true,
                sync_on,
                self.settings.server_password.clone(),
                self.settings.sync_server_password.clone(),
                qp,
                up,
                self.settings.server_recv_dir.clone(),
                self.settings.run_server_as_admin,
            );
        }
    }

    fn draw_files_sync_tab(&mut self, ui: &mut egui::Ui, bridge: &SessionBridge) {
        let s = tr(self.settings.language);
        let d = bridge.daemon_info.read().clone();
        let sync_on = d.online && d.file_sync_enabled;
        let screen_on = d.online && d.screen_sharing_enabled;
        let mut toggle_sync_to: Option<bool> = None;

        layout::vstack(ui, SECTION_GAP, |ui| {
            page_header(ui, s.files_title, s.files_desc);

            // Independent Sync Service Control Bar
            Card::new().size(CardSize::Sm).show(ui, |ui| {
                responsive_card_header(
                    ui,
                    s.sync_service_title,
                    s.sync_service_desc,
                    HEADER_ACTION_INLINE_MIN_W,
                    |ui| {
                        if sync_on {
                            ui.add(
                                Badge::new(s.sync_online_badge)
                                    .icon(lucide::FOLDER_SYNC)
                                    .variant(BADGE_SUCCESS),
                            );
                            if ui
                                .add(
                                    Button::new(s.stop_sync_btn)
                                        .icon(lucide::SQUARE)
                                        .variant(DANGER_OUTLINE)
                                        .size(ButtonSize::Sm),
                                )
                                .clicked()
                            {
                                toggle_sync_to = Some(false);
                            }
                        } else {
                            ui.add(
                                Badge::new(s.sync_offline_badge).variant(BadgeVariant::Outline),
                            );
                            if ui
                                .add(
                                    Button::new(s.start_sync_btn)
                                        .icon(lucide::PLAY)
                                        .size(ButtonSize::Sm),
                                )
                                .clicked()
                            {
                                toggle_sync_to = Some(true);
                            }
                        }
                    },
                );
                separator(ui);
                card_content(ui, |ui| {
                    let port = if d.online {
                        d.quic_port
                    } else {
                        self.settings.server_quic_port
                    };
                    let lan_addr = format!("{}:{port}", self.lan_ip_cached);
                    let recently_copied = self.is_copied(ui.ctx(), CopyTarget::LanAddr);
                    let mut copy_lan_clicked = false;
                    let mut open_recv_clicked = false;
                    let render_lan_info = |ui: &mut egui::Ui, copy_clicked: &mut bool| {
                        muted_or_destructive_text(ui, s.lan_address_label, false);
                        ui.label(egui::RichText::new(&lan_addr).code());
                        let copy_btn = if recently_copied {
                            Button::new(s.copied_btn)
                                .icon(lucide::CHECK)
                                .variant(ButtonVariant::Outline)
                                .size(ButtonSize::Xs)
                        } else {
                            Button::new(s.copy_btn)
                                .icon(lucide::COPY)
                                .variant(ButtonVariant::Outline)
                                .size(ButtonSize::Xs)
                        };
                        if ui.add(copy_btn).clicked() {
                            *copy_clicked = true;
                        }
                    };
                    let render_open_recv = |ui: &mut egui::Ui, open_clicked: &mut bool| {
                        if ui
                            .add(
                                Button::new(s.open_folder_btn)
                                    .icon(lucide::FOLDER_OPEN)
                                    .variant(ButtonVariant::Outline)
                                    .size(ButtonSize::Sm),
                            )
                            .clicked()
                        {
                            *open_clicked = true;
                        }
                    };
                    layout::vstack(ui, ITEM_GAP, |ui| {
                        if layout::container_at_least(ui, LAN_BAR_INLINE_MIN_W) {
                            layout::space_between(
                                ui,
                                |ui| {
                                    layout::row(ui, ITEM_GAP, |ui| {
                                        render_lan_info(ui, &mut copy_lan_clicked);
                                    });
                                },
                                |ui| {
                                    render_open_recv(ui, &mut open_recv_clicked);
                                },
                            );
                        } else {
                            layout::wrap_row(ui, ITEM_GAP, |ui| {
                                render_lan_info(ui, &mut copy_lan_clicked);
                                render_open_recv(ui, &mut open_recv_clicked);
                            });
                        }
                        layout::wrap_row(ui, ITEM_GAP, |ui| {
                            muted_or_destructive_text(ui, s.sync_server_password_label, false);
                            let pw_resp = ui.add(
                                Input::new(&mut self.settings.sync_server_password)
                                    .password(!self.show_sync_server_password)
                                    .max_width(DIALOG_PW_INPUT_W)
                                    .hint(s.sync_password_hint),
                            );
                            if pw_resp.changed() {
                                self.mark_settings_dirty();
                            }
                            if d.online && pw_resp.lost_focus() {
                                bridge.send_ipc(IpcRequest::SetPasswords {
                                    screen_password: None,
                                    sync_password: Some(
                                        self.settings.sync_server_password.clone(),
                                    ),
                                });
                            }
                            let eye_icon = if self.show_sync_server_password {
                                lucide::EYE_OFF
                            } else {
                                lucide::EYE
                            };
                            let eye_btn = ui.add(
                                Button::new(s.show_pw_tooltip)
                                    .icon(eye_icon)
                                    .variant(ButtonVariant::Outline)
                                    .size(ButtonSize::Icon),
                            );
                            tooltip(eye_btn.clone(), s.show_pw_tooltip);
                            if eye_btn.clicked() {
                                self.show_sync_server_password = !self.show_sync_server_password;
                            }
                        });
                    });
                    if copy_lan_clicked {
                        self.set_copied(ui.ctx(), CopyTarget::LanAddr, lan_addr);
                    }
                    if open_recv_clicked {
                        let recv = if d.online && !d.recv_dir.is_empty() {
                            PathBuf::from(&d.recv_dir)
                        } else {
                            self.settings.effective_recv_dir()
                        };
                        open_in_explorer(&recv);
                    }
                });
            });

            if let Some(next_sync) = toggle_sync_to {
                self.settings.sync_auto_start = next_sync;
                self.mark_settings_dirty();
                bridge.apply_capabilities(
                    screen_on,
                    next_sync,
                    self.settings.server_password.clone(),
                    self.settings.sync_server_password.clone(),
                    self.settings.server_quic_port,
                    self.settings.server_udp_port,
                    self.settings.server_recv_dir.clone(),
                    self.settings.run_server_as_admin,
                );
            }

            if let Some(err) = d
                .last_ipc_error
                .as_deref()
                .or_else(|| d.online.then_some(d.last_error.as_deref()).flatten())
            {
                ui.add(
                    Alert::new()
                        .variant(AlertVariant::Destructive)
                        .icon(lucide::CIRCLE_ALERT)
                        .title(s.err_prefix)
                        .description(err),
                );
            }

            // 2 Sub-tabs: Folder Sync & Quick File Transfer
            layout::vstack(ui, Tabs::content_gap(ui), |ui| {
                ui.add(
                    Tabs::new(
                        &mut self.files_sub_tab,
                        &[s.subtab_folder_sync, s.subtab_quick_transfer],
                    )
                    .variant(TabsVariant::Line),
                );
                if self.files_sub_tab == 0 {
                    self.draw_folder_sync_subtab(ui, bridge, &d);
                } else {
                    self.draw_quick_transfer_subtab(ui, bridge, &d);
                }
            });
        });
    }

    fn draw_folder_sync_subtab(
        &mut self,
        ui: &mut egui::Ui,
        bridge: &SessionBridge,
        d: &crate::session::DaemonStatusInfo,
    ) {
        let s = tr(self.settings.language);
        let folders = bridge.sync_folders.read().clone();

        layout::vstack(ui, CARD_GAP, |ui| {
            Card::new().size(CardSize::Sm).show(ui, |ui| {
                responsive_card_header(
                    ui,
                    s.folder_sync_title,
                    s.folder_sync_desc,
                    HEADER_MULTI_BTN_INLINE_MIN_W,
                    |ui| {
                        if !folders.is_empty()
                            && ui
                                .add_enabled(
                                    d.online && d.file_sync_enabled,
                                    Button::new(s.sync_all_btn)
                                        .icon(lucide::REFRESH_CW)
                                        .variant(ButtonVariant::Outline)
                                        .size(ButtonSize::Sm),
                                )
                                .clicked()
                        {
                            bridge.send_ipc(IpcRequest::TriggerSyncNow { folder_id: None });
                        }
                        if ui
                            .add(
                                Button::new(s.add_folder_btn)
                                    .icon(lucide::PLUS)
                                    .size(ButtonSize::Sm),
                            )
                            .clicked()
                        {
                            self.open_add_sync_dialog();
                        }
                    },
                );
            });

            if folders.is_empty() {
                Card::new().size(CardSize::Sm).show(ui, |ui| {
                    card_content(ui, |ui| {
                        muted_or_destructive_text(ui, s.no_sync_folders, false);
                    });
                });
                return;
            }

            let mut edit_target: Option<SyncFolderSummary> = None;
            for folder in &folders {
                let id_copied = self.is_folder_id_copied(ui.ctx(), &folder.folder_id);
                let mode_label = match folder.mode.as_str() {
                    "send-only" => s.sync_send_only,
                    "receive-only" => s.sync_recv_only,
                    _ => s.sync_two_way,
                };
                let last_text = format!(
                    "{}: {}",
                    s.last_sync_label,
                    format_sync_time(folder.last_sync_unix, s)
                );

                let mut open_folder_clicked = false;
                let mut copy_id_clicked = false;
                let mut edit_clicked = false;
                let mut toggle_pause_clicked = false;
                let mut sync_now_clicked = false;
                let mut remove_clicked = false;

                Card::new()
                    .size(CardSize::Sm)
                    .footer(|ui| {
                        let mut draw_left_actions = |ui: &mut egui::Ui| {
                            if ui
                                .add(
                                    Button::new(s.open_folder_btn)
                                        .icon(lucide::FOLDER_OPEN)
                                        .variant(ButtonVariant::Outline)
                                        .size(ButtonSize::Sm),
                                )
                                .clicked()
                            {
                                open_folder_clicked = true;
                            }
                            let copy_btn = if id_copied {
                                Button::new(s.copied_btn)
                                    .icon(lucide::CHECK)
                                    .variant(ButtonVariant::Outline)
                                    .size(ButtonSize::Sm)
                            } else {
                                Button::new(s.copy_btn)
                                    .icon(lucide::COPY)
                                    .variant(ButtonVariant::Outline)
                                    .size(ButtonSize::Sm)
                            };
                            let copy_resp = ui.add(copy_btn);
                            tooltip(copy_resp.clone(), s.copy_id_tooltip);
                            if copy_resp.clicked() {
                                copy_id_clicked = true;
                            }
                            if ui
                                .add(
                                    Button::new(s.edit_btn)
                                        .icon(lucide::PENCIL)
                                        .variant(ButtonVariant::Outline)
                                        .size(ButtonSize::Sm),
                                )
                                .clicked()
                            {
                                edit_clicked = true;
                            }
                        };
                        let mut draw_right_actions = |ui: &mut egui::Ui| {
                            let pause_lbl = if folder.paused {
                                s.resume_btn
                            } else {
                                s.pause_btn
                            };
                            let pause_icon = if folder.paused {
                                lucide::PLAY
                            } else {
                                lucide::PAUSE
                            };
                            if ui
                                .add(
                                    Button::new(pause_lbl)
                                        .icon(pause_icon)
                                        .variant(ButtonVariant::Outline)
                                        .size(ButtonSize::Sm),
                                )
                                .clicked()
                            {
                                toggle_pause_clicked = true;
                            }
                            if ui
                                .add_enabled(
                                    !folder.paused && d.online && d.file_sync_enabled,
                                    Button::new(s.sync_now_btn)
                                        .icon(lucide::REFRESH_CW)
                                        .size(ButtonSize::Sm),
                                )
                                .clicked()
                            {
                                sync_now_clicked = true;
                            }
                            if ui
                                .add(
                                    Button::new(s.remove_btn)
                                        .icon(lucide::TRASH_2)
                                        .variant(DANGER_OUTLINE)
                                        .size(ButtonSize::IconSm),
                                )
                                .clicked()
                            {
                                remove_clicked = true;
                            }
                        };
                        if layout::container_at_least(ui, FOLDER_FOOTER_INLINE_MIN_W) {
                            layout::space_between(
                                ui,
                                |ui| {
                                    layout::row(ui, ITEM_GAP, draw_left_actions);
                                },
                                |ui| {
                                    layout::row(ui, ITEM_GAP, draw_right_actions);
                                },
                            );
                        } else {
                            layout::wrap_row(ui, ITEM_GAP, |ui| {
                                draw_left_actions(ui);
                                draw_right_actions(ui);
                            });
                        }
                    })
                    .show(ui, |ui| {
                        let wrapped_dir = wrappable_path(&folder.root_dir);
                        card_header(ui, &folder.folder_id, &wrapped_dir);
                        card_content(ui, |ui| {
                            layout::wrap_row(ui, COMPACT_GAP, |ui| {
                                ui.add(Badge::new(mode_label).variant(BadgeVariant::Secondary));
                                ui.add(
                                    Badge::new(format!(
                                        "{} {}",
                                        folder.file_count, s.tracked_files_unit
                                    ))
                                    .variant(BadgeVariant::Outline),
                                );
                                if folder.paused {
                                    ui.add(
                                        Badge::new(s.folder_paused_badge)
                                            .variant(BADGE_WARNING),
                                    );
                                } else if folder.syncing {
                                    ui.add(
                                        Badge::new(s.peer_state_syncing)
                                            .icon(shadcn_egui::components::icon::Glyph::Spinner)
                                            .variant(BADGE_TELEMETRY),
                                    );
                                } else {
                                    ui.add(
                                        Badge::new(&last_text).variant(BadgeVariant::Outline),
                                    );
                                }
                            });
                        });
                        separator(ui);
                        card_content(ui, |ui| {
                            layout::vstack(ui, ITEM_GAP, |ui| {
                                if folder.peers.is_empty() {
                                    muted_or_destructive_text(ui, s.passive_server_hint, false);
                                } else {
                                    muted_or_destructive_text(ui, s.connected_peers_label, false);
                                    ItemGroup::new().variant(ItemVariant::Outline).show(ui, |ui| {
                                        for (pidx, peer) in folder.peers.iter().enumerate() {
                                            if pidx > 0 {
                                                item_separator(ui);
                                            }
                                            let title = if peer.display_name.trim().is_empty() {
                                                peer.addr.as_str()
                                            } else {
                                                peer.display_name.as_str()
                                            };
                                            let mut desc = peer.addr.clone();
                                            if let Some(err) = &peer.last_error {
                                                desc = format!("{} • {err}", peer.addr);
                                            } else if let Some(ts) = peer.last_sync_unix {
                                                desc = format!(
                                                    "{} • {} ({}↓ / {}↑)",
                                                    peer.addr,
                                                    format_sync_time(Some(ts), s),
                                                    peer.last_downloaded,
                                                    peer.last_uploaded
                                                );
                                            }
                                            Item::new()
                                                .id_salt(("zc_sync_peer", &folder.folder_id, pidx))
                                                .size(ItemSize::Xs)
                                                .icon(lucide::SERVER)
                                                .title(title)
                                                .description(desc)
                                                .show(ui, |ui| match peer.state.as_str() {
                                                    "syncing" => {
                                                        ui.add(
                                                            Badge::new(s.peer_state_syncing)
                                                                .icon(
                                                                    shadcn_egui::components::icon::Glyph::Spinner,
                                                                )
                                                                .variant(BADGE_TELEMETRY),
                                                        );
                                                    }
                                                    "synced" => {
                                                        ui.add(
                                                            Badge::new(s.peer_state_synced)
                                                                .icon(lucide::CHECK)
                                                                .variant(BADGE_SUCCESS),
                                                        );
                                                    }
                                                    "error" => {
                                                        ui.add(
                                                            Badge::new(s.peer_state_error)
                                                                .icon(lucide::CIRCLE_ALERT)
                                                                .variant(BadgeVariant::Destructive),
                                                        );
                                                    }
                                                    _ => {
                                                        ui.add(
                                                            Badge::new(s.peer_state_idle)
                                                                .variant(BadgeVariant::Outline),
                                                        );
                                                    }
                                                });
                                        }
                                    });
                                }
                            });
                        });
                    });
                if open_folder_clicked {
                    open_in_explorer(Path::new(&folder.root_dir));
                }
                if copy_id_clicked {
                    self.set_copied_folder_id(ui.ctx(), folder.folder_id.clone());
                }
                if edit_clicked {
                    edit_target = Some(folder.clone());
                }
                if toggle_pause_clicked {
                    bridge.send_ipc(IpcRequest::SetSyncFolderPaused {
                        folder_id: folder.folder_id.clone(),
                        paused: !folder.paused,
                    });
                }
                if sync_now_clicked {
                    bridge.send_ipc(IpcRequest::TriggerSyncNow {
                        folder_id: Some(folder.folder_id.clone()),
                    });
                }
                if remove_clicked {
                    bridge.send_ipc(IpcRequest::RemoveSyncFolder {
                        folder_id: folder.folder_id.clone(),
                    });
                }
            }

            if let Some(summary) = edit_target {
                self.open_edit_sync_dialog(&summary);
            }
        });
    }

    fn draw_quick_transfer_subtab(
        &mut self,
        ui: &mut egui::Ui,
        bridge: &SessionBridge,
        d: &crate::session::DaemonStatusInfo,
    ) {
        let s = tr(self.settings.language);
        let presets = self.build_server_presets(bridge);
        let mut preset_labels: Vec<String> = vec![s.manual_entry_option.to_string()];
        preset_labels.extend(presets.iter().map(|p| p.label.clone()));
        let preset_refs: Vec<&str> = preset_labels.iter().map(String::as_str).collect();
        if self.adhoc_target_idx >= preset_refs.len() {
            self.adhoc_target_idx = 0;
        }

        let target_trimmed_non_empty = !self.adhoc_target_addr.trim().is_empty();
        let target_valid = parse_server_addr(&self.adhoc_target_addr).is_ok();
        let queue_non_empty = !self.adhoc_files.is_empty();
        let can_send = queue_non_empty && target_valid;
        let mut do_send_files = false;
        let mut do_clear_files = false;
        let mut pending_recv_dir: Option<String> = None;

        layout::vstack(ui, CARD_GAP, |ui| {
            // Card 1: Quick Send Files
            Card::new()
                .footer(|ui| {
                    layout::space_between(
                        ui,
                        |ui| {
                            if queue_non_empty
                                && ui
                                    .add(
                                        Button::new(s.clear_queue_btn)
                                            .variant(ButtonVariant::Outline)
                                            .size(ButtonSize::Sm),
                                    )
                                    .clicked()
                            {
                                do_clear_files = true;
                            }
                        },
                        |ui| {
                            if ui
                                .add_enabled(
                                    can_send,
                                    Button::new(s.send_now_btn).icon(lucide::UPLOAD),
                                )
                                .clicked()
                            {
                                do_send_files = true;
                            }
                        },
                    );
                })
                .show(ui, |ui| {
                    card_header_opt(ui, s.adhoc_title, s.adhoc_desc);
                    separator(ui);
                    card_content(ui, |ui| {
                        layout::vstack(ui, CARD_GAP, |ui| {
                            FieldGroup::new().show(ui, |ui| {
                                if !presets.is_empty() {
                                    Field::new()
                                        .responsive(true)
                                        .label(s.adhoc_select_server_label)
                                        .show(ui, |ui| {
                                            if ui
                                                .add(
                                                    Select::new(
                                                        "zc_adhoc_server_pick",
                                                        &mut self.adhoc_target_idx,
                                                        &preset_refs,
                                                    )
                                                    .width(CONTROL_W),
                                                )
                                                .changed()
                                                && self.adhoc_target_idx > 0
                                                && let Some(p) =
                                                    presets.get(self.adhoc_target_idx - 1)
                                            {
                                                self.adhoc_target_addr = p.addr.clone();
                                                self.adhoc_target_password = p
                                                    .saved_sync_password
                                                    .clone()
                                                    .unwrap_or_else(|| {
                                                        self.settings.sync_client_password.clone()
                                                    });
                                            }
                                        });
                                }

                                Field::new()
                                    .responsive(true)
                                    .label(s.adhoc_target_label)
                                    .show(ui, |ui| {
                                        ui.add(
                                            Input::new(&mut self.adhoc_target_addr)
                                                .monospace(true)
                                                .invalid(target_trimmed_non_empty && !target_valid)
                                                .max_width(CONTROL_W)
                                                .hint(s.server_addr_hint),
                                        );
                                    });

                                Field::new()
                                    .responsive(true)
                                    .label(s.sync_password_label)
                                    .show(ui, |ui| {
                                        layout::row(ui, ITEM_GAP, |ui| {
                                            ui.add(
                                                Input::new(&mut self.adhoc_target_password)
                                                    .password(!self.show_adhoc_password)
                                                    .max_width(PW_INPUT_W)
                                                    .hint(s.sync_password_hint),
                                            );
                                            let eye_icon = if self.show_adhoc_password {
                                                lucide::EYE_OFF
                                            } else {
                                                lucide::EYE
                                            };
                                            let eye_btn = ui.add(
                                                Button::new(s.show_pw_tooltip)
                                                    .icon(eye_icon)
                                                    .variant(ButtonVariant::Outline)
                                                    .size(ButtonSize::Icon),
                                            );
                                            tooltip(eye_btn.clone(), s.show_pw_tooltip);
                                            if eye_btn.clicked() {
                                                self.show_adhoc_password =
                                                    !self.show_adhoc_password;
                                            }
                                        });
                                    });

                                Field::new()
                                    .responsive(true)
                                    .label(s.file_path_label)
                                    .show(ui, |ui| {
                                        if ui
                                            .add(
                                                Button::new(s.choose_files_btn)
                                                    .icon(lucide::FOLDER_OPEN)
                                                    .variant(ButtonVariant::Outline),
                                            )
                                            .clicked()
                                        {
                                            self.spawn_file_dialog(bridge, FileDialogKind::AdHocFiles);
                                        }
                                    });
                            });

                            if self.adhoc_files.is_empty() {
                                muted_or_destructive_text(ui, s.no_files_queued, false);
                            } else {
                                let mut remove_idx: Option<usize> = None;
                                ItemGroup::new().variant(ItemVariant::Outline).show(ui, |ui| {
                                    for (idx, path) in self.adhoc_files.iter().enumerate() {
                                        if idx > 0 {
                                            item_separator(ui);
                                        }
                                        let name = path
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .unwrap_or("file");
                                        Item::new()
                                            .id_salt(("zc_queued_file", idx))
                                            .size(ItemSize::Xs)
                                            .icon(lucide::FILE_UP)
                                            .title(name)
                                            .description(wrappable_path(&path.display().to_string()))
                                            .show(ui, |ui| {
                                                if ui
                                                    .add(
                                                        Button::new(s.remove_btn)
                                                            .icon(lucide::TRASH_2)
                                                            .variant(DANGER_OUTLINE)
                                                            .size(ButtonSize::IconSm),
                                                    )
                                                    .clicked()
                                                {
                                                    remove_idx = Some(idx);
                                                }
                                            });
                                    }
                                });
                                if let Some(idx) = remove_idx {
                                    self.adhoc_files.remove(idx);
                                }
                            }
                        });
                    });
                });

            if do_clear_files {
                self.adhoc_files.clear();
            }
            if do_send_files && let Ok(parsed_addr) = parse_server_addr(&self.adhoc_target_addr) {
                let peer_addr = parsed_addr.to_string();
                let pw = self.adhoc_target_password.clone();
                let files = std::mem::take(&mut self.adhoc_files);
                self.settings.sync_auto_start = true;
                self.settings.sync_client_password = pw.clone();
                self.settings
                    .saved_sync_passwords
                    .insert(peer_addr.clone(), pw.clone());
                self.mark_settings_dirty();
                for path in files {
                    bridge.send_ipc_ensuring_sync(
                        IpcRequest::TriggerAdHocSend {
                            peer_addr: peer_addr.clone(),
                            password: pw.clone(),
                            file_path: path.display().to_string(),
                        },
                        self.settings.server_password.clone(),
                        self.settings.sync_server_password.clone(),
                        self.settings.server_quic_port,
                        self.settings.server_udp_port,
                        self.settings.server_recv_dir.clone(),
                        self.settings.run_server_as_admin,
                    );
                }
            }

            // Card 2: Receive Folder Shortcut
            let effective_recv = if d.online && !d.recv_dir.is_empty() {
                PathBuf::from(&d.recv_dir)
            } else {
                self.settings.effective_recv_dir()
            };
            let wrapped_recv = wrappable_path(&effective_recv.display().to_string());
            Card::new().size(CardSize::Sm).show(ui, |ui| {
                responsive_card_header(
                    ui,
                    s.recv_shortcut_title,
                    &wrapped_recv,
                    HEADER_ACTION_INLINE_MIN_W,
                    |ui| {
                        if ui
                            .add(
                                Button::new(s.open_folder_btn)
                                    .icon(lucide::EXTERNAL_LINK)
                                    .variant(ButtonVariant::Outline)
                                    .size(ButtonSize::Sm),
                            )
                            .clicked()
                        {
                            open_in_explorer(&effective_recv);
                        }
                        if ui
                            .add(
                                Button::new(s.change_dir_btn)
                                    .icon(lucide::FOLDER_OPEN)
                                    .variant(ButtonVariant::Outline)
                                    .size(ButtonSize::Sm),
                            )
                            .clicked()
                        {
                            self.spawn_file_dialog(bridge, FileDialogKind::RecvDir);
                        }
                        if ui
                            .add(
                                Button::new(s.reset_default_btn)
                                    .icon(lucide::ROTATE_CCW)
                                    .variant(ButtonVariant::Ghost)
                                    .size(ButtonSize::Sm),
                            )
                            .clicked()
                        {
                            pending_recv_dir = Some(String::new());
                        }
                    },
                );
            });
            if let Some(new_dir) = pending_recv_dir {
                self.apply_recv_dir_change(new_dir, bridge);
            }

            // Card 3: Active & Recent Transfers (Daemon + Remote Drop)
            let daemon_tx = bridge.daemon_transfers.read().clone();
            let remote_tx: Vec<_> = bridge
                .active_sessions()
                .into_iter()
                .flat_map(|sess| sess.transfers.read().clone())
                .collect();
            let has_clearable_tx = daemon_tx.iter().any(|t| t.done || t.error.is_some())
                || remote_tx.iter().any(|t| t.done || t.error.is_some());
            let mut do_clear_history = false;

            Card::new().size(CardSize::Sm).show(ui, |ui| {
                responsive_card_header(
                    ui,
                    s.transfers_history_title,
                    "",
                    HEADER_ACTION_INLINE_MIN_W,
                    |ui| {
                        if ui
                            .add_enabled(
                                has_clearable_tx,
                                Button::new(s.clear_transfers_btn)
                                    .icon(lucide::TRASH_2)
                                    .variant(ButtonVariant::Outline)
                                    .size(ButtonSize::Sm),
                            )
                            .clicked()
                        {
                            do_clear_history = true;
                        }
                    },
                );
                separator(ui);
                card_content(ui, |ui| {
                    if daemon_tx.is_empty() && remote_tx.is_empty() {
                        muted_or_destructive_text(ui, s.no_transfers_yet, false);
                    } else {
                        ItemGroup::new().variant(ItemVariant::Outline).show(ui, |ui| {
                            let mut row_idx = 0usize;
                            for tx in &daemon_tx {
                                if row_idx > 0 {
                                    item_separator(ui);
                                }
                                row_idx += 1;
                                let frac = if tx.total_bytes > 0 {
                                    (tx.transferred_bytes as f32 / tx.total_bytes as f32)
                                        .clamp(0.0, 1.0)
                                } else {
                                    1.0
                                };
                                let is_recv = tx.direction == "recv";
                                let dir_badge = if is_recv {
                                    s.dir_recv_badge
                                } else {
                                    s.dir_send_badge
                                };
                                let icon = if is_recv {
                                    lucide::FILE_DOWN
                                } else {
                                    lucide::FILE_UP
                                };
                                Item::new()
                                    .id_salt(("zc_dtx", &tx.transfer_id))
                                    .size(ItemSize::Sm)
                                    .icon(icon)
                                    .title(&tx.file_name)
                                    .description(format!("{dir_badge} • {}", tx.peer_addr))
                                    .show(ui, |ui| {
                                        ui.add(
                                            Badge::new(dir_badge).variant(BadgeVariant::Outline),
                                        );
                                        ui.add(
                                            Progress::new(frac).desired_width(TRANSFER_PROGRESS_W),
                                        );
                                        if let Some(err) = &tx.error {
                                            ui.add(
                                                Badge::new(format!(
                                                    "{}: {err}",
                                                    s.transfer_failed
                                                ))
                                                .variant(BadgeVariant::Destructive),
                                            );
                                        } else if tx.done {
                                            ui.add(
                                                Badge::new(s.transfer_done).variant(BADGE_SUCCESS),
                                            );
                                        } else {
                                            let pct = (frac * 100.0).round() as u32;
                                            let act = if is_recv {
                                                s.transfer_receiving
                                            } else {
                                                s.transfer_sending
                                            };
                                            ui.add(
                                                Badge::new(format!("{act} ({pct}%)"))
                                                    .variant(BadgeVariant::Secondary),
                                            );
                                        }
                                    });
                            }
                            for (idx, tx) in remote_tx.iter().enumerate() {
                                if row_idx > 0 {
                                    item_separator(ui);
                                }
                                row_idx += 1;
                                let frac = if tx.total_bytes > 0 {
                                    (tx.transferred_bytes as f32 / tx.total_bytes as f32)
                                        .clamp(0.0, 1.0)
                                } else {
                                    1.0
                                };
                                Item::new()
                                    .id_salt(("zc_rtx", idx))
                                    .size(ItemSize::Sm)
                                    .icon(lucide::FILE_UP)
                                    .title(&tx.file_name)
                                    .show(ui, |ui| {
                                        ui.add(
                                            Progress::new(frac).desired_width(TRANSFER_PROGRESS_W),
                                        );
                                        if let Some(err) = &tx.error {
                                            ui.add(
                                                Badge::new(format!(
                                                    "{}: {err}",
                                                    s.transfer_failed
                                                ))
                                                .variant(BadgeVariant::Destructive),
                                            );
                                        } else if tx.done {
                                            ui.add(
                                                Badge::new(s.transfer_done).variant(BADGE_SUCCESS),
                                            );
                                        } else {
                                            let pct = (frac * 100.0).round() as u32;
                                            ui.add(
                                                Badge::new(format!(
                                                    "{} ({pct}%)",
                                                    s.transfer_sending
                                                ))
                                                .variant(BadgeVariant::Secondary),
                                            );
                                        }
                                    });
                            }
                        });
                    }
                });
            });
            if do_clear_history {
                bridge.clear_transfer_history();
            }
        });
    }

    fn draw_obs_tab(&mut self, ui: &mut egui::Ui, bridge: &SessionBridge) {
        let s = tr(self.settings.language);
        let obs_path_str = self.obs_plugin_path.display().to_string();
        let installed = self.obs_installed;
        let path_copied = self.is_copied(ui.ctx(), CopyTarget::ObsPath);
        let uac_busy = self.pending_uac_rx.is_some();

        let mut do_refresh_obs = false;
        let mut do_install_obs = false;
        let mut do_copy_obs_path = false;
        layout::vstack(ui, SECTION_GAP, |ui| {
            page_header(ui, s.obs_title, s.obs_desc);

            Card::new()
                .footer(|ui| {
                    layout::space_between(
                        ui,
                        |ui| {
                            if ui
                                .add(
                                    Button::new(s.refresh_btn)
                                        .icon(lucide::REFRESH_CW)
                                        .variant(ButtonVariant::Outline),
                                )
                                .clicked()
                            {
                                do_refresh_obs = true;
                            }
                        },
                        |ui| {
                            if ui
                                .add_enabled(
                                    !uac_busy,
                                    Button::new(s.obs_install_btn).icon(lucide::CLAPPERBOARD),
                                )
                                .clicked()
                            {
                                do_install_obs = true;
                            }
                        },
                    );
                })
                .show(ui, |ui| {
                    card_header_with_action_opt(ui, s.obs_status_title, s.obs_status_desc, |ui| {
                        if installed {
                            ui.add(
                                Badge::new(s.obs_installed_badge)
                                    .icon(lucide::CHECK)
                                    .variant(BADGE_SUCCESS),
                            );
                        } else {
                            ui.add(Badge::new(s.obs_missing_badge).variant(BadgeVariant::Outline));
                        }
                    });
                    separator(ui);
                    card_content(ui, |ui| {
                        layout::vstack(ui, CARD_GAP, |ui| {
                            Field::new()
                                .horizontal()
                                .label(s.obs_plugin_path_label)
                                .show(ui, |ui| {
                                    if copyable_path_block(
                                        ui,
                                        &obs_path_str,
                                        path_copied,
                                        s.copy_path_tooltip,
                                        s.copy_btn,
                                        s.copied_btn,
                                    ) {
                                        do_copy_obs_path = true;
                                    }
                                });

                            if let Some((ok, msg)) = &self.obs_install_feedback {
                                if *ok {
                                    ui.add(
                                        Alert::new()
                                            .icon(lucide::CHECK)
                                            .title(s.obs_installed_badge)
                                            .description(msg),
                                    );
                                } else {
                                    ui.add(
                                        Alert::new()
                                            .variant(AlertVariant::Destructive)
                                            .icon(lucide::CIRCLE_ALERT)
                                            .title(s.err_prefix)
                                            .description(msg),
                                    );
                                }
                            }
                        });
                    });
                });

            Card::new().show(ui, |ui| {
                card_header_opt(ui, s.obs_guide_title, s.obs_guide_desc);
                separator(ui);
                card_content(ui, |ui| {
                    layout::vstack(ui, ITEM_GAP, |ui| {
                        for (idx, step_text) in
                            [s.obs_step_1, s.obs_step_2, s.obs_step_3, s.obs_step_4]
                                .into_iter()
                                .enumerate()
                        {
                            layout::row_top(ui, ITEM_GAP, |ui| {
                                ui.add(
                                    Badge::new((idx + 1).to_string())
                                        .variant(BadgeVariant::Secondary),
                                );
                                label(ui, step_text);
                            });
                        }
                    });
                });
            });
        });

        if do_copy_obs_path {
            self.set_copied(ui.ctx(), CopyTarget::ObsPath, obs_path_str);
        }
        if do_refresh_obs {
            self.obs_installed = self.obs_plugin_path.exists();
        }
        if do_install_obs {
            self.spawn_uac_task(bridge, || {
                UacTaskResult::ObsInstall(install_obs_plugin_from_app())
            });
        }
    }

    fn draw_settings_tab(
        &mut self,
        ui: &mut egui::Ui,
        bridge: &SessionBridge,
        actions: &mut UiFrameActions,
    ) {
        let s = tr(self.settings.language);
        let d = bridge.daemon_info.read().clone();
        let cfg_dir = self.config_dir_cached.clone();
        let cfg_copied = self.is_copied(ui.ctx(), CopyTarget::ConfigDir);
        let mut do_copy_cfg = false;

        layout::vstack(ui, SECTION_GAP, |ui| {
            page_header(ui, s.settings_title, s.settings_desc);

            Card::new().show(ui, |ui| {
                card_header_opt(ui, s.system_settings_title, "");
                separator(ui);
                card_content(ui, |ui| {
                    layout::vstack(ui, CARD_GAP, |ui| {
                        FieldGroup::new().show(ui, |ui| {
                            let uac_busy = self.pending_uac_rx.is_some();
                            let mut autostart = self.settings.start_server_with_windows;
                            let mut toggle_autostart = None;
                            Field::new()
                                .horizontal()
                                .label(s.autostart_server_label)
                                .description(s.autostart_server_desc)
                                .show(ui, |ui| {
                                    if ui
                                        .add_enabled(!uac_busy, Switch::new(&mut autostart))
                                        .changed()
                                    {
                                        toggle_autostart = Some(autostart);
                                    }
                                });

                            let mut run_admin = self.settings.run_server_as_admin;
                            let mut toggle_run_admin = None;
                            Field::new()
                                .horizontal()
                                .label(s.run_as_admin_label)
                                .description(s.run_as_admin_desc)
                                .show(ui, |ui| {
                                    if ui
                                        .add_enabled(!uac_busy, Switch::new(&mut run_admin))
                                        .changed()
                                    {
                                        toggle_run_admin = Some(run_admin);
                                    }
                                });

                            if let Some(target_enabled) = toggle_autostart {
                                let run_as_admin = self.settings.run_server_as_admin;
                                self.spawn_uac_task(bridge, move || {
                                    UacTaskResult::AutostartToggle {
                                        target_enabled,
                                        res: crate::autostart::apply_server_autostart(
                                            target_enabled,
                                            run_as_admin,
                                        ),
                                    }
                                });
                            } else if let Some(target_admin) = toggle_run_admin {
                                if self.settings.start_server_with_windows {
                                    self.spawn_uac_task(bridge, move || {
                                        UacTaskResult::RunAsAdminToggle {
                                            target_admin,
                                            res: crate::autostart::apply_server_autostart(
                                                true,
                                                target_admin,
                                            ),
                                        }
                                    });
                                } else {
                                    self.settings.run_server_as_admin = target_admin;
                                    self.autostart_feedback = None;
                                    self.mark_settings_dirty();
                                    if d.online && !d.running_as_service {
                                        bridge.restart_daemon_with_elevation(
                                            d.screen_sharing_enabled,
                                            d.file_sync_enabled,
                                            self.settings.server_password.clone(),
                                            self.settings.sync_server_password.clone(),
                                            self.settings.server_quic_port,
                                            self.settings.server_udp_port,
                                            self.settings.server_recv_dir.clone(),
                                            target_admin,
                                        );
                                    }
                                }
                            }
                        });

                        if let Some(err) = &self.autostart_feedback {
                            ui.add(
                                Alert::new()
                                    .variant(AlertVariant::Destructive)
                                    .icon(lucide::CIRCLE_ALERT)
                                    .title(s.err_prefix)
                                    .description(err),
                            );
                        }
                    });
                });
            });

            Card::new().show(ui, |ui| {
                card_header_opt(ui, s.appearance_title, s.appearance_desc);
                separator(ui);
                card_content(ui, |ui| {
                    FieldGroup::new().show(ui, |ui| {
                        let mut lang_idx = match self.settings.language {
                            Language::Vi => 0,
                            Language::En => 1,
                        };
                        Field::new()
                            .horizontal()
                            .label(s.language_label)
                            .show(ui, |ui| {
                                if ui
                                    .add(
                                        Select::new(
                                            "zc_lang",
                                            &mut lang_idx,
                                            &[s.language_vi, s.language_en],
                                        )
                                        .width(CONTROL_W),
                                    )
                                    .changed()
                                {
                                    let next = if lang_idx == 1 {
                                        Language::En
                                    } else {
                                        Language::Vi
                                    };
                                    self.settings.language = next;
                                    self.mark_settings_dirty();
                                    actions.new_language = Some(next);
                                }
                            });

                        let mut theme_idx = match self.settings.theme_mode {
                            ThemeMode::Dark => 0,
                            ThemeMode::Light => 1,
                            ThemeMode::System => 2,
                        };
                        Field::new().horizontal().label(s.theme_label).show(ui, |ui| {
                            if ui
                                .add(
                                    Select::new(
                                        "zc_theme",
                                        &mut theme_idx,
                                        &[s.theme_dark, s.theme_light, s.theme_system],
                                    )
                                    .width(CONTROL_W),
                                )
                                .changed()
                            {
                                let next_mode = match theme_idx {
                                    1 => ThemeMode::Light,
                                    2 => ThemeMode::System,
                                    _ => ThemeMode::Dark,
                                };
                                self.settings.theme_mode = next_mode;
                                self.mark_settings_dirty();
                                apply_theme_mode(ui.ctx(), next_mode);
                                actions.new_theme_mode = Some(next_mode);
                            }
                        });
                    });
                });
            });

            Card::new().show(ui, |ui| {
                card_header_opt(ui, s.shortcuts_title, s.shortcuts_desc);
                separator(ui);
                card_content(ui, |ui| {
                    layout::vstack(ui, CARD_GAP, |ui| {
                        shortcut_row(ui, s.shortcut_mouse_lock, &["Ctrl", "Alt", "Shift"]);
                        separator(ui);
                        shortcut_row(ui, s.shortcut_toggle_hud, &["Ctrl", "Alt", "H"]);
                    });
                });
            });

            Card::new().show(ui, |ui| {
                card_header_opt(ui, s.about_title, s.about_desc);
                separator(ui);
                card_content(ui, |ui| {
                    layout::vstack(ui, CARD_GAP, |ui| {
                        layout::row(ui, ITEM_GAP, |ui| {
                            brand::draw_logo_mark(ui, 24.0);
                            brand::draw_wordmark(ui, TextSize::Base);
                            ui.add(
                                Badge::new(concat!("v", env!("CARGO_PKG_VERSION")))
                                    .variant(BadgeVariant::Secondary),
                            );
                        });
                        Field::new()
                            .horizontal()
                            .label(s.config_dir_label)
                            .show(ui, |ui| {
                                if copyable_path_block(
                                    ui,
                                    &cfg_dir,
                                    cfg_copied,
                                    s.copy_path_tooltip,
                                    s.copy_btn,
                                    s.copied_btn,
                                ) {
                                    do_copy_cfg = true;
                                }
                            });
                    });
                });
            });
        });

        if do_copy_cfg {
            self.set_copied(ui.ctx(), CopyTarget::ConfigDir, cfg_dir);
        }
    }
}

// =========================================================================
// Dedicated Remote Desktop Window UI (1 window per Server, VNC-style HUD)
// =========================================================================

fn draw_stream_settings_fields(
    ui: &mut egui::Ui,
    id_prefix: &str,
    cfg: &mut ServerStreamSettings,
    s: &Strings,
) -> bool {
    let mut changed = false;

    Field::new()
        .horizontal()
        .label(s.preset_label)
        .show(ui, |ui| {
            layout::wrap_row(ui, COMPACT_GAP, |ui| {
                for (preset, lbl) in [
                    (StreamPreset::LanUltra, s.preset_lan_ultra),
                    (StreamPreset::Balanced, s.preset_balanced),
                    (StreamPreset::WifiSaver, s.preset_wifi_saver),
                ] {
                    if ui
                        .add(
                            Button::new(lbl)
                                .variant(ButtonVariant::Outline)
                                .size(ButtonSize::Sm),
                        )
                        .clicked()
                    {
                        cfg.apply_preset(preset);
                        changed = true;
                    }
                }
            });
        });

    let codec_id = format!("{id_prefix}_codec");
    let mut codec_idx = match cfg.codec {
        VideoCodec::H264 => 0,
        VideoCodec::Hevc => 1,
    };
    Field::new().horizontal().label(s.codec_label).show(ui, |ui| {
        if ui
            .add(
                Select::new(
                    &codec_id,
                    &mut codec_idx,
                    &["H.264 (Low Latency)", "HEVC / H.265"],
                )
                .width(CONTROL_W),
            )
            .changed()
        {
            cfg.codec = if codec_idx == 1 {
                VideoCodec::Hevc
            } else {
                VideoCodec::H264
            };
            changed = true;
        }
    });

    let fps_id = format!("{id_prefix}_fps");
    let mut fps_idx = match cfg.target_fps {
        30 => 0,
        120 => 2,
        144 => 3,
        _ => 1,
    };
    Field::new().horizontal().label(s.fps_label).show(ui, |ui| {
        if ui
            .add(
                Select::new(
                    &fps_id,
                    &mut fps_idx,
                    &["30 FPS", "60 FPS", "120 FPS", "144 FPS"],
                )
                .width(CONTROL_W),
            )
            .changed()
        {
            cfg.target_fps = match fps_idx {
                0 => 30,
                2 => 120,
                3 => 144,
                _ => 60,
            };
            changed = true;
        }
    });

    let fec_id = format!("{id_prefix}_fec");
    let mut fec_idx = (cfg.fec_parity as usize).min(2);
    Field::new().horizontal().label(s.fec_label).show(ui, |ui| {
        if ui
            .add(
                Select::new(
                    &fec_id,
                    &mut fec_idx,
                    &[s.fec_lan, s.fec_balanced, s.fec_wifi],
                )
                .width(CONTROL_W),
            )
            .changed()
        {
            cfg.fec_parity = fec_idx as u8;
            changed = true;
        }
    });

    let mut bitrate_f = cfg.target_bitrate_mbps as f32;
    Field::new()
        .horizontal()
        .label(s.bitrate_label)
        .show(ui, |ui| {
            if ui
                .add(
                    Slider::new(&mut bitrate_f, 5.0..=100.0)
                        .step(1.0)
                        .label(s.bitrate_label),
                )
                .changed()
            {
                cfg.target_bitrate_mbps = bitrate_f.round() as u32;
                changed = true;
            }
            ui.add(
                Badge::new(format!("{} Mbps", cfg.target_bitrate_mbps))
                    .variant(BadgeVariant::Secondary),
            );
        });

    Field::new()
        .horizontal()
        .label(s.audio_label)
        .description(s.audio_desc)
        .show(ui, |ui| {
            if ui.add(Switch::new(&mut cfg.audio_enabled)).changed() {
                changed = true;
            }
        });

    Field::new()
        .horizontal()
        .label(s.vsync_label)
        .description(s.vsync_desc)
        .show(ui, |ui| {
            if ui.add(Switch::new(&mut cfg.vsync)).changed() {
                changed = true;
            }
        });

    Field::new()
        .horizontal()
        .label(s.auto_reconnect_label)
        .description(s.auto_reconnect_desc)
        .show(ui, |ui| {
            if ui.add(Switch::new(&mut cfg.auto_reconnect)).changed() {
                changed = true;
            }
        });

    changed
}

pub struct RemoteWindowUiState {
    /// Always starts `true` on every new remote window so the toolbar is never lost.
    pub hud_pinned: bool,
    pub hud_hover_open: bool,
    pub hud_hide_deadline: Option<Instant>,
    pub hud_pinned_height_pts: f32,
    pub mouse_locked: bool,
    pub fullscreen: bool,
    pub vsync: bool,
    pub stream_settings: ServerStreamSettings,
    pub has_custom_stream_settings: bool,
    pub stream_dialog_open: bool,
    pub stream_dialog_draft: ServerStreamSettings,
    pub retry_password: String,
    pub show_retry_password: bool,
    pub toast_hovered: bool,
    pub toast_last_tick: Option<Instant>,
}

impl RemoteWindowUiState {
    pub fn new(
        stream_settings: ServerStreamSettings,
        has_custom_stream_settings: bool,
        initial_password: String,
    ) -> Self {
        Self {
            hud_pinned: true,
            hud_hover_open: false,
            hud_hide_deadline: None,
            hud_pinned_height_pts: 0.0,
            mouse_locked: false,
            fullscreen: false,
            vsync: stream_settings.vsync,
            stream_settings,
            has_custom_stream_settings,
            stream_dialog_open: false,
            stream_dialog_draft: stream_settings,
            retry_password: initial_password,
            show_retry_password: false,
            toast_hovered: false,
            toast_last_tick: None,
        }
    }
}

#[derive(Default)]
pub struct RemoteFrameActions {
    pub toggle_mouse_lock: Option<bool>,
    pub toggle_fullscreen: Option<bool>,
    pub close_window: bool,
    pub vsync_changed: Option<bool>,
    pub save_stream_settings: Option<ServerStreamSettings>,
    pub reset_stream_settings: bool,
    pub retry_password_submitted: Option<String>,
}

pub fn draw_remote_window_ui(
    ui: &mut egui::Ui,
    remote_ui: &mut RemoteWindowUiState,
    session: &RemoteSessionHandle,
    base_req: &ConnectRequest,
    lang: Language,
) -> RemoteFrameActions {
    let mut actions = RemoteFrameActions::default();
    let s = tr(lang);
    let t = Theme::current(ui.ctx());
    let p = t.palette();

    let conn_state = session.state.read().clone();
    let server_name = session.display_name.read().clone();
    let metrics = session.metrics.read().clone();
    let viewport_w = ui.max_rect().width();

    // Top HUD toolbar (Docked when pinned, or Auto-hide pull-down handle + hover drawer when unpinned).
    if remote_ui.hud_pinned {
        let hud_resp = egui::Panel::top("zc_remote_hud")
            .frame(
                egui::Frame::NONE
                    .fill(p.card)
                    .inner_margin(Margin::symmetric(HUD_MARGIN_X, HUD_MARGIN_Y)),
            )
            .show(ui, |ui| {
                draw_remote_toolbar_contents(
                    ui,
                    remote_ui,
                    session,
                    &server_name,
                    &metrics,
                    true,
                    s,
                    &mut actions,
                );
            });
        let hud_rect = hud_resp.response.rect;
        remote_ui.hud_pinned_height_pts = hud_rect.height();
        ui.ctx().layer_painter(hud_resp.response.layer_id).hline(
            hud_rect.x_range(),
            hud_rect.bottom(),
            Stroke::new(t.metrics.border, p.border),
        );
    } else {
        remote_ui.hud_pinned_height_pts = 0.0;
        let now = Instant::now();
        let pointer_pos = ui.ctx().input(|i| i.pointer.hover_pos());
        let in_top_hotzone = pointer_pos.is_some_and(|pos| pos.y <= HUD_EDGE_HOTZONE_Y);

        if in_top_hotzone {
            if !remote_ui.hud_hover_open {
                remote_ui.hud_hover_open = true;
                ui.ctx().request_repaint();
            }
            remote_ui.hud_hide_deadline = None;
        }

        if remote_ui.hud_hover_open {
            let area_resp = egui::Area::new(egui::Id::unique(("zc_remote_hud_float", session.id)))
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::CENTER_TOP, [0.0, HUD_FLOATING_TOP_OFFSET])
                .show(ui.ctx(), |ui| {
                    let float_w = (viewport_w - 2.0 * HUD_FLOATING_INSET_X).max(HUD_MIN_WIDTH);
                    ui.set_width(float_w);
                    Card::new().size(CardSize::Sm).show(ui, |ui| {
                        card_content(ui, |ui| {
                            draw_remote_toolbar_contents(
                                ui,
                                remote_ui,
                                session,
                                &server_name,
                                &metrics,
                                false,
                                s,
                                &mut actions,
                            );
                        });
                    });
                });

            let hover_rect = area_resp.response.rect.expand(CARD_GAP);
            let inside_drawer = pointer_pos.is_some_and(|pos| hover_rect.contains(pos));
            if inside_drawer || in_top_hotzone {
                remote_ui.hud_hide_deadline = None;
            } else if let Some(deadline) = remote_ui.hud_hide_deadline {
                if now >= deadline {
                    remote_ui.hud_hover_open = false;
                    remote_ui.hud_hide_deadline = None;
                } else {
                    ui.ctx()
                        .request_repaint_after(deadline.saturating_duration_since(now));
                }
            } else {
                remote_ui.hud_hide_deadline = Some(now + HUD_AUTO_HIDE_DELAY);
                ui.ctx().request_repaint_after(HUD_AUTO_HIDE_DELAY);
            }
        } else {
            // Sleek centered top-edge pull-down handle pill so the user can always bring back the HUD.
            let handle_resp =
                egui::Area::new(egui::Id::unique(("zc_remote_hud_handle", session.id)))
                    .order(egui::Order::Foreground)
                    .anchor(egui::Align2::CENTER_TOP, [0.0, 0.0])
                    .show(ui.ctx(), |ui| {
                        let btn = ui.add(
                            Button::new(format!("{} • {}", s.hud_controls, server_name))
                                .icon(lucide::CHEVRON_DOWN)
                                .variant(ButtonVariant::Secondary)
                                .size(ButtonSize::Xs),
                        );
                        tooltip(btn.clone(), "Ctrl + Alt + H");
                        if btn.hovered() || btn.clicked() {
                            remote_ui.hud_hover_open = true;
                            remote_ui.hud_hide_deadline = None;
                        }
                    });
            let _ = handle_resp;
        }
    }

    // Center overlays for Connecting / Waiting for first frame / Reconnecting / Error.
    match &conn_state {
        ConnectionState::Connecting => {
            draw_status_spinner_overlay(
                ui.ctx(),
                session.id,
                "connecting",
                s.connecting_title,
                &format!("{} ({})", server_name, session.addr),
                s.connecting_desc,
                s.cancel_btn,
                &mut actions,
            );
        }
        ConnectionState::Connected { .. } if metrics.width == 0 => {
            let base_desc = metrics
                .last_video_error
                .as_deref()
                .unwrap_or(s.waiting_video_desc);
            let detail_text = format!(
                "{base_desc}\nUDP: {} pkt • Frames: {} • Dec: {} • Loss: {}",
                metrics.video_packets_rx,
                metrics.reassembled_frames,
                metrics.video_frames_rx,
                metrics.loss_evictions,
            );
            draw_status_spinner_overlay(
                ui.ctx(),
                session.id,
                "waiting_video",
                s.waiting_video_title,
                &format!("{} ({})", server_name, session.addr),
                &detail_text,
                s.hud_disconnect,
                &mut actions,
            );
        }
        ConnectionState::Reconnecting {
            server_name: rc_server,
            attempt,
            last_error,
        } => {
            let sub = format!("{rc_server} • {} #{attempt}", s.reconnecting_attempt);
            draw_status_spinner_overlay(
                ui.ctx(),
                session.id,
                "reconnecting",
                s.reconnecting_title,
                &sub,
                last_error,
                s.cancel_btn,
                &mut actions,
            );
        }
        ConnectionState::Error(err_msg) => {
            let mut do_retry = false;
            egui::Area::new(egui::Id::unique(("zc_remote_err", session.id)))
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .show(ui.ctx(), |ui| {
                    ui.set_width(OVERLAY_CARD_W);
                    Card::new()
                        .footer(|ui| {
                            layout::space_between(
                                ui,
                                |ui| {
                                    if ui
                                        .add(
                                            Button::new(s.close_window_btn)
                                                .variant(ButtonVariant::Outline),
                                        )
                                        .clicked()
                                    {
                                        actions.close_window = true;
                                    }
                                },
                                |ui| {
                                    if ui
                                        .add(Button::new(s.retry_btn).icon(lucide::REFRESH_CW))
                                        .clicked()
                                    {
                                        do_retry = true;
                                    }
                                },
                            );
                        })
                        .show(ui, |ui| {
                            card_content(ui, |ui| {
                                layout::vstack(ui, CARD_GAP, |ui| {
                                    ui.add(
                                        Alert::new()
                                            .variant(AlertVariant::Destructive)
                                            .icon(lucide::CIRCLE_ALERT)
                                            .title(s.err_title)
                                            .description(err_msg),
                                    );
                                    Field::new().label(s.password_label).show(ui, |ui| {
                                        layout::row(ui, ITEM_GAP, |ui| {
                                            ui.add(
                                                Input::new(&mut remote_ui.retry_password)
                                                    .password(!remote_ui.show_retry_password)
                                                    .max_width(PW_INPUT_W),
                                            );
                                            let eye_icon = if remote_ui.show_retry_password {
                                                lucide::EYE_OFF
                                            } else {
                                                lucide::EYE
                                            };
                                            if ui
                                                .add(
                                                    Button::new(s.show_pw_tooltip)
                                                        .icon(eye_icon)
                                                        .variant(ButtonVariant::Outline)
                                                        .size(ButtonSize::Icon),
                                                )
                                                .clicked()
                                            {
                                                remote_ui.show_retry_password =
                                                    !remote_ui.show_retry_password;
                                            }
                                        });
                                    });
                                });
                            });
                        });
                });
            if do_retry {
                let mut retry_req = base_req.clone();
                retry_req.password = remote_ui.retry_password.clone();
                actions.retry_password_submitted = Some(remote_ui.retry_password.clone());
                session.reconnect(retry_req);
            }
        }
        _ => {}
    }

    if remote_ui.stream_dialog_open {
        let mut open = remote_ui.stream_dialog_open;
        let mut save_clicked = false;
        let mut reset_clicked = false;
        let mut cancel_clicked = false;

        Dialog::new("zc_remote_stream_dialog", s.server_stream_dialog_title)
            .description(s.server_stream_dialog_desc)
            .width(STREAM_DIALOG_W)
            .show(ui.ctx(), &mut open, |ui| {
                layout::vstack(ui, CARD_GAP, |ui| {
                    Item::new()
                        .id_salt(("zc_remote_stream_target", session.id))
                        .variant(ItemVariant::Muted)
                        .size(ItemSize::Sm)
                        .icon(lucide::MONITOR)
                        .title(&server_name)
                        .description(session.addr.to_string())
                        .show(ui, |ui| {
                            if remote_ui.has_custom_stream_settings {
                                ui.add(
                                    Badge::new(s.server_stream_mode_custom_badge)
                                        .variant(BADGE_TELEMETRY),
                                );
                            } else {
                                ui.add(
                                    Badge::new(s.server_stream_mode_default_badge)
                                        .variant(BadgeVariant::Outline),
                                );
                            }
                        });

                    FieldGroup::new().show(ui, |ui| {
                        draw_stream_settings_fields(
                            ui,
                            "zc_hud_dlg",
                            &mut remote_ui.stream_dialog_draft,
                            s,
                        );
                    });
                });

                dialog::footer(ui, |ui| {
                    layout::space_between(
                        ui,
                        |ui| {
                            if ui
                                .add(
                                    Button::new(s.reset_to_default_btn)
                                        .icon(lucide::REFRESH_CW)
                                        .variant(ButtonVariant::Outline),
                                )
                                .clicked()
                            {
                                reset_clicked = true;
                            }
                        },
                        |ui| {
                            layout::row(ui, ITEM_GAP, |ui| {
                                if ui
                                    .add(Button::new(s.cancel_btn).variant(ButtonVariant::Outline))
                                    .clicked()
                                {
                                    cancel_clicked = true;
                                }
                                if ui
                                    .add(Button::new(s.save_settings_btn).icon(lucide::CHECK))
                                    .clicked()
                                {
                                    save_clicked = true;
                                }
                            });
                        },
                    );
                });
            });

        if cancel_clicked {
            remote_ui.stream_dialog_open = false;
        } else if reset_clicked {
            actions.reset_stream_settings = true;
            remote_ui.stream_dialog_open = false;
        } else if save_clicked {
            actions.save_stream_settings = Some(remote_ui.stream_dialog_draft);
            remote_ui.stream_dialog_open = false;
        } else {
            remote_ui.stream_dialog_open = open;
        }
    }

    // Floating transfer toast when files are dropped onto this remote viewport.
    let now = Instant::now();
    let elapsed = remote_ui
        .toast_last_tick
        .map(|prev| now.saturating_duration_since(prev))
        .unwrap_or(Duration::ZERO);
    remote_ui.toast_last_tick = Some(now);

    let mut min_repaint: Option<Duration> = None;
    let active_tx: Vec<_> = {
        let mut guard = session.transfers.write();
        for tx in guard.iter_mut() {
            if tx.dismissed {
                continue;
            }
            if tx.done || tx.error.is_some() {
                let remaining = tx.auto_dismiss_remaining.get_or_insert_with(|| {
                    if tx.error.is_some() {
                        TransferStatus::ERROR_AUTO_DISMISS
                    } else {
                        TransferStatus::DONE_AUTO_DISMISS
                    }
                });
                if !remote_ui.toast_hovered {
                    *remaining = remaining.saturating_sub(elapsed);
                    if remaining.is_zero() {
                        tx.dismissed = true;
                        continue;
                    }
                    min_repaint = Some(min_repaint.map_or(*remaining, |m| m.min(*remaining)));
                }
            }
        }
        guard.iter().filter(|t| !t.dismissed).cloned().collect()
    };

    if !active_tx.is_empty() {
        let mut dismiss_all = false;
        let mut dismiss_ids: Vec<String> = Vec::new();
        let area_resp = egui::Area::new(egui::Id::unique(("zc_remote_transfers", session.id)))
            .anchor(egui::Align2::RIGHT_BOTTOM, [-TOAST_OFFSET, -TOAST_OFFSET])
            .show(ui.ctx(), |ui| {
                ui.set_width(TOAST_WIDTH);
                Card::new().show(ui, |ui| {
                    card_content(ui, |ui| {
                        layout::vstack(ui, ITEM_GAP, |ui| {
                            layout::space_between(
                                ui,
                                |ui| {
                                    card_title(ui, s.hud_transfers_title);
                                },
                                |ui| {
                                    let close_btn = ui.add(
                                        Button::new(s.dismiss_tooltip)
                                            .icon(lucide::X)
                                            .variant(ButtonVariant::Ghost)
                                            .size(ButtonSize::IconXs),
                                    );
                                    tooltip(close_btn.clone(), s.dismiss_tooltip);
                                    if close_btn.clicked() {
                                        dismiss_all = true;
                                    }
                                },
                            );
                            for tx in &active_tx {
                                let frac = if tx.total_bytes > 0 {
                                    (tx.transferred_bytes as f32 / tx.total_bytes as f32)
                                        .clamp(0.0, 1.0)
                                } else {
                                    1.0
                                };
                                layout::vstack(ui, COMPACT_GAP, |ui| {
                                    layout::space_between(
                                        ui,
                                        |ui| {
                                            label(ui, &tx.file_name);
                                        },
                                        |ui| {
                                            if tx.error.is_some() {
                                                let item_x = ui.add(
                                                    Button::new(s.dismiss_tooltip)
                                                        .icon(lucide::X)
                                                        .variant(ButtonVariant::Ghost)
                                                        .size(ButtonSize::IconXs),
                                                );
                                                tooltip(item_x.clone(), s.dismiss_tooltip);
                                                if item_x.clicked() {
                                                    dismiss_ids.push(tx.transfer_id.clone());
                                                }
                                            } else if tx.done {
                                                ui.add(
                                                    Badge::new(s.transfer_done)
                                                        .variant(BADGE_SUCCESS),
                                                );
                                            }
                                        },
                                    );
                                    if let Some(err) = &tx.error {
                                        muted_or_destructive_text(ui, err, true);
                                    } else if !tx.done {
                                        ui.add(Progress::new(frac));
                                    }
                                });
                            }
                        });
                    });
                });
            });

        let pointer_pos = ui.ctx().input(|i| i.pointer.hover_pos());
        remote_ui.toast_hovered =
            pointer_pos.is_some_and(|pos| area_resp.response.rect.expand(4.0).contains(pos));

        if dismiss_all {
            let mut guard = session.transfers.write();
            for tx in guard.iter_mut() {
                tx.dismissed = true;
            }
            remote_ui.toast_hovered = false;
            ui.ctx().request_repaint();
        } else if !dismiss_ids.is_empty() {
            let mut guard = session.transfers.write();
            for tx in guard.iter_mut() {
                if dismiss_ids.contains(&tx.transfer_id) {
                    tx.dismissed = true;
                }
            }
            ui.ctx().request_repaint();
        } else if let Some(wait) = min_repaint {
            ui.ctx()
                .request_repaint_after(wait.min(Duration::from_millis(250)));
        }
    } else {
        remote_ui.toast_hovered = false;
    }

    actions
}

#[allow(clippy::too_many_arguments)]
fn draw_remote_toolbar_contents(
    ui: &mut egui::Ui,
    remote_ui: &mut RemoteWindowUiState,
    session: &RemoteSessionHandle,
    server_name: &str,
    metrics: &crate::session::SessionMetrics,
    is_pinned: bool,
    s: &crate::i18n::Strings,
    actions: &mut RemoteFrameActions,
) {
    let wrap_threshold = if metrics.monitors.len() > 1 {
        HUD_SINGLE_ROW_MULTI_MON_MIN_W
    } else {
        HUD_SINGLE_ROW_MIN_W
    };
    if ui.available_width() >= wrap_threshold {
        layout::space_between(
            ui,
            |ui| draw_hud_left_info(ui, session, server_name, metrics, s),
            |ui| draw_hud_right_controls(ui, remote_ui, is_pinned, s, actions),
        );
    } else {
        layout::vstack(ui, COMPACT_GAP, |ui| {
            layout::wrap_row(ui, ITEM_GAP, |ui| {
                draw_hud_left_info(ui, session, server_name, metrics, s);
            });
            layout::wrap_row(ui, ITEM_GAP, |ui| {
                draw_hud_right_controls(ui, remote_ui, is_pinned, s, actions);
            });
        });
    }
}

fn draw_hud_left_info(
    ui: &mut egui::Ui,
    session: &RemoteSessionHandle,
    server_name: &str,
    metrics: &crate::session::SessionMetrics,
    s: &crate::i18n::Strings,
) {
    layout::row(ui, ITEM_GAP, |ui| {
        brand::draw_logo_mark(ui, 18.0);
        card_title(ui, server_name);
        ui.add(
            Badge::new(format!(
                "{}x{} • {:.1} FPS",
                metrics.width, metrics.height, metrics.fps
            ))
            .variant(BadgeVariant::Secondary),
        );
        ui.add(
            Badge::new(format!(
                "RTT {:.1} ms • Dec {:.1} ms",
                metrics.rtt_ms, metrics.decode_ms
            ))
            .variant(BADGE_TELEMETRY),
        );

        if metrics.monitors.len() > 1 {
            ui.add(Separator::new().vertical());
            for mon in &metrics.monitors {
                let selected = mon.index == metrics.active_monitor;
                let variant = if selected {
                    ButtonVariant::Secondary
                } else {
                    ButtonVariant::Ghost
                };
                if ui
                    .add(
                        Button::new(format!("{} {}", s.monitor_prefix, mon.index + 1))
                            .variant(variant)
                            .size(ButtonSize::Sm),
                    )
                    .clicked()
                {
                    session.switch_monitor(mon.index);
                }
            }
        }
    });
}

fn draw_hud_right_controls(
    ui: &mut egui::Ui,
    remote_ui: &mut RemoteWindowUiState,
    is_pinned: bool,
    s: &crate::i18n::Strings,
    actions: &mut RemoteFrameActions,
) {
    layout::row(ui, ITEM_GAP, |ui| {
        let fs_icon = if remote_ui.fullscreen {
            lucide::MINIMIZE
        } else {
            lucide::MAXIMIZE
        };
        let fs_tip = if remote_ui.fullscreen {
            s.hud_exit_fullscreen
        } else {
            s.hud_fullscreen
        };
        let fs_resp = ui.add(
            Button::new(fs_tip)
                .icon(fs_icon)
                .variant(ButtonVariant::Outline)
                .size(ButtonSize::IconSm),
        );
        tooltip(fs_resp.clone(), &format!("{fs_tip} (F11)"));
        if fs_resp.clicked() {
            actions.toggle_fullscreen = Some(!remote_ui.fullscreen);
        }

        let lock_lbl = if remote_ui.mouse_locked {
            s.hud_unlock_mouse
        } else {
            s.hud_lock_mouse
        };
        let lock_icon = if remote_ui.mouse_locked {
            lucide::UNLOCK
        } else {
            lucide::LOCK
        };
        let lock_resp = ui.add(
            Button::new(lock_lbl)
                .icon(lock_icon)
                .variant(ButtonVariant::Outline)
                .size(ButtonSize::Sm),
        );
        tooltip(lock_resp.clone(), "Ctrl + Alt + Shift");
        if lock_resp.clicked() {
            actions.toggle_mouse_lock = Some(!remote_ui.mouse_locked);
        }

        let vsync_lbl = label(ui, s.hud_vsync);
        let vsync_sw = ui
            .add(Switch::new(&mut remote_ui.vsync).size(SwitchSize::Sm))
            .labelled_by(vsync_lbl.id);
        if vsync_sw.changed() {
            actions.vsync_changed = Some(remote_ui.vsync);
        }

        let gear_variant = if remote_ui.has_custom_stream_settings {
            ButtonVariant::Secondary
        } else {
            ButtonVariant::Outline
        };
        let gear_resp = ui.add(
            Button::new(s.server_stream_settings_tooltip)
                .icon(lucide::SETTINGS)
                .variant(gear_variant)
                .size(ButtonSize::IconSm),
        );
        tooltip(gear_resp.clone(), s.server_stream_settings_tooltip);
        if gear_resp.clicked() {
            remote_ui.stream_dialog_draft = remote_ui.stream_settings;
            remote_ui.stream_dialog_open = true;
            if remote_ui.mouse_locked {
                actions.toggle_mouse_lock = Some(false);
            }
        }

        let (pin_lbl, pin_icon, pin_tip) = if is_pinned {
            (s.hud_autohide, lucide::PIN_OFF, "Ctrl + Alt + H")
        } else {
            (s.hud_pin, lucide::PIN, "Ctrl + Alt + H")
        };
        let pin_resp = ui.add(
            Button::new(pin_lbl)
                .icon(pin_icon)
                .variant(ButtonVariant::Ghost)
                .size(ButtonSize::Sm),
        );
        tooltip(pin_resp.clone(), pin_tip);
        if pin_resp.clicked() {
            remote_ui.hud_pinned = !is_pinned;
            remote_ui.hud_hover_open = false;
            remote_ui.hud_hide_deadline = None;
        }

        if ui
            .add(
                Button::new(s.hud_disconnect)
                    .variant(ButtonVariant::Destructive)
                    .size(ButtonSize::Sm),
            )
            .clicked()
        {
            actions.toggle_mouse_lock = Some(false);
            actions.close_window = true;
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_status_spinner_overlay(
    ctx: &egui::Context,
    session_id: SessionId,
    salt: &str,
    title: &str,
    subtitle: &str,
    detail: &str,
    cancel_label: &str,
    actions: &mut RemoteFrameActions,
) {
    egui::Area::new(egui::Id::unique(("zc_remote_overlay", session_id, salt)))
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(OVERLAY_CARD_W);
            Card::new()
                .footer(|ui| {
                    layout::space_between(
                        ui,
                        |_| {},
                        |ui| {
                            if ui
                                .add(Button::new(cancel_label).variant(ButtonVariant::Outline))
                                .clicked()
                            {
                                actions.close_window = true;
                            }
                        },
                    );
                })
                .show(ui, |ui| {
                    card_content(ui, |ui| {
                        layout::vstack(ui, CARD_GAP, |ui| {
                            layout::row(ui, CARD_GAP, |ui| {
                                ui.add(Spinner::new().size(SPINNER_LG_PX));
                                layout::vstack(ui, COMPACT_GAP, |ui| {
                                    card_title(ui, title);
                                    card_description(ui, subtitle);
                                });
                            });
                            if !detail.is_empty() {
                                muted_or_destructive_text(ui, detail, false);
                            }
                        });
                    });
                });
        });
}

fn wrappable_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 16);
    for ch in path.chars() {
        out.push(ch);
        if ch == '\\' || ch == '/' {
            out.push('\u{200B}');
        }
    }
    out
}

fn responsive_card_header(
    ui: &mut egui::Ui,
    title: &str,
    description: &str,
    inline_min_w: f32,
    action: impl FnOnce(&mut egui::Ui),
) {
    card_content(ui, |ui| {
        if layout::container_at_least(ui, inline_min_w) {
            layout::space_between(
                ui,
                |ui| {
                    layout::vstack(ui, COMPACT_GAP, |ui| {
                        card_title(ui, title);
                        if !description.is_empty() {
                            card_description(ui, description);
                        }
                    });
                },
                |ui| {
                    layout::row(ui, ITEM_GAP, action);
                },
            );
        } else {
            layout::vstack(ui, ITEM_GAP, |ui| {
                layout::vstack(ui, COMPACT_GAP, |ui| {
                    card_title(ui, title);
                    if !description.is_empty() {
                        card_description(ui, description);
                    }
                });
                layout::wrap_row(ui, ITEM_GAP, action);
            });
        }
    });
}

fn card_header_opt(ui: &mut egui::Ui, title: &str, description: &str) {
    if description.is_empty() {
        card_content(ui, |ui| {
            card_title(ui, title);
        });
    } else {
        card_header(ui, title, description);
    }
}

fn card_header_with_action_opt(
    ui: &mut egui::Ui,
    title: &str,
    description: &str,
    action: impl FnOnce(&mut egui::Ui),
) {
    if description.is_empty() {
        card_content(ui, |ui| {
            layout::space_between(
                ui,
                |ui| {
                    card_title(ui, title);
                },
                |ui| {
                    layout::row(ui, ITEM_GAP, action);
                },
            );
        });
    } else {
        card_header_with_action(ui, title, description, action);
    }
}

fn page_header(ui: &mut egui::Ui, title: &str, desc: &str) {
    let title_recipe = Recipe {
        text_size: Prop::fixed(TextSize::Lg),
        weight: Prop::fixed(Weight::Semibold),
        ..Recipe::default()
    };
    layout::vstack(ui, COMPACT_GAP, |ui| {
        TextLook::resolve(ui, &[&title_recipe], State::NONE)
            .heading(true)
            .label(ui, title, TextWrapMode::Wrap);
        if !desc.is_empty() {
            muted_or_destructive_text(ui, desc, false);
        }
    });
}

fn copyable_path_block(
    ui: &mut egui::Ui,
    path: &str,
    copied: bool,
    copy_tooltip: &str,
    copy_label: &str,
    copied_label: &str,
) -> bool {
    let mut clicked = false;
    let wrapped = wrappable_path(path);
    layout::space_between(
        ui,
        |ui| {
            layout::vstack(ui, 0.0, |ui| {
                ui.add(egui::Label::new(egui::RichText::new(wrapped).code()).wrap());
            });
        },
        |ui| {
            let btn = if copied {
                Button::new(copied_label)
                    .icon(lucide::CHECK)
                    .variant(ButtonVariant::Outline)
                    .size(ButtonSize::Sm)
            } else {
                Button::new(copy_label)
                    .icon(lucide::COPY)
                    .variant(ButtonVariant::Outline)
                    .size(ButtonSize::Sm)
            };
            let resp = ui.add(btn);
            tooltip(resp.clone(), copy_tooltip);
            if resp.clicked() {
                clicked = true;
            }
        },
    );
    clicked
}

fn shortcut_row(ui: &mut egui::Ui, action_desc: &str, keys: &[&str]) {
    layout::space_between(
        ui,
        |ui| {
            label(ui, action_desc);
        },
        |ui| {
            KbdGroup::new().show(ui, |ui| {
                for (i, key) in keys.iter().enumerate() {
                    if i > 0 {
                        TextLook::resolve(ui, &[], State::NONE)
                            .label(ui, "+", TextWrapMode::Extend);
                    }
                    kbd(ui, *key);
                }
            });
        },
    );
}

fn muted_or_destructive_text(ui: &mut egui::Ui, text: &str, destructive: bool) {
    let role = if destructive {
        Role::Destructive
    } else {
        Role::MutedForeground
    };
    let recipe = Recipe {
        text_size: Prop::fixed(TextSize::Sm),
        text: Prop::fixed(Paint::Role(role, 1.0)),
        ..Recipe::default()
    };
    TextLook::resolve(ui, &[&recipe], State::NONE).label(ui, text, TextWrapMode::Wrap);
}

/// Converts a `winit::keyboard::PhysicalKey` into a Windows hardware scancode + extended E0 flag.
pub fn physical_key_to_scancode(key: PhysicalKey) -> Option<(u16, bool)> {
    let PhysicalKey::Code(code) = key else {
        return None;
    };
    let res = match code {
        KeyCode::Escape => (0x01, false),
        KeyCode::Digit1 => (0x02, false),
        KeyCode::Digit2 => (0x03, false),
        KeyCode::Digit3 => (0x04, false),
        KeyCode::Digit4 => (0x05, false),
        KeyCode::Digit5 => (0x06, false),
        KeyCode::Digit6 => (0x07, false),
        KeyCode::Digit7 => (0x08, false),
        KeyCode::Digit8 => (0x09, false),
        KeyCode::Digit9 => (0x0A, false),
        KeyCode::Digit0 => (0x0B, false),
        KeyCode::Minus => (0x0C, false),
        KeyCode::Equal => (0x0D, false),
        KeyCode::Backspace => (0x0E, false),
        KeyCode::Tab => (0x0F, false),
        KeyCode::KeyQ => (0x10, false),
        KeyCode::KeyW => (0x11, false),
        KeyCode::KeyE => (0x12, false),
        KeyCode::KeyR => (0x13, false),
        KeyCode::KeyT => (0x14, false),
        KeyCode::KeyY => (0x15, false),
        KeyCode::KeyU => (0x16, false),
        KeyCode::KeyI => (0x17, false),
        KeyCode::KeyO => (0x18, false),
        KeyCode::KeyP => (0x19, false),
        KeyCode::BracketLeft => (0x1A, false),
        KeyCode::BracketRight => (0x1B, false),
        KeyCode::Enter => (0x1C, false),
        KeyCode::ControlLeft => (0x1D, false),
        KeyCode::KeyA => (0x1E, false),
        KeyCode::KeyS => (0x1F, false),
        KeyCode::KeyD => (0x20, false),
        KeyCode::KeyF => (0x21, false),
        KeyCode::KeyG => (0x22, false),
        KeyCode::KeyH => (0x23, false),
        KeyCode::KeyJ => (0x24, false),
        KeyCode::KeyK => (0x25, false),
        KeyCode::KeyL => (0x26, false),
        KeyCode::Semicolon => (0x27, false),
        KeyCode::Quote => (0x28, false),
        KeyCode::Backquote => (0x29, false),
        KeyCode::ShiftLeft => (0x2A, false),
        KeyCode::Backslash => (0x2B, false),
        KeyCode::KeyZ => (0x2C, false),
        KeyCode::KeyX => (0x2D, false),
        KeyCode::KeyC => (0x2E, false),
        KeyCode::KeyV => (0x2F, false),
        KeyCode::KeyB => (0x30, false),
        KeyCode::KeyN => (0x31, false),
        KeyCode::KeyM => (0x32, false),
        KeyCode::Comma => (0x33, false),
        KeyCode::Period => (0x34, false),
        KeyCode::Slash => (0x35, false),
        KeyCode::ShiftRight => (0x36, false),
        KeyCode::NumpadMultiply => (0x37, false),
        KeyCode::AltLeft => (0x38, false),
        KeyCode::Space => (0x39, false),
        KeyCode::CapsLock => (0x3A, false),
        KeyCode::F1 => (0x3B, false),
        KeyCode::F2 => (0x3C, false),
        KeyCode::F3 => (0x3D, false),
        KeyCode::F4 => (0x3E, false),
        KeyCode::F5 => (0x3F, false),
        KeyCode::F6 => (0x40, false),
        KeyCode::F7 => (0x41, false),
        KeyCode::F8 => (0x42, false),
        KeyCode::F9 => (0x43, false),
        KeyCode::F10 => (0x44, false),
        KeyCode::F11 => (0x57, false),
        KeyCode::F12 => (0x58, false),
        KeyCode::NumpadEnter => (0x1C, true),
        KeyCode::ControlRight => (0x1D, true),
        KeyCode::NumpadDivide => (0x35, true),
        KeyCode::AltRight => (0x38, true),
        KeyCode::Home => (0x47, true),
        KeyCode::ArrowUp => (0x48, true),
        KeyCode::PageUp => (0x49, true),
        KeyCode::ArrowLeft => (0x4B, true),
        KeyCode::ArrowRight => (0x4D, true),
        KeyCode::End => (0x4F, true),
        KeyCode::ArrowDown => (0x50, true),
        KeyCode::PageDown => (0x51, true),
        KeyCode::Insert => (0x52, true),
        KeyCode::Delete => (0x53, true),
        KeyCode::SuperLeft => (0x5B, true),
        KeyCode::SuperRight => (0x5C, true),
        _ => return None,
    };
    Some(res)
}

pub fn winit_button_to_index(btn: winit::event::MouseButton) -> Option<u8> {
    match btn {
        winit::event::MouseButton::Left => Some(0),
        winit::event::MouseButton::Right => Some(1),
        winit::event::MouseButton::Middle => Some(2),
        winit::event::MouseButton::Back => Some(3),
        winit::event::MouseButton::Forward => Some(4),
        winit::event::MouseButton::Other(_) => None,
    }
}

pub fn make_abs_mouse_event(
    pos_x: f64,
    pos_y: f64,
    video_rect_px: [f32; 4],
) -> Option<InputEventPayload> {
    let [rx, ry, rw, rh] = video_rect_px;
    if rw <= 1.0 || rh <= 1.0 {
        return None;
    }
    let nx = ((pos_x as f32 - rx) / rw).clamp(0.0, 1.0);
    let ny = ((pos_y as f32 - ry) / rh).clamp(0.0, 1.0);
    Some(InputEventPayload::MouseMoveAbs {
        x_norm: (nx * 65535.0).round() as u16,
        y_norm: (ny * 65535.0).round() as u16,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use zerocast_net::DiscoveredServer;
    use zerocast_protocol::{
        DaemonTransferSummary, MonitorInfo, SyncFolderSummary, SyncPeerConfig, SyncPeerState,
    };

    use crate::session::DaemonStatusInfo;
    use crate::settings::SavedServer;
    use crate::theme::setup_theme;

    fn run_passes(
        ctx: &egui::Context,
        size: egui::Vec2,
        state: &mut AppUiState,
        bridge: &SessionBridge,
        passes: usize,
    ) -> Vec<egui::epaint::ClippedShape> {
        let mut last_shapes = Vec::new();
        for _ in 0..passes {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                let _ = state.draw(ui, bridge);
            });
            out.textures_delta.clear();
            last_shapes = out.shapes;
        }
        last_shapes
    }

    fn run_remote_passes(
        ctx: &egui::Context,
        size: egui::Vec2,
        remote_ui: &mut RemoteWindowUiState,
        session: &RemoteSessionHandle,
        base_req: &ConnectRequest,
        lang: Language,
        passes: usize,
    ) -> Vec<egui::epaint::ClippedShape> {
        let mut last_shapes = Vec::new();
        for _ in 0..passes {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                let _ = draw_remote_window_ui(ui, remote_ui, session, base_req, lang);
            });
            out.textures_delta.clear();
            last_shapes = out.shapes;
        }
        last_shapes
    }

    fn make_test_state(lang: Language, mode: ThemeMode) -> AppUiState {
        let mut state = AppUiState::default();
        state.settings.language = lang;
        state.settings.theme_mode = mode;
        state.lan_ip_cached = "192.168.1.50".to_string();
        state.config_dir_cached = r"C:\Users\Test\AppData\Roaming\ZeroCast".to_string();
        state
    }

    #[test]
    fn parse_server_addr_accepts_bare_ip_and_port() {
        assert_eq!(
            parse_server_addr("192.168.9.171").unwrap(),
            "192.168.9.171:27800".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            parse_server_addr("192.168.9.171:27900").unwrap(),
            "192.168.9.171:27900".parse::<SocketAddr>().unwrap()
        );
        assert!(parse_server_addr("").is_err());
    }

    #[test]
    fn all_tabs_render_without_panics_across_themes_and_languages() {
        let tabs = [
            DashboardTab::RemoteDesktop,
            DashboardTab::ServerMode,
            DashboardTab::FilesAndSync,
            DashboardTab::ObsPlugin,
            DashboardTab::Settings,
        ];

        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            for lang in [Language::Vi, Language::En] {
                let ctx = egui::Context::default();
                setup_theme(&ctx, mode);
                let bridge = SessionBridge::new_for_test();
                *bridge.discovered.write() = vec![DiscoveredServer {
                    service_fullname: "Workstation-GPU._zerocast._udp.local.".to_string(),
                    server_name: "Workstation-GPU".to_string(),
                    addresses: vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))],
                    port: 27800,
                    monitors: 2,
                    cert_fp_prefix: "a1b2c3d4".to_string(),
                    protocol_ver: 1,
                    screen_sharing: true,
                    file_sync: true,
                }];
                let sess1 = bridge.new_mock_session_for_test(
                    "192.168.1.10:27800".parse().unwrap(),
                    "Workstation-GPU",
                    ConnectionState::Connected {
                        server_name: "Workstation-GPU".to_string(),
                    },
                );
                let _sess2 = bridge.new_mock_session_for_test(
                    "192.168.1.20:27800".parse().unwrap(),
                    "RenderNode-02",
                    ConnectionState::Connecting,
                );
                *sess1.transfers.write() = vec![
                    TransferStatus::new_active("t1".into(), "demo.zip".into(), 1000),
                    {
                        let mut done =
                            TransferStatus::new_active("t2".into(), "done.png".into(), 256);
                        done.transferred_bytes = 256;
                        done.mark_finished(None);
                        done
                    },
                ];
                sess1.transfers.write()[0].transferred_bytes = 500;
                *bridge.daemon_info.write() = DaemonStatusInfo {
                    queried: true,
                    online: true,
                    server_name: "LocalServer".to_string(),
                    quic_port: 27800,
                    udp_port: 27801,
                    screen_sharing_enabled: false,
                    file_sync_enabled: true,
                    recv_dir: r"D:\ZeroCastInbox".to_string(),
                    active_streams: 0,
                    qos_limit_bps: Some(15_000_000),
                    sync_folders: 2,
                    elevated: false,
                    running_as_service: false,
                    last_error: None,
                    last_ipc_error: None,
                };
                *bridge.sync_folders.write() = vec![
                    SyncFolderSummary {
                        folder_id: "assets".to_string(),
                        root_dir: r"D:\Projects\Assets".to_string(),
                        mode: "two-way".to_string(),
                        paused: false,
                        peers: vec![
                            SyncPeerState {
                                addr: "192.168.1.10:27800".to_string(),
                                display_name: "Workstation-GPU".to_string(),
                                state: "synced".to_string(),
                                last_sync_unix: Some(1_700_000_000),
                                last_error: None,
                                last_downloaded: 2,
                                last_uploaded: 1,
                            },
                            SyncPeerState {
                                addr: "192.168.1.20:27800".to_string(),
                                display_name: "RenderNode-02".to_string(),
                                state: "error".to_string(),
                                last_sync_unix: None,
                                last_error: Some("Connection timed out".to_string()),
                                last_downloaded: 0,
                                last_uploaded: 0,
                            },
                        ],
                        peer_configs: vec![SyncPeerConfig {
                            addr: "192.168.1.10:27800".to_string(),
                            password: "pw".to_string(),
                            display_name: "Workstation-GPU".to_string(),
                        }],
                        file_count: 42,
                        syncing: false,
                        last_sync_unix: Some(1_700_000_000),
                        last_error: None,
                    },
                    SyncFolderSummary {
                        folder_id: "passive-share".to_string(),
                        root_dir: r"D:\Projects\Share".to_string(),
                        mode: "two-way".to_string(),
                        paused: true,
                        peers: vec![],
                        peer_configs: vec![],
                        file_count: 8,
                        syncing: false,
                        last_sync_unix: None,
                        last_error: None,
                    },
                ];
                *bridge.daemon_transfers.write() = vec![DaemonTransferSummary {
                    transfer_id: "tx-1".into(),
                    peer_addr: "192.168.1.10:27800".into(),
                    file_name: "build.zip".into(),
                    direction: "recv".into(),
                    transferred_bytes: 750,
                    total_bytes: 1000,
                    done: false,
                    error: None,
                }];

                let mut state = make_test_state(lang, mode);
                state.adhoc_files = vec![PathBuf::from(r"C:\Temp\sample.bin")];
                state.settings.saved_servers.push(SavedServer {
                    name: "Studio-Archive".to_string(),
                    addr: "192.168.1.99:27800".to_string(),
                    remember_password: true,
                    saved_password: Some("secret".to_string()),
                    monitors: 1,
                    last_connected_unix: 100,
                    stream_settings: Some(ServerStreamSettings {
                        codec: VideoCodec::Hevc,
                        target_fps: 120,
                        target_bitrate_mbps: 40,
                        fec_parity: 0,
                        audio_enabled: true,
                        vsync: true,
                        auto_reconnect: true,
                    }),
                });

                for tab in tabs {
                    state.active_tab = tab;
                    let shapes =
                        run_passes(&ctx, egui::vec2(1280.0, 780.0), &mut state, &bridge, 3);
                    assert!(!shapes.is_empty(), "tab {tab:?} produced no shapes");
                }

                // Render Quick File Transfer sub-tab (sub_tab == 1).
                state.active_tab = DashboardTab::FilesAndSync;
                state.files_sub_tab = 1;
                let tx_shapes =
                    run_passes(&ctx, egui::vec2(1280.0, 780.0), &mut state, &bridge, 3);
                assert!(!tx_shapes.is_empty());

                // Render Add/Edit Sync Folder Dialog with multi-peer list.
                state.open_edit_sync_dialog(&bridge.sync_folders.read()[0]);
                let sync_dlg_shapes =
                    run_passes(&ctx, egui::vec2(1280.0, 780.0), &mut state, &bridge, 3);
                assert!(!sync_dlg_shapes.is_empty());
                state.sync_dialog.open = false;

                // Render VNC Authentication Dialog.
                state.active_tab = DashboardTab::RemoteDesktop;
                state.open_auth_dialog(
                    "RenderNode-02".to_string(),
                    "192.168.1.20:27800".to_string(),
                    1,
                );
                let dlg_shapes =
                    run_passes(&ctx, egui::vec2(1280.0, 780.0), &mut state, &bridge, 3);
                assert!(!dlg_shapes.is_empty());
                state.auth_dialog.open = false;

                // Render Per-Server Stream Quality & Options Dialog.
                state.open_stream_settings_dialog(
                    "Studio-Archive".to_string(),
                    "192.168.1.99:27800".to_string(),
                    1,
                );
                let stream_dlg_shapes =
                    run_passes(&ctx, egui::vec2(1280.0, 780.0), &mut state, &bridge, 3);
                assert!(!stream_dlg_shapes.is_empty());
                state.stream_dialog.open = false;
            }
        }
    }

    #[test]
    fn wide_and_min_sizes_constrain_cards_and_handle_all_remote_window_states() {
        let ctx = egui::Context::default();
        setup_theme(&ctx, ThemeMode::Dark);
        let bridge = SessionBridge::new_for_test();
        let mut state = make_test_state(Language::Vi, ThemeMode::Dark);

        // Wide window (1600x900): verify CentralPanel content cards are capped to CONTENT_MAX_WIDTH.
        state.active_tab = DashboardTab::RemoteDesktop;
        let shapes = run_passes(&ctx, egui::vec2(1600.0, 900.0), &mut state, &bridge, 3);
        let mut found_capped_card = false;
        for clipped in &shapes {
            let bounds = clipped.shape.visual_bounding_rect();
            if bounds.min.x >= SIDEBAR_WIDTH
                && bounds.width() >= 600.0
                && bounds.width() <= CONTENT_MAX_WIDTH + 2.0
            {
                found_capped_card = true;
            }
        }
        assert!(
            found_capped_card,
            "expected CentralPanel cards to be capped around CONTENT_MAX_WIDTH ({CONTENT_MAX_WIDTH}) and >= 600px wide"
        );

        // Minimum window size (960x640) + invalid port error state in ServerMode
        state.active_tab = DashboardTab::ServerMode;
        state.server_quic_port_str = "99999".to_string();
        state.server_udp_port_str = "0".to_string();
        run_passes(&ctx, egui::vec2(960.0, 640.0), &mut state, &bridge, 3);

        // Dedicated Remote Window UI across all states & HUD modes
        let remote_ctx = egui::Context::default();
        setup_theme(&remote_ctx, ThemeMode::Dark);
        let addr: SocketAddr = "192.168.1.10:27800".parse().unwrap();
        let sess = bridge.new_mock_session_for_test(
            addr,
            "Studio-PC",
            ConnectionState::Connecting,
        );
        let base_req = state.build_connect_request(addr, "zerocast".to_string());
        let mut remote_ui = RemoteWindowUiState::new(
            ServerStreamSettings::default(),
            false,
            "zerocast".to_string(),
        );
        assert!(remote_ui.hud_pinned, "new remote window HUD must start pinned");

        // 1. Connecting overlay
        run_remote_passes(
            &remote_ctx,
            egui::vec2(1280.0, 760.0),
            &mut remote_ui,
            &sess,
            &base_req,
            Language::Vi,
            3,
        );

        // 2. Connected but waiting for first video frame (width == 0)
        *sess.state.write() = ConnectionState::Connected {
            server_name: "Studio-PC".to_string(),
        };
        run_remote_passes(
            &remote_ctx,
            egui::vec2(1280.0, 760.0),
            &mut remote_ui,
            &sess,
            &base_req,
            Language::Vi,
            3,
        );

        // 3. Error state with inline password retry
        *sess.state.write() = ConnectionState::Error("Authentication failed".to_string());
        run_remote_passes(
            &remote_ctx,
            egui::vec2(1280.0, 760.0),
            &mut remote_ui,
            &sess,
            &base_req,
            Language::Vi,
            3,
        );

        // 4. Reconnecting modal
        *sess.state.write() = ConnectionState::Reconnecting {
            server_name: "Studio-PC".to_string(),
            attempt: 2,
            last_error: "QUIC timeout".to_string(),
        };
        run_remote_passes(
            &remote_ctx,
            egui::vec2(1280.0, 760.0),
            &mut remote_ui,
            &sess,
            &base_req,
            Language::Vi,
            3,
        );

        // 5. Connected with live stream, 2 monitors, transfer toast, and all 3 HUD modes
        *sess.state.write() = ConnectionState::Connected {
            server_name: "Studio-PC".to_string(),
        };
        *sess.metrics.write() = crate::session::SessionMetrics {
            fps: 119.8,
            rtt_ms: 1.4,
            decode_ms: 0.9,
            width: 2560,
            height: 1440,
            codec: Some(VideoCodec::H264),
            monitors: vec![
                MonitorInfo {
                    index: 0,
                    name: "Primary".into(),
                    width: 2560,
                    height: 1440,
                    refresh_hz: 144,
                    is_primary: true,
                    origin_x: 0,
                    origin_y: 0,
                },
                MonitorInfo {
                    index: 1,
                    name: "Secondary".into(),
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    is_primary: false,
                    origin_x: 2560,
                    origin_y: 0,
                },
            ],
            active_monitor: 0,
            ..Default::default()
        };
        *sess.transfers.write() = vec![{
            let mut tx = TransferStatus::new_active("tx-hud".into(), "capture.mkv".into(), 1000);
            tx.transferred_bytes = 250;
            tx
        }];

        // Pinned HUD
        remote_ui.hud_pinned = true;
        let pinned_shapes = run_remote_passes(
            &remote_ctx,
            egui::vec2(1280.0, 760.0),
            &mut remote_ui,
            &sess,
            &base_req,
            Language::Vi,
            3,
        );
        assert!(!pinned_shapes.is_empty());
        assert!(remote_ui.hud_pinned_height_pts > 20.0);

        // Unpinned HUD -> pull-down handle pill
        remote_ui.hud_pinned = false;
        remote_ui.hud_hover_open = false;
        let handle_shapes = run_remote_passes(
            &remote_ctx,
            egui::vec2(1280.0, 760.0),
            &mut remote_ui,
            &sess,
            &base_req,
            Language::Vi,
            3,
        );
        assert!(!handle_shapes.is_empty());
        assert_eq!(remote_ui.hud_pinned_height_pts, 0.0);

        // Unpinned HUD + hover open -> floating toolbar + HUD Stream Settings dialog
        remote_ui.hud_hover_open = true;
        let float_shapes = run_remote_passes(
            &remote_ctx,
            egui::vec2(1280.0, 760.0),
            &mut remote_ui,
            &sess,
            &base_req,
            Language::Vi,
            3,
        );
        assert!(!float_shapes.is_empty());

        remote_ui.stream_dialog_open = true;
        let hud_dlg_shapes = run_remote_passes(
            &remote_ctx,
            egui::vec2(1280.0, 760.0),
            &mut remote_ui,
            &sess,
            &base_req,
            Language::Vi,
            3,
        );
        assert!(!hud_dlg_shapes.is_empty());
        remote_ui.stream_dialog_open = false;
    }

    #[test]
    fn floating_hud_renders_all_tools_unclipped() {
        let ctx = egui::Context::default();
        setup_theme(&ctx, ThemeMode::Light);
        let bridge = SessionBridge::new_for_test();
        let state = make_test_state(Language::Vi, ThemeMode::Light);
        let addr: SocketAddr = "192.168.9.172:27800".parse().unwrap();
        let sess = bridge.new_mock_session_for_test(
            addr,
            "LAPTOP-LQT6T70V",
            ConnectionState::Connected {
                server_name: "LAPTOP-LQT6T70V".to_string(),
            },
        );
        *sess.metrics.write() = crate::session::SessionMetrics {
            fps: 60.0,
            rtt_ms: 0.8,
            decode_ms: 1.2,
            width: 1920,
            height: 1080,
            codec: Some(VideoCodec::H264),
            ..Default::default()
        };
        let base_req = state.build_connect_request(addr, "123vnc321".to_string());
        let mut remote_ui = RemoteWindowUiState::new(
            ServerStreamSettings::default(),
            false,
            "123vnc321".to_string(),
        );
        remote_ui.hud_pinned = false;
        remote_ui.hud_hover_open = true;

        let wide_shapes = run_remote_passes(
            &ctx,
            egui::vec2(1280.0, 760.0),
            &mut remote_ui,
            &sess,
            &base_req,
            Language::Vi,
            4,
        );
        let mut max_hud_width = 0.0f32;
        let mut has_right_edge_tool = false;
        for clipped in &wide_shapes {
            let bounds = clipped.shape.visual_bounding_rect();
            if bounds.min.y <= 90.0 && bounds.max.y <= 120.0 {
                max_hud_width = max_hud_width.max(bounds.width());
                if bounds.max.x >= 1100.0 && bounds.max.x <= 1280.0 {
                    has_right_edge_tool = true;
                }
            }
        }
        assert!(
            max_hud_width >= 1200.0,
            "floating HUD card should span viewport width (~1256px), got {max_hud_width}"
        );
        assert!(
            has_right_edge_tool,
            "expected right-aligned tools (VSync / Ghim thanh / Ngắt kết nối) near right edge"
        );

        // Narrow window (640x480): floating HUD wraps into two clean rows without clipping right tools.
        let narrow_shapes = run_remote_passes(
            &ctx,
            egui::vec2(640.0, 480.0),
            &mut remote_ui,
            &sess,
            &base_req,
            Language::Vi,
            4,
        );
        assert!(!narrow_shapes.is_empty());
        let mut max_x = 0.0f32;
        for clipped in &narrow_shapes {
            let bounds = clipped.shape.visual_bounding_rect();
            if bounds.min.y <= 160.0 && bounds.width() < 640.0 {
                max_x = max_x.max(bounds.max.x);
            }
        }
        assert!(max_x <= 640.0, "narrow floating HUD overflowed viewport: {max_x}");
    }

    fn collect_text_bounds(
        shape: &egui::Shape,
        clip_rect: egui::Rect,
        out: &mut Vec<(String, egui::Rect, egui::Rect)>,
    ) {
        match shape {
            egui::Shape::Text(text) => {
                out.push((
                    text.galley.job.text.clone(),
                    text.visual_bounding_rect(),
                    clip_rect,
                ));
            }
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    collect_text_bounds(s, clip_rect, out);
                }
            }
            _ => {}
        }
    }

    fn run_passes_dpi(
        ctx: &egui::Context,
        size: egui::Vec2,
        ppp: f32,
        state: &mut AppUiState,
        bridge: &SessionBridge,
        passes: usize,
    ) -> Vec<egui::epaint::ClippedShape> {
        let mut last_shapes = Vec::new();
        ctx.set_pixels_per_point(ppp);
        for _ in 0..passes {
            let mut raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..Default::default()
            };
            raw.viewports.insert(
                egui::ViewportId::ROOT,
                egui::ViewportInfo {
                    native_pixels_per_point: Some(ppp),
                    ..Default::default()
                },
            );
            let mut out = ctx.run_ui(raw, |ui| {
                let _ = state.draw(ui, bridge);
            });
            out.textures_delta.clear();
            last_shapes = out.shapes;
        }
        last_shapes
    }

    #[test]
    fn files_and_sync_controls_never_clip_across_widths_and_dpi() {
        // Use tall enough height (1120pt) so all vertical cards are painted (not culled by ScrollArea)
        // across every horizontal viewport width from minimum (780pt) to wide (1600pt),
        // plus the actual minimum window size (780x560) for above-the-fold controls.
        let sizes = [
            egui::vec2(780.0, 1120.0),
            egui::vec2(960.0, 1120.0),
            egui::vec2(1024.0, 1120.0),
            egui::vec2(1280.0, 1120.0),
            egui::vec2(1600.0, 1120.0),
            egui::vec2(780.0, 560.0),
        ];
        let dpis = [1.0_f32, 1.25, 1.5, 1.75, 2.0];

        for ppp in dpis {
            let ctx = egui::Context::default();
            setup_theme(&ctx, ThemeMode::Light);
            let bridge = SessionBridge::new_for_test();
            *bridge.discovered.write() = vec![DiscoveredServer {
                service_fullname: "LAPTOP-LQT6T70V._zerocast._udp.local.".to_string(),
                server_name: "LAPTOP-LQT6T70V".to_string(),
                addresses: vec![IpAddr::V4(Ipv4Addr::new(192, 168, 9, 172))],
                port: 27800,
                monitors: 1,
                cert_fp_prefix: "deadbeef".to_string(),
                protocol_ver: 1,
                screen_sharing: false,
                file_sync: true,
            }];
            *bridge.sync_folders.write() = vec![SyncFolderSummary {
                folder_id: "shared-workspace".to_string(),
                root_dir: r"C:\Users\VNC HCM\Documents\Projects\ZeroCast\SharedWorkspace\LongSubfolderName".to_string(),
                mode: "two-way".to_string(),
                paused: false,
                peers: vec![SyncPeerState {
                    addr: "192.168.9.172:27800".to_string(),
                    display_name: "LAPTOP-LQT6T70V".to_string(),
                    state: "synced".to_string(),
                    last_sync_unix: Some(1_700_000_000),
                    last_error: None,
                    last_downloaded: 3,
                    last_uploaded: 1,
                }],
                peer_configs: vec![SyncPeerConfig {
                    addr: "192.168.9.172:27800".to_string(),
                    password: "pw".to_string(),
                    display_name: "LAPTOP-LQT6T70V".to_string(),
                }],
                file_count: 15,
                syncing: false,
                last_sync_unix: Some(1_700_000_000),
                last_error: None,
            }];

            for lang in [Language::Vi, Language::En] {
                let s = tr(lang);
                for size in sizes {
                    for sync_enabled in [false, true] {
                        *bridge.daemon_info.write() = DaemonStatusInfo {
                            queried: true,
                            online: true,
                            server_name: "LocalPC".to_string(),
                            quic_port: 27800,
                            udp_port: 27801,
                            screen_sharing_enabled: false,
                            file_sync_enabled: sync_enabled,
                            recv_dir: r"C:\Users\VNC HCM\Downloads\ZeroCast".to_string(),
                            active_streams: 0,
                            qos_limit_bps: None,
                            sync_folders: 1,
                            elevated: false,
                            running_as_service: false,
                            last_error: None,
                            last_ipc_error: None,
                        };
                        for sub_tab in [0usize, 1usize] {
                            let mut state = make_test_state(lang, ThemeMode::Light);
                            state.active_tab = DashboardTab::FilesAndSync;
                            state.files_sub_tab = sub_tab;
                            state.lan_ip_cached = "192.168.9.86".to_string();
                            state.adhoc_files = vec![PathBuf::from(
                                r"C:\Users\VNC HCM\Documents\Releases\ZeroCast\archive_bundle_test_payload.zip",
                            )];

                            let shapes = run_passes_dpi(&ctx, size, ppp, &mut state, &bridge, 4);
                            let mut texts = Vec::new();
                            for clipped in &shapes {
                                collect_text_bounds(&clipped.shape, clipped.clip_rect, &mut texts);
                            }

                            let full_height = size.y >= 900.0;
                            let mut expected_labels: Vec<&str> = vec![
                                s.sync_server_password_label,
                                if sync_enabled {
                                    s.stop_sync_btn
                                } else {
                                    s.start_sync_btn
                                },
                                if sync_enabled {
                                    s.sync_online_badge
                                } else {
                                    s.sync_offline_badge
                                },
                            ];
                            if sub_tab == 0 {
                                expected_labels.push(s.add_folder_btn);
                                expected_labels.push(s.sync_all_btn);
                                if full_height {
                                    expected_labels.push(s.open_folder_btn);
                                    expected_labels.push(s.sync_now_btn);
                                    expected_labels.push(s.pause_btn);
                                }
                            } else if full_height {
                                expected_labels.push(s.open_folder_btn);
                                expected_labels.push(s.change_dir_btn);
                                expected_labels.push(s.send_now_btn);
                            }

                            for label in &expected_labels {
                                let matches: Vec<_> = texts
                                    .iter()
                                    .filter(|(txt, bounds, _)| {
                                        txt == label && bounds.min.x >= SIDEBAR_WIDTH
                                    })
                                    .collect();
                                assert!(
                                    !matches.is_empty(),
                                    "missing label '{label}' in central panel (lang={lang:?}, ppp={ppp}, size={size:?}, sync={sync_enabled}, sub_tab={sub_tab})"
                                );
                                for (_, bounds, clip) in matches {
                                    assert!(
                                        bounds.min.x >= clip.min.x - 1.0
                                            && bounds.max.x <= clip.max.x + 1.0
                                            && bounds.max.x <= size.x + 0.5,
                                        "clipped label '{label}': bounds={bounds:?}, clip={clip:?}, size={size:?}, ppp={ppp}, lang={lang:?}, sub_tab={sub_tab}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn sync_and_screen_passwords_remain_isolated_in_ui_state() {
        let mut state = make_test_state(Language::Vi, ThemeMode::Dark);
        state.settings = UiSettings::default();
        state.settings.server_password = "local-screen-pw".to_string();
        state.settings.sync_server_password = "local-sync-pw".to_string();
        state.settings.sync_client_password = "sync-default-pw".to_string();
        state.settings.saved_servers.push(SavedServer {
            name: "Peer-A".to_string(),
            addr: "192.168.1.50:27800".to_string(),
            remember_password: true,
            saved_password: Some("peer-a-screen-pw".to_string()),
            monitors: 1,
            last_connected_unix: 100,
            stream_settings: None,
        });
        state.settings.saved_servers.push(SavedServer {
            name: "Peer-B".to_string(),
            addr: "192.168.1.51:27800".to_string(),
            remember_password: true,
            saved_password: Some("peer-b-screen-pw".to_string()),
            monitors: 1,
            last_connected_unix: 90,
            stream_settings: None,
        });
        state
            .settings
            .saved_sync_passwords
            .insert("192.168.1.50:27800".to_string(), "peer-a-sync-pw".to_string());

        state.open_add_sync_dialog();
        assert_eq!(state.sync_dialog.draft_peer_password, "sync-default-pw");

        let bridge = SessionBridge::new_for_test();
        let presets = state.build_server_presets(&bridge);
        let peer_a = presets.iter().find(|p| p.addr == "192.168.1.50:27800").unwrap();
        let peer_b = presets.iter().find(|p| p.addr == "192.168.1.51:27800").unwrap();
        assert_eq!(peer_a.saved_sync_password.as_deref(), Some("peer-a-sync-pw"));
        assert_eq!(peer_b.saved_sync_password, None);

        state.open_auth_dialog("Peer-A".to_string(), "192.168.1.50:27800".to_string(), 1);
        assert_eq!(state.auth_dialog.password, "peer-a-screen-pw");

        // New / unsaved server must start with an empty password (no cross-server leak).
        state.open_auth_dialog("Peer-C".to_string(), "192.168.1.52:27800".to_string(), 1);
        assert_eq!(state.auth_dialog.password, "");
    }

    #[test]
    fn remote_desktop_default_and_address_book_cards_never_clip() {
        let sizes = [
            egui::vec2(780.0, 1280.0),
            egui::vec2(1024.0, 1280.0),
            egui::vec2(1600.0, 1280.0),
        ];
        for lang in [Language::Vi, Language::En] {
            let s = tr(lang);
            let ctx = egui::Context::default();
            setup_theme(&ctx, ThemeMode::Light);
            let bridge = SessionBridge::new_for_test();
            *bridge.discovered.write() = vec![DiscoveredServer {
                service_fullname: "Studio-LAN._zerocast._udp.local.".to_string(),
                server_name: "Studio-LAN".to_string(),
                addresses: vec![IpAddr::V4(Ipv4Addr::new(192, 168, 9, 172))],
                port: 27800,
                monitors: 2,
                cert_fp_prefix: "deadbeef".to_string(),
                protocol_ver: 1,
                screen_sharing: true,
                file_sync: false,
            }];

            for size in sizes {
                let mut state = make_test_state(lang, ThemeMode::Light);
                state.active_tab = DashboardTab::RemoteDesktop;
                state.settings.saved_servers.push(SavedServer {
                    name: "Studio-LAN".to_string(),
                    addr: "192.168.9.172:27800".to_string(),
                    remember_password: true,
                    saved_password: Some("pw".to_string()),
                    monitors: 2,
                    last_connected_unix: 100,
                    stream_settings: Some(ServerStreamSettings {
                        codec: VideoCodec::Hevc,
                        target_fps: 120,
                        target_bitrate_mbps: 40,
                        fec_parity: 0,
                        audio_enabled: true,
                        vsync: true,
                        auto_reconnect: true,
                    }),
                });

                let shapes = run_passes(&ctx, size, &mut state, &bridge, 4);
                let mut texts = Vec::new();
                for clipped in &shapes {
                    collect_text_bounds(&clipped.shape, clipped.clip_rect, &mut texts);
                }

                // Default Stream Settings card must NOT contain a password field anymore.
                let pw_matches: Vec<_> = texts
                    .iter()
                    .filter(|(txt, bounds, _)| {
                        txt == s.password_label && bounds.min.x >= SIDEBAR_WIDTH
                    })
                    .collect();
                assert!(
                    pw_matches.is_empty(),
                    "Default Stream Settings should not render password label (lang={lang:?}, size={size:?})"
                );

                for expected in [s.connect_settings_title, s.preset_lan_ultra, s.preset_balanced, s.preset_wifi_saver] {
                    let matches: Vec<_> = texts
                        .iter()
                        .filter(|(txt, bounds, _)| {
                            txt == expected && bounds.min.x >= SIDEBAR_WIDTH
                        })
                        .collect();
                    assert!(
                        !matches.is_empty(),
                        "missing '{expected}' in RemoteDesktop tab (lang={lang:?}, size={size:?})"
                    );
                    for (_, bounds, clip) in matches {
                        assert!(
                            bounds.min.x >= clip.min.x - 1.0
                                && bounds.max.x <= clip.max.x + 1.0
                                && bounds.max.x <= size.x + 0.5,
                            "clipped '{expected}': bounds={bounds:?}, clip={clip:?}, size={size:?}, lang={lang:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn server_tab_hides_recv_dir_and_settings_tab_shows_startup_controls() {
        let ctx = egui::Context::default();
        setup_theme(&ctx, ThemeMode::Light);
        let bridge = SessionBridge::new_for_test();

        for lang in [Language::Vi, Language::En] {
            let s = tr(lang);
            let mut state = make_test_state(lang, ThemeMode::Light);

            // Server tab must NOT contain Receive Folder label anymore.
            state.active_tab = DashboardTab::ServerMode;
            let server_shapes = run_passes(&ctx, egui::vec2(1024.0, 1120.0), &mut state, &bridge, 3);
            let mut server_texts = Vec::new();
            for clipped in &server_shapes {
                collect_text_bounds(&clipped.shape, clipped.clip_rect, &mut server_texts);
            }
            assert!(
                server_texts
                    .iter()
                    .all(|(txt, bounds, _)| !(txt == s.recv_shortcut_title && bounds.min.x >= SIDEBAR_WIDTH)),
                "Server tab should no longer display recv_shortcut_title (lang={lang:?})"
            );

            // Quick Transfer tab must show Receive Folder and Clear History button.
            state.active_tab = DashboardTab::FilesAndSync;
            state.files_sub_tab = 1;
            let files_shapes = run_passes(&ctx, egui::vec2(1024.0, 1120.0), &mut state, &bridge, 3);
            let mut files_texts = Vec::new();
            for clipped in &files_shapes {
                collect_text_bounds(&clipped.shape, clipped.clip_rect, &mut files_texts);
            }
            assert!(
                files_texts.iter().any(|(txt, _, _)| txt == s.recv_shortcut_title),
                "Quick Transfer tab missing Receive Folder shortcut (lang={lang:?})"
            );
            assert!(
                files_texts.iter().any(|(txt, _, _)| txt == s.clear_transfers_btn),
                "Quick Transfer tab missing Clear History button (lang={lang:?})"
            );

            // Settings tab must render both Startup & Admin toggles unclipped.
            state.active_tab = DashboardTab::Settings;
            for width in [780.0_f32, 1024.0, 1600.0] {
                let settings_shapes =
                    run_passes(&ctx, egui::vec2(width, 1120.0), &mut state, &bridge, 3);
                let mut settings_texts = Vec::new();
                for clipped in &settings_shapes {
                    collect_text_bounds(&clipped.shape, clipped.clip_rect, &mut settings_texts);
                }
                for expected in [s.autostart_server_label, s.run_as_admin_label] {
                    let matches: Vec<_> = settings_texts
                        .iter()
                        .filter(|(txt, bounds, _)| {
                            txt == expected && bounds.min.x >= SIDEBAR_WIDTH
                        })
                        .collect();
                    assert!(
                        !matches.is_empty(),
                        "Settings tab missing '{expected}' (lang={lang:?}, width={width})"
                    );
                    for (_, bounds, clip) in matches {
                        assert!(
                            bounds.min.x >= clip.min.x - 1.0
                                && bounds.max.x <= clip.max.x + 1.0
                                && bounds.max.x <= width + 0.5,
                            "Settings tab clipped '{expected}' (lang={lang:?}, width={width}): {bounds:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn remote_transfer_toast_auto_dismisses_and_pauses_on_hover() {
        let ctx = egui::Context::default();
        setup_theme(&ctx, ThemeMode::Dark);
        let bridge = SessionBridge::new_for_test();
        let addr: SocketAddr = "192.168.1.10:27800".parse().unwrap();
        let sess = bridge.new_mock_session_for_test(
            addr,
            "PC-A",
            ConnectionState::Connected {
                server_name: "PC-A".to_string(),
            },
        );
        let state = make_test_state(Language::Vi, ThemeMode::Dark);
        let base_req = state.build_connect_request(addr, "pw".to_string());
        let mut remote_ui = RemoteWindowUiState::new(
            ServerStreamSettings::default(),
            false,
            "pw".to_string(),
        );

        let mut done_tx = TransferStatus::new_active("d1".into(), "ok.txt".into(), 100);
        done_tx.transferred_bytes = 100;
        done_tx.mark_finished(None);
        let err_tx = TransferStatus::new_error("e1".into(), "bad.txt".into(), "Boom".into());
        *sess.transfers.write() = vec![done_tx, err_tx];

        // Hover pause: ticking 5s while hovered must keep both entries visible.
        remote_ui.toast_hovered = true;
        remote_ui.toast_last_tick = Some(Instant::now() - Duration::from_secs(5));
        run_remote_passes(
            &ctx,
            egui::vec2(1280.0, 760.0),
            &mut remote_ui,
            &sess,
            &base_req,
            Language::Vi,
            1,
        );
        {
            let guard = sess.transfers.read();
            assert!(!guard[0].dismissed, "done toast should pause while hovered");
            assert!(!guard[1].dismissed, "error toast should pause while hovered");
        }

        // Unhovered tick of 4s: done entry (3s) auto-dismisses, error entry (8s) stays.
        remote_ui.toast_hovered = false;
        remote_ui.toast_last_tick = Some(Instant::now() - Duration::from_secs(4));
        run_remote_passes(
            &ctx,
            egui::vec2(1280.0, 760.0),
            &mut remote_ui,
            &sess,
            &base_req,
            Language::Vi,
            1,
        );
        {
            let guard = sess.transfers.read();
            assert!(guard[0].dismissed, "done toast should auto-dismiss after 3s");
            assert!(!guard[1].dismissed, "error toast should stay until 8s");
        }

        // Another 5s unhovered tick: error entry (remaining ~4s) auto-dismisses.
        remote_ui.toast_last_tick = Some(Instant::now() - Duration::from_secs(5));
        run_remote_passes(
            &ctx,
            egui::vec2(1280.0, 760.0),
            &mut remote_ui,
            &sess,
            &base_req,
            Language::Vi,
            1,
        );
        {
            let guard = sess.transfers.read();
            assert!(guard[1].dismissed, "error toast should auto-dismiss after 8s");
        }
    }
}
