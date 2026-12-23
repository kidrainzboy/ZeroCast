use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tracing::warn;
use zerocast_net::{
    ServerIdentity, atomic_write_file, generate_random_secret, protect_secret_user,
    unprotect_secret,
};
use zerocast_protocol::{DEFAULT_QUIC_PORT, DEFAULT_UDP_PORT, StreamConfig, VideoCodec};

use crate::i18n::Language;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamPreset {
    LanUltra,
    Balanced,
    WifiSaver,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ServerStreamSettings {
    pub codec: VideoCodec,
    pub target_fps: u32,
    pub target_bitrate_mbps: u32,
    pub fec_parity: u8,
    pub audio_enabled: bool,
    pub vsync: bool,
    pub auto_reconnect: bool,
}

impl Default for ServerStreamSettings {
    fn default() -> Self {
        Self {
            codec: VideoCodec::H264,
            target_fps: 60,
            target_bitrate_mbps: 25,
            fec_parity: 1,
            audio_enabled: true,
            vsync: false,
            auto_reconnect: true,
        }
    }
}

impl ServerStreamSettings {
    pub fn apply_preset(&mut self, preset: StreamPreset) {
        match preset {
            StreamPreset::LanUltra => {
                self.codec = VideoCodec::H264;
                self.target_fps = 120;
                self.target_bitrate_mbps = 50;
                self.fec_parity = 0;
            }
            StreamPreset::Balanced => {
                self.codec = VideoCodec::H264;
                self.target_fps = 60;
                self.target_bitrate_mbps = 25;
                self.fec_parity = 1;
            }
            StreamPreset::WifiSaver => {
                self.codec = VideoCodec::Hevc;
                self.target_fps = 60;
                self.target_bitrate_mbps = 12;
                self.fec_parity = 2;
            }
        }
    }

    pub fn to_stream_config(self, monitor_index: u32) -> StreamConfig {
        StreamConfig {
            monitor_index,
            codec: self.codec,
            target_bitrate_kbps: self.target_bitrate_mbps * 1000,
            target_fps: self.target_fps,
            fec_parity_packets: self.fec_parity,
            audio_enabled: self.audio_enabled,
        }
    }

    pub fn summary_badge(&self) -> String {
        let codec_str = match self.codec {
            VideoCodec::H264 => "H.264",
            VideoCodec::Hevc => "HEVC",
        };
        format!(
            "{codec_str} • {}fps • {}M",
            self.target_fps, self.target_bitrate_mbps
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedServer {
    pub name: String,
    pub addr: String,
    pub remember_password: bool,
    #[serde(default)]
    pub saved_password: Option<String>,
    #[serde(default)]
    pub monitors: u32,
    #[serde(default)]
    pub last_connected_unix: u64,
    #[serde(default)]
    pub stream_settings: Option<ServerStreamSettings>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    System,
}

fn default_sync_password() -> String {
    "zerocast".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub language: Language,
    pub theme_mode: ThemeMode,
    pub manual_addr: String,
    pub server_password: String,
    #[serde(default = "default_sync_password")]
    pub sync_server_password: String,
    #[serde(default = "default_sync_password")]
    pub sync_client_password: String,
    #[serde(default)]
    pub saved_sync_passwords: HashMap<String, String>,
    pub server_quic_port: u16,
    pub server_udp_port: u16,
    pub server_recv_dir: String,
    pub sync_auto_start: bool,
    pub start_server_with_windows: bool,
    pub run_server_as_admin: bool,
    pub codec: VideoCodec,
    pub target_fps: u32,
    pub target_bitrate_mbps: u32,
    pub fec_parity: u8,
    pub audio_enabled: bool,
    pub vsync: bool,
    pub auto_reconnect: bool,
    #[serde(default)]
    pub saved_servers: Vec<SavedServer>,
    #[serde(skip)]
    pub secret_load_warning: Option<String>,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            language: Language::Vi,
            theme_mode: ThemeMode::Dark,
            manual_addr: format!("127.0.0.1:{DEFAULT_QUIC_PORT}"),
            server_password: "zerocast".to_string(),
            sync_server_password: default_sync_password(),
            sync_client_password: default_sync_password(),
            saved_sync_passwords: HashMap::new(),
            server_quic_port: DEFAULT_QUIC_PORT,
            server_udp_port: DEFAULT_UDP_PORT,
            server_recv_dir: String::new(),
            sync_auto_start: false,
            start_server_with_windows: false,
            run_server_as_admin: false,
            codec: VideoCodec::H264,
            target_fps: 60,
            target_bitrate_mbps: 25,
            fec_parity: 1,
            audio_enabled: true,
            vsync: false,
            auto_reconnect: true,
            saved_servers: Vec::new(),
            secret_load_warning: None,
        }
    }
}

impl UiSettings {
    pub fn default_recv_dir_path() -> PathBuf {
        std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Downloads")
            .join("ZeroCast")
    }

    pub fn effective_recv_dir(&self) -> PathBuf {
        let trimmed = self.server_recv_dir.trim();
        if trimmed.is_empty() {
            Self::default_recv_dir_path()
        } else {
            PathBuf::from(trimmed)
        }
    }

    pub fn default_stream_settings(&self) -> ServerStreamSettings {
        ServerStreamSettings {
            codec: self.codec,
            target_fps: self.target_fps,
            target_bitrate_mbps: self.target_bitrate_mbps,
            fec_parity: self.fec_parity,
            audio_enabled: self.audio_enabled,
            vsync: self.vsync,
            auto_reconnect: self.auto_reconnect,
        }
    }

    pub fn set_default_stream_settings(&mut self, cfg: ServerStreamSettings) {
        self.codec = cfg.codec;
        self.target_fps = cfg.target_fps;
        self.target_bitrate_mbps = cfg.target_bitrate_mbps;
        self.fec_parity = cfg.fec_parity;
        self.audio_enabled = cfg.audio_enabled;
        self.vsync = cfg.vsync;
        self.auto_reconnect = cfg.auto_reconnect;
    }

    pub fn has_custom_stream_settings(&self, addr: &str) -> bool {
        let addr_norm = addr.trim();
        self.saved_servers
            .iter()
            .find(|h| h.addr == addr_norm)
            .is_some_and(|h| h.stream_settings.is_some())
    }

    pub fn effective_stream_settings(&self, addr: &str) -> ServerStreamSettings {
        let addr_norm = addr.trim();
        self.saved_servers
            .iter()
            .find(|h| h.addr == addr_norm)
            .and_then(|h| h.stream_settings)
            .unwrap_or_else(|| self.default_stream_settings())
    }

    pub fn set_server_stream_settings_in_memory(
        &mut self,
        name: String,
        addr: String,
        monitors: u32,
        stream_settings: Option<ServerStreamSettings>,
    ) {
        let addr_norm = addr.trim().to_string();
        if let Some(existing) = self.saved_servers.iter_mut().find(|h| h.addr == addr_norm) {
            if !name.trim().is_empty() {
                existing.name = name;
            }
            if monitors > 0 {
                existing.monitors = monitors;
            }
            existing.stream_settings = stream_settings;
        } else if stream_settings.is_some() {
            let display_name = if name.trim().is_empty() {
                addr_norm.clone()
            } else {
                name
            };
            self.saved_servers.push(SavedServer {
                name: display_name,
                addr: addr_norm,
                remember_password: false,
                saved_password: None,
                monitors: monitors.max(1),
                last_connected_unix: 0,
                stream_settings,
            });
        }
    }

    pub fn set_server_stream_settings(
        &mut self,
        name: String,
        addr: String,
        monitors: u32,
        stream_settings: Option<ServerStreamSettings>,
    ) {
        self.set_server_stream_settings_in_memory(name, addr, monitors, stream_settings);
        self.save();
    }

    pub fn update_saved_password_if_remembered_in_memory(
        &mut self,
        addr: &str,
        new_password: String,
    ) -> bool {
        let addr_norm = addr.trim();
        if let Some(existing) = self.saved_servers.iter_mut().find(|h| h.addr == addr_norm)
            && existing.remember_password
        {
            existing.saved_password = Some(new_password);
            return true;
        }
        false
    }

    pub fn update_saved_password_if_remembered(
        &mut self,
        addr: &str,
        new_password: String,
    ) -> bool {
        let updated = self.update_saved_password_if_remembered_in_memory(addr, new_password);
        if updated {
            self.save();
        }
        updated
    }

    pub fn upsert_saved_server_in_memory(
        &mut self,
        name: String,
        addr: String,
        remember_password: bool,
        password: Option<String>,
        monitors: u32,
    ) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let addr_norm = addr.trim().to_string();
        if let Some(existing) = self.saved_servers.iter_mut().find(|h| h.addr == addr_norm) {
            if !name.trim().is_empty() {
                existing.name = name;
            }
            existing.remember_password = remember_password;
            existing.saved_password = if remember_password { password } else { None };
            if monitors > 0 {
                existing.monitors = monitors;
            }
            existing.last_connected_unix = now;
        } else {
            self.saved_servers.push(SavedServer {
                name,
                addr: addr_norm,
                remember_password,
                saved_password: if remember_password { password } else { None },
                monitors,
                last_connected_unix: now,
                stream_settings: None,
            });
        }
        self.saved_servers
            .sort_by_key(|a| std::cmp::Reverse(a.last_connected_unix));
    }

    pub fn upsert_saved_server(
        &mut self,
        name: String,
        addr: String,
        remember_password: bool,
        password: Option<String>,
        monitors: u32,
    ) {
        self.upsert_saved_server_in_memory(name, addr, remember_password, password, monitors);
        self.save();
    }

    pub fn remove_saved_server(&mut self, addr: &str) {
        let addr_norm = addr.trim();
        self.saved_servers.retain(|h| h.addr != addr_norm);
        self.save();
    }
    pub fn settings_path() -> Option<PathBuf> {
        ServerIdentity::default_config_dir()
            .ok()
            .map(|dir| dir.join("ui_settings.json"))
    }

    fn protect_field(field: &mut String, name: &str) -> std::io::Result<()> {
        if field.is_empty() {
            return Ok(());
        }
        match protect_secret_user(field) {
            Ok(enc) => {
                *field = enc;
                Ok(())
            }
            Err(err) => {
                warn!(
                    ?err,
                    field = name,
                    "failed to DPAPI-protect setting; aborting save to preserve disk secrets"
                );
                Err(err)
            }
        }
    }

    /// Returns `true` if decryption failed (caller should back up the raw file and warn the user).
    fn unprotect_field(field: &mut String, name: &str, random_on_err: bool) -> bool {
        if field.is_empty() {
            return false;
        }
        match unprotect_secret(field) {
            Ok(dec) => {
                *field = dec;
                false
            }
            Err(err) => {
                warn!(?err, field = name, "failed to decrypt DPAPI setting");
                if random_on_err {
                    *field = generate_random_secret();
                } else {
                    field.clear();
                }
                true
            }
        }
    }

    pub fn load_from_path(path: &Path) -> Self {
        if !path.exists() {
            return Self::default();
        }
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(err) => {
                warn!(?err, path = %path.display(), "failed to read ui_settings.json");
                return Self::default();
            }
        };
        match serde_json::from_slice::<Self>(&bytes) {
            Ok(mut parsed) => {
                let mut any_failed = false;
                let mut server_rotated = false;
                if Self::unprotect_field(&mut parsed.server_password, "server_password", true) {
                    any_failed = true;
                    server_rotated = true;
                }
                if Self::unprotect_field(
                    &mut parsed.sync_server_password,
                    "sync_server_password",
                    true,
                ) {
                    any_failed = true;
                    server_rotated = true;
                }
                if Self::unprotect_field(
                    &mut parsed.sync_client_password,
                    "sync_client_password",
                    false,
                ) {
                    any_failed = true;
                }
                for (k, v) in &mut parsed.saved_sync_passwords {
                    if Self::unprotect_field(v, k, false) {
                        any_failed = true;
                    }
                }
                for srv in &mut parsed.saved_servers {
                    if let Some(pw) = srv.saved_password.as_mut()
                        && Self::unprotect_field(pw, "saved_password", false)
                    {
                        any_failed = true;
                    }
                }
                if any_failed {
                    let bak_path = {
                        let mut os = path.as_os_str().to_os_string();
                        os.push(".bak");
                        PathBuf::from(os)
                    };
                    let _ = atomic_write_file(&bak_path, &bytes);
                    parsed.secret_load_warning = Some(if server_rotated {
                        format!(
                            "Không thể giải mã mật khẩu DPAPI trong ui_settings.json. Đã lưu bản sao lưu tại {} và tạo mật khẩu ngẫu nhiên tạm thời cho Server — hãy đặt lại mật khẩu mới.",
                            bak_path.display()
                        )
                    } else {
                        format!(
                            "Không thể giải mã một số mật khẩu đã lưu trong ui_settings.json. Đã lưu bản sao lưu tại {}.",
                            bak_path.display()
                        )
                    });
                }
                parsed
            }
            Err(err) => {
                let bak_path = {
                    let mut os = path.as_os_str().to_os_string();
                    os.push(".bak");
                    PathBuf::from(os)
                };
                warn!(
                    ?err,
                    path = %path.display(),
                    backup = %bak_path.display(),
                    "corrupted ui_settings.json; preserving backup and falling back to defaults"
                );
                let _ = atomic_write_file(&bak_path, &bytes);
                Self::default()
            }
        }
    }

    pub fn save_to_path(&self, path: &Path) {
        let mut disk_copy = self.clone();
        if Self::protect_field(&mut disk_copy.server_password, "server_password").is_err()
            || Self::protect_field(&mut disk_copy.sync_server_password, "sync_server_password")
                .is_err()
            || Self::protect_field(&mut disk_copy.sync_client_password, "sync_client_password")
                .is_err()
        {
            return;
        }
        for (k, v) in &mut disk_copy.saved_sync_passwords {
            if Self::protect_field(v, k).is_err() {
                return;
            }
        }
        for srv in &mut disk_copy.saved_servers {
            if let Some(pw) = srv.saved_password.as_mut()
                && Self::protect_field(pw, "saved_password").is_err()
            {
                return;
            }
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(&disk_copy)
            && let Err(err) = atomic_write_file(path, &bytes)
        {
            warn!(?err, path = %path.display(), "failed to atomically save ui_settings.json");
        }
    }

    pub fn load() -> Self {
        let Some(path) = Self::settings_path() else {
            return Self::default();
        };
        Self::load_from_path(&path)
    }

    pub fn save(&self) {
        let Some(path) = Self::settings_path() else {
            return;
        };
        self.save_to_path(&path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_settings_deserialize_with_default_sync_passwords() {
        let legacy_json = r#"{
            "manual_addr": "192.168.1.10:27800",
            "password": "remote-only-pw",
            "server_password": "screen-host-pw"
        }"#;
        let parsed: UiSettings = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.manual_addr, "192.168.1.10:27800");
        assert_eq!(parsed.server_password, "screen-host-pw");
        assert_eq!(parsed.sync_server_password, "zerocast");
        assert_eq!(parsed.sync_client_password, "zerocast");
        assert!(!parsed.start_server_with_windows);
        assert!(!parsed.run_server_as_admin);
        assert!(parsed.saved_sync_passwords.is_empty());

        let reserialized = serde_json::to_string(&parsed).unwrap();
        assert!(!reserialized.contains("\"password\""));
    }

    #[test]
    fn per_server_stream_settings_independent_copy_and_reset() {
        let mut s = UiSettings::default();
        let addr = "192.168.1.77:27800";

        // Before custom override, follows global defaults.
        assert!(!s.has_custom_stream_settings(addr));
        assert_eq!(s.effective_stream_settings(addr).target_fps, 60);

        s.target_fps = 120;
        assert_eq!(s.effective_stream_settings(addr).target_fps, 120);

        // Saving custom settings creates an independent snapshot (without touching password).
        let mut custom = ServerStreamSettings::default();
        custom.apply_preset(StreamPreset::WifiSaver);
        custom.vsync = true;
        s.set_server_stream_settings_in_memory(
            "Studio-PC".to_string(),
            addr.to_string(),
            2,
            Some(custom),
        );
        assert!(s.has_custom_stream_settings(addr));
        assert_eq!(s.saved_servers[0].saved_password, None);
        assert!(!s.saved_servers[0].remember_password);

        // Changing global defaults afterwards does not overwrite custom snapshot.
        s.target_fps = 144;
        s.codec = VideoCodec::H264;
        let eff = s.effective_stream_settings(addr);
        assert_eq!(eff.codec, VideoCodec::Hevc);
        assert_eq!(eff.target_fps, 60);
        assert_eq!(eff.target_bitrate_mbps, 12);
        assert_eq!(eff.fec_parity, 2);
        assert!(eff.vsync);

        // Upserting password preserves custom stream_settings.
        s.upsert_saved_server_in_memory(
            "Studio-PC".to_string(),
            addr.to_string(),
            true,
            Some("pw-77".to_string()),
            2,
        );
        assert!(s.has_custom_stream_settings(addr));
        assert_eq!(s.effective_stream_settings(addr).target_bitrate_mbps, 12);

        // Resetting clears stream_settings back to global defaults while preserving saved password.
        s.set_server_stream_settings_in_memory(
            "Studio-PC".to_string(),
            addr.to_string(),
            2,
            None,
        );
        assert!(!s.has_custom_stream_settings(addr));
        assert_eq!(s.effective_stream_settings(addr).target_fps, 144);
        assert_eq!(
            s.saved_servers[0].saved_password.as_deref(),
            Some("pw-77")
        );
    }

    #[test]
    fn update_saved_password_if_remembered_respects_flag() {
        let mut s = UiSettings::default();
        s.upsert_saved_server_in_memory(
            "Remembered".to_string(),
            "10.0.0.1:27800".to_string(),
            true,
            Some("old-pw".to_string()),
            1,
        );
        s.upsert_saved_server_in_memory(
            "Ephemeral".to_string(),
            "10.0.0.2:27800".to_string(),
            false,
            None,
            1,
        );

        assert!(s.update_saved_password_if_remembered_in_memory(
            "10.0.0.1:27800",
            "new-pw".to_string()
        ));
        assert!(!s.update_saved_password_if_remembered_in_memory(
            "10.0.0.2:27800",
            "should-not-save".to_string()
        ));
        assert!(!s.update_saved_password_if_remembered_in_memory(
            "10.0.0.99:27800",
            "missing".to_string()
        ));

        let r = s
            .saved_servers
            .iter()
            .find(|h| h.addr == "10.0.0.1:27800")
            .unwrap();
        let e = s
            .saved_servers
            .iter()
            .find(|h| h.addr == "10.0.0.2:27800")
            .unwrap();
        assert_eq!(r.saved_password.as_deref(), Some("new-pw"));
        assert_eq!(e.saved_password, None);
    }

    #[test]
    fn upsert_saved_server_does_not_overwrite_sync_passwords() {
        let mut s = UiSettings {
            sync_client_password: "sync-client-pw".to_string(),
            ..Default::default()
        };
        s.saved_sync_passwords
            .insert("192.168.1.50:27800".to_string(), "sync-peer-pw".to_string());

        s.upsert_saved_server_in_memory(
            "Host50".to_string(),
            "192.168.1.50:27800".to_string(),
            true,
            Some("screen-peer-pw".to_string()),
            1,
        );

        assert_eq!(s.sync_client_password, "sync-client-pw");
        assert_eq!(
            s.saved_sync_passwords.get("192.168.1.50:27800").map(String::as_str),
            Some("sync-peer-pw")
        );
        assert_eq!(
            s.saved_servers[0].saved_password.as_deref(),
            Some("screen-peer-pw")
        );
    }

    #[test]
    fn save_and_load_encrypts_all_passwords_with_dpapi_on_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ui_settings.json");

        let mut s = UiSettings {
            server_password: "scr-secret-1".to_string(),
            sync_server_password: "sync-srv-secret-2".to_string(),
            sync_client_password: "sync-cli-secret-3".to_string(),
            ..Default::default()
        };
        s.saved_sync_passwords
            .insert("10.0.0.1:27800".to_string(), "sync-peer-secret-4".to_string());
        s.upsert_saved_server_in_memory(
            "Box".to_string(),
            "10.0.0.2:27800".to_string(),
            true,
            Some("saved-srv-secret-5".to_string()),
            1,
        );
        s.save_to_path(&path);

        let disk = fs::read_to_string(&path).unwrap();
        for secret in [
            "scr-secret-1",
            "sync-srv-secret-2",
            "sync-cli-secret-3",
            "sync-peer-secret-4",
            "saved-srv-secret-5",
        ] {
            assert!(!disk.contains(secret), "plaintext secret leaked on disk: {secret}");
        }
        assert!(disk.contains("dpapi:u1:"));

        let loaded = UiSettings::load_from_path(&path);
        assert_eq!(loaded.server_password, "scr-secret-1");
        assert_eq!(loaded.sync_server_password, "sync-srv-secret-2");
        assert_eq!(loaded.sync_client_password, "sync-cli-secret-3");
        assert_eq!(
            loaded.saved_sync_passwords.get("10.0.0.1:27800").map(String::as_str),
            Some("sync-peer-secret-4")
        );
        assert_eq!(
            loaded.saved_servers[0].saved_password.as_deref(),
            Some("saved-srv-secret-5")
        );
    }

    #[test]
    fn corrupt_settings_json_preserves_bak_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ui_settings.json");
        let bak_path = tmp.path().join("ui_settings.json.bak");
        let bad = br#"{"server_password": broken json"#;
        fs::write(&path, bad).unwrap();

        let loaded = UiSettings::load_from_path(&path);
        assert_eq!(loaded.server_password, "zerocast");
        assert_eq!(fs::read(&bak_path).unwrap(), bad);
        assert_eq!(fs::read(&path).unwrap(), bad);
    }

    #[test]
    fn legacy_plaintext_settings_loads_and_upgrades_to_dpapi() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ui_settings.json");
        let legacy = r#"{
            "server_password": "plain-old-screen-pw",
            "sync_server_password": "plain-old-sync-pw"
        }"#;
        fs::write(&path, legacy).unwrap();

        let loaded = UiSettings::load_from_path(&path);
        assert_eq!(loaded.server_password, "plain-old-screen-pw");
        assert_eq!(loaded.sync_server_password, "plain-old-sync-pw");

        loaded.save_to_path(&path);
        let disk = fs::read_to_string(&path).unwrap();
        assert!(!disk.contains("plain-old-screen-pw"));
        assert!(!disk.contains("plain-old-sync-pw"));
        assert!(disk.contains("dpapi:u1:"));
    }

    #[test]
    fn dpapi_decrypt_failure_backs_up_raw_file_warns_and_rotates_server_passwords() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ui_settings.json");
        let bak_path = tmp.path().join("ui_settings.json.bak");
        let bad = br#"{
            "server_password": "dpapi:u1:deadbeef",
            "sync_server_password": "dpapi:u1:cafebabe"
        }"#;
        fs::write(&path, bad).unwrap();

        let loaded = UiSettings::load_from_path(&path);
        assert_eq!(fs::read(&bak_path).unwrap(), bad);
        assert!(loaded.secret_load_warning.is_some());
        assert!(!loaded.server_password.is_empty() && loaded.server_password != "zerocast");
        assert!(
            !loaded.sync_server_password.is_empty() && loaded.sync_server_password != "zerocast"
        );
    }
}
