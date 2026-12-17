use std::{
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use zerocast_net::HostIdentity;
use zerocast_protocol::{DEFAULT_QUIC_PORT, DEFAULT_UDP_PORT, VideoCodec};

use crate::i18n::Language;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedHost {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub language: Language,
    pub theme_mode: ThemeMode,
    pub manual_addr: String,
    pub password: String,
    pub host_password: String,
    pub host_quic_port: u16,
    pub host_udp_port: u16,
    pub codec: VideoCodec,
    pub target_fps: u32,
    pub target_bitrate_mbps: u32,
    pub fec_parity: u8,
    pub audio_enabled: bool,
    pub vsync: bool,
    pub auto_reconnect: bool,
    #[serde(default)]
    pub saved_hosts: Vec<SavedHost>,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            language: Language::Vi,
            theme_mode: ThemeMode::Dark,
            manual_addr: format!("127.0.0.1:{DEFAULT_QUIC_PORT}"),
            password: "zerocast".to_string(),
            host_password: "zerocast".to_string(),
            host_quic_port: DEFAULT_QUIC_PORT,
            host_udp_port: DEFAULT_UDP_PORT,
            codec: VideoCodec::H264,
            target_fps: 60,
            target_bitrate_mbps: 25,
            fec_parity: 1,
            audio_enabled: true,
            vsync: false,
            auto_reconnect: true,
            saved_hosts: Vec::new(),
        }
    }
}

impl UiSettings {
    pub fn upsert_saved_host(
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
        if let Some(existing) = self.saved_hosts.iter_mut().find(|h| h.addr == addr_norm) {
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
            self.saved_hosts.push(SavedHost {
                name,
                addr: addr_norm,
                remember_password,
                saved_password: if remember_password { password } else { None },
                monitors,
                last_connected_unix: now,
            });
        }
        self.saved_hosts
            .sort_by_key(|a| std::cmp::Reverse(a.last_connected_unix));
        self.save();
    }

    pub fn remove_saved_host(&mut self, addr: &str) {
        let addr_norm = addr.trim();
        self.saved_hosts.retain(|h| h.addr != addr_norm);
        self.save();
    }
    pub fn settings_path() -> Option<PathBuf> {
        HostIdentity::default_config_dir()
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
