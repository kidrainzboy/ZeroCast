use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use zerocast_net::ServerIdentity;
use zerocast_protocol::{DEFAULT_QUIC_PORT, DEFAULT_UDP_PORT, VideoCodec};

use crate::i18n::Language;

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
    pub password: String,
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
    pub codec: VideoCodec,
    pub target_fps: u32,
    pub target_bitrate_mbps: u32,
    pub fec_parity: u8,
    pub audio_enabled: bool,
    pub vsync: bool,
    pub auto_reconnect: bool,
    #[serde(default)]
    pub saved_servers: Vec<SavedServer>,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            language: Language::Vi,
            theme_mode: ThemeMode::Dark,
            manual_addr: format!("127.0.0.1:{DEFAULT_QUIC_PORT}"),
            password: "zerocast".to_string(),
            server_password: "zerocast".to_string(),
            sync_server_password: default_sync_password(),
            sync_client_password: default_sync_password(),
            saved_sync_passwords: HashMap::new(),
            server_quic_port: DEFAULT_QUIC_PORT,
            server_udp_port: DEFAULT_UDP_PORT,
            server_recv_dir: String::new(),
            sync_auto_start: false,
            codec: VideoCodec::H264,
            target_fps: 60,
            target_bitrate_mbps: 25,
            fec_parity: 1,
            audio_enabled: true,
            vsync: false,
            auto_reconnect: true,
            saved_servers: Vec::new(),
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

    pub fn load() -> Self {
        let Some(path) = Self::settings_path() else {
            return Self::default();
        };
        if let Ok(bytes) = fs::read(&path)
            && let Ok(parsed) = serde_json::from_slice::<Self>(&bytes)
        {
            return parsed;
        }
        Self::default()
    }

    pub fn save(&self) {
        let Some(path) = Self::settings_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(self) {
            let _ = fs::write(path, bytes);
        }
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
        assert_eq!(parsed.password, "remote-only-pw");
        assert_eq!(parsed.server_password, "screen-host-pw");
        assert_eq!(parsed.sync_server_password, "zerocast");
        assert_eq!(parsed.sync_client_password, "zerocast");
        assert!(parsed.saved_sync_passwords.is_empty());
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
}
