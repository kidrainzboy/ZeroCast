use std::{
    net::SocketAddr,
    path::PathBuf,
    time::{Duration, Instant},
};

use egui::{Align, CornerRadius, Margin, Stroke, TextWrapMode};
use shadcn_egui::components::alert::{Alert, AlertVariant, alert_action};
use shadcn_egui::components::badge::{Badge, BadgeVariant};
use shadcn_egui::components::button::{Button, ButtonSize, ButtonVariant};
use shadcn_egui::components::card::{Card, card_description, card_header, card_title};
use shadcn_egui::components::field::{Field, FieldGroup, field_description};
use shadcn_egui::components::icon::{Glyph, IconView};
use shadcn_egui::components::input::Input;
use shadcn_egui::components::item::{Item, ItemGroup, ItemSize, ItemVariant, item_separator};
use shadcn_egui::components::kbd::{KbdGroup, kbd};
use shadcn_egui::components::label::label;
use shadcn_egui::components::progress::Progress;
use shadcn_egui::components::scroll_area::ScrollArea;
use shadcn_egui::components::select::Select;
use shadcn_egui::components::separator::separator;
use shadcn_egui::components::slider::Slider;
use shadcn_egui::components::spinner::Spinner;
use shadcn_egui::components::switch::Switch;
use shadcn_egui::components::text::TextLook;
use shadcn_egui::components::tooltip::tooltip;
use shadcn_egui::icons::lucide;
use shadcn_egui::style::{Paint, Prop, Recipe, Role, State, TextSize};
use shadcn_egui::{Theme, layout};
use winit::keyboard::{KeyCode, PhysicalKey};
use zerocast_net::HostIdentity;
use zerocast_protocol::{InputEventPayload, IpcRequest, StreamConfig, VideoCodec};

use crate::i18n::{Language, tr};
use crate::session::{
    ConnectRequest, ConnectionState, SessionBridge, detect_local_lan_ip,
    install_obs_plugin_from_app, obs_plugin_installed_path,
};
use crate::settings::{ThemeMode, UiSettings};
use crate::theme::{BADGE_SUCCESS, BADGE_WARNING, DANGER_OUTLINE, apply_theme_mode};

const PAGE_PADDING: i8 = 24; // p-6
const SIDEBAR_PADDING: i8 = 16; // p-4
const SIDEBAR_WIDTH: f32 = 232.0; // w-58
const SECTION_GAP: f32 = 16.0; // gap-4
const CARD_GAP: f32 = 12.0; // gap-3
const ITEM_GAP: f32 = 8.0; // gap-2
const COMPACT_GAP: f32 = 4.0; // gap-1
const HUD_HEIGHT_MARGIN_X: i8 = 12;
const HUD_HEIGHT_MARGIN_Y: i8 = 6;
const TOAST_OFFSET: f32 = 16.0; // bottom-4 right-4
const TOAST_WIDTH: f32 = 300.0;
const RECONNECT_CARD_MAX_W: f32 = 420.0;
const MONO_FIELD_W: f32 = 320.0;
const PORT_FIELD_W: f32 = 120.0;
const SELECT_W: f32 = 240.0;
const ICON_TITLE_PX: f32 = 20.0; // size-5
const SPINNER_LG_PX: f32 = 24.0; // size-6

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashboardTab {
    RemoteDesktop,
    HostMode,
    FilesAndSync,
    ObsPlugin,
    Settings,
}

#[derive(Default)]
pub struct UiFrameActions {
    pub toggle_mouse_lock: Option<bool>,
    pub new_language: Option<Language>,
}

pub struct AppUiState {
    pub active_tab: DashboardTab,
    pub settings: UiSettings,
    pub show_hud: bool,
    pub mouse_locked: bool,
    pub show_connect_password: bool,
    pub show_host_password: bool,
    pub adhoc_file_path: String,
    pub sync_folder_id: String,
    pub sync_root_dir: String,
    pub sync_mode_idx: usize,
    pub sync_peer_addr: String,
    pub host_quic_port_str: String,
    pub host_udp_port_str: String,
    pub copied_lan_until: Option<Instant>,
    pub obs_install_feedback: Option<(bool, String)>,
    pub lan_ip_cached: String,
}

impl Default for AppUiState {
    fn default() -> Self {
        let settings = UiSettings::load();
        let sync_peer_addr = settings.manual_addr.clone();
        let host_quic_port_str = settings.host_quic_port.to_string();
        let host_udp_port_str = settings.host_udp_port.to_string();
        Self {
            active_tab: DashboardTab::RemoteDesktop,
            settings,
            show_hud: true,
            mouse_locked: false,
            show_connect_password: false,
            show_host_password: false,
            adhoc_file_path: String::new(),
            sync_folder_id: "default-sync".to_string(),
            sync_root_dir: String::new(),
            sync_mode_idx: 0,
            sync_peer_addr,
            host_quic_port_str,
            host_udp_port_str,
            copied_lan_until: None,
            obs_install_feedback: None,
            lan_ip_cached: detect_local_lan_ip(),
        }
    }
}

impl AppUiState {
    pub fn draw(&mut self, ui: &mut egui::Ui, bridge: &SessionBridge) -> UiFrameActions {
        let mut actions = UiFrameActions::default();
        let conn_state = bridge.state.read().clone();

        match &conn_state {
            ConnectionState::Connected { host_name } => {
                self.draw_connected_hud(ui, bridge, host_name, &mut actions);
            }
            ConnectionState::Reconnecting {
                host_name,
                attempt,
                last_error,
            } => {
                self.draw_reconnecting_overlay(ui, bridge, host_name, *attempt, last_error);
            }
            _ => {
                self.draw_dashboard_shell(ui, bridge, &conn_state, &mut actions);
            }
        }

        actions
    }

    fn draw_connected_hud(
        &mut self,
        ui: &mut egui::Ui,
        bridge: &SessionBridge,
        host_name: &str,
        actions: &mut UiFrameActions,
    ) {
        let s = tr(self.settings.language);
        let t = Theme::current(ui.ctx());
        let p = t.palette();

        if self.show_hud {
            let metrics = bridge.metrics.read().clone();
            egui::Panel::top("zerocast_hud")
                .frame(
                    egui::Frame::NONE
                        .fill(p.card)
                        .stroke(Stroke::new(t.metrics.border, p.border))
                        .inner_margin(Margin::symmetric(HUD_HEIGHT_MARGIN_X, HUD_HEIGHT_MARGIN_Y)),
                )
                .show(ui, |ui| {
                    layout::space_between(
                        ui,
                        |ui| {
                            layout::row(ui, ITEM_GAP, |ui| {
                                ui.add(IconView::new(&lucide::CAST).color(p.primary));
                                card_title(ui, &format!("ZeroCast • {host_name}"));
                                ui.add(
                                    Badge::new(format!(
                                        "{}x{} • {:.1} FPS • RTT {:.2} ms • Dec {:.2} ms",
                                        metrics.width,
                                        metrics.height,
                                        metrics.fps,
                                        metrics.rtt_ms,
                                        metrics.decode_ms
                                    ))
                                    .variant(BadgeVariant::Secondary),
                                );

                                if metrics.monitors.len() > 1 {
                                    ui.add(
                                        shadcn_egui::components::separator::Separator::new()
                                            .vertical(),
                                    );
                                    for mon in &metrics.monitors {
                                        let selected = mon.index == metrics.active_monitor;
                                        let variant = if selected {
                                            ButtonVariant::Secondary
                                        } else {
                                            ButtonVariant::Ghost
                                        };
                                        if ui
                                            .add(
                                                Button::new(format!(
                                                    "{} {}",
                                                    s.monitor_prefix,
                                                    mon.index + 1
                                                ))
                                                .variant(variant)
                                                .size(ButtonSize::Sm),
                                            )
                                            .clicked()
                                        {
                                            bridge.switch_monitor(mon.index);
                                        }
                                    }
                                }
                            });
                        },
                        |ui| {
                            layout::row(ui, ITEM_GAP, |ui| {
                                let lock_lbl = if self.mouse_locked {
                                    s.hud_unlock_mouse
                                } else {
                                    s.hud_lock_mouse
                                };
                                let lock_icon = if self.mouse_locked {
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
                                    actions.toggle_mouse_lock = Some(!self.mouse_locked);
                                }

                                let vsync_lbl = label(ui, s.hud_vsync);
                                let vsync_sw = ui
                                    .add(Switch::new(&mut self.settings.vsync))
                                    .labelled_by(vsync_lbl.id);
                                if vsync_sw.changed() {
                                    self.settings.save();
                                }

                                let hide_resp = ui.add(
                                    Button::new(s.hud_hide)
                                        .icon(lucide::EYE_OFF)
                                        .variant(ButtonVariant::Ghost)
                                        .size(ButtonSize::Sm),
                                );
                                tooltip(hide_resp.clone(), "Ctrl + Alt + H");
                                if hide_resp.clicked() {
                                    self.show_hud = false;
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
                                    bridge.disconnect();
                                }
                            });
                        },
                    );
                });
        }

        // Floating transfer toast when files are dropped onto the remote viewport.
        let active_tx: Vec<_> = bridge
            .transfers
            .read()
            .iter()
            .filter(|t| !t.done || t.error.is_some())
            .cloned()
            .collect();
        if !active_tx.is_empty() {
            egui::Area::new(egui::Id::unique("zc_viewport_transfers"))
                .anchor(egui::Align2::RIGHT_BOTTOM, [-TOAST_OFFSET, -TOAST_OFFSET])
                .show(ui.ctx(), |ui| {
                    ui.set_width(TOAST_WIDTH);
                    Card::new().show(ui, |ui| {
                        layout::vstack(ui, ITEM_GAP, |ui| {
                            card_title(ui, s.hud_transfers_title);
                            for tx in active_tx {
                                let frac = if tx.total_bytes > 0 {
                                    (tx.transferred_bytes as f32 / tx.total_bytes as f32)
                                        .clamp(0.0, 1.0)
                                } else {
                                    1.0
                                };
                                layout::vstack(ui, COMPACT_GAP, |ui| {
                                    label(ui, &tx.file_name);
                                    if let Some(err) = &tx.error {
                                        muted_or_destructive_text(ui, err, true);
                                    } else {
                                        ui.add(Progress::new(frac));
                                    }
                                });
                            }
                        });
                    });
                });
        }
    }

    fn draw_reconnecting_overlay(
        &mut self,
        ui: &mut egui::Ui,
        bridge: &SessionBridge,
        host_name: &str,
        attempt: u32,
        last_error: &str,
    ) {
        let s = tr(self.settings.language);
        let t = Theme::current(ui.ctx());
        let p = t.palette();

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(p.background))
            .show(ui, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.set_max_width(RECONNECT_CARD_MAX_W);
                    Card::new().show(ui, |ui| {
                        layout::vstack(ui, CARD_GAP, |ui| {
                            layout::row(ui, CARD_GAP, |ui| {
                                ui.add(Spinner::new().size(SPINNER_LG_PX));
                                layout::vstack(ui, COMPACT_GAP, |ui| {
                                    card_title(ui, s.reconnecting_title);
                                    card_description(
                                        ui,
                                        &format!(
                                            "{host_name} • {} #{attempt}",
                                            s.reconnecting_attempt
                                        ),
                                    );
                                });
                            });
                            muted_or_destructive_text(ui, last_error, false);
                            layout::space_between(
                                ui,
                                |_| {},
                                |ui| {
                                    if ui
                                        .add(
                                            Button::new(s.cancel_btn)
                                                .variant(ButtonVariant::Outline),
                                        )
                                        .clicked()
                                    {
                                        bridge.disconnect();
                                    }
                                },
                            );
                        });
                    });
                });
            });
    }

    fn draw_dashboard_shell(
        &mut self,
        ui: &mut egui::Ui,
        bridge: &SessionBridge,
        conn_state: &ConnectionState,
        actions: &mut UiFrameActions,
    ) {
        let s = tr(self.settings.language);
        let t = Theme::current(ui.ctx());
        let p = t.palette();

        egui::Panel::left("zc_sidebar")
            .resizable(false)
            .exact_size(SIDEBAR_WIDTH)
            .frame(
                egui::Frame::new()
                    .fill(p.card)
                    .stroke(Stroke::new(t.metrics.border, p.border))
                    .inner_margin(Margin::same(SIDEBAR_PADDING)),
            )
            .show(ui, |ui| {
                layout::vstack(ui, SECTION_GAP, |ui| {
                    // Brand header
                    layout::space_between(
                        ui,
                        |ui| {
                            layout::row(ui, ITEM_GAP, |ui| {
                                ui.add(
                                    IconView::new(&lucide::CAST)
                                        .size(ICON_TITLE_PX)
                                        .color(p.primary),
                                );
                                card_title(ui, "ZeroCast");
                            });
                        },
                        |ui| {
                            ui.add(Badge::new("v0.1.0").variant(BadgeVariant::Secondary));
                        },
                    );

                    separator(ui);

                    // Primary navigation
                    ui.with_layout(egui::Layout::top_down_justified(Align::Min), |ui| {
                        ui.spacing_mut().item_spacing.y = COMPACT_GAP;
                        let nav_items = [
                            (DashboardTab::RemoteDesktop, lucide::MONITOR, s.nav_remote),
                            (DashboardTab::HostMode, lucide::RADIO, s.nav_host),
                            (DashboardTab::FilesAndSync, lucide::FOLDER_SYNC, s.nav_files),
                            (DashboardTab::ObsPlugin, lucide::CLAPPERBOARD, s.nav_obs),
                            (DashboardTab::Settings, lucide::SETTINGS, s.nav_settings),
                        ];
                        for (tab, icon, text) in nav_items {
                            let active = self.active_tab == tab;
                            let variant = if active {
                                ButtonVariant::Secondary
                            } else {
                                ButtonVariant::Ghost
                            };
                            if ui.add(Button::new(text).icon(icon).variant(variant)).clicked() {
                                self.active_tab = tab;
                                if matches!(
                                    tab,
                                    DashboardTab::HostMode | DashboardTab::FilesAndSync
                                ) {
                                    bridge.refresh_ipc();
                                }
                            }
                        }
                    });

                    separator(ui);

                    // Status + quick toggles
                    let daemon_online = bridge.daemon_info.read().online;
                    let status_badge = if daemon_online {
                        Badge::new(s.host_online_badge)
                            .icon(lucide::RADIO)
                            .variant(BADGE_SUCCESS)
                    } else {
                        Badge::new(s.host_offline_badge)
                            .icon(lucide::RADIO)
                            .variant(BadgeVariant::Outline)
                    };
                    ui.add(status_badge);

                    layout::row(ui, ITEM_GAP, |ui| {
                        let lang_btn = ui.add(
                            Button::new(self.settings.language.code())
                                .icon(lucide::LANGUAGES)
                                .variant(ButtonVariant::Outline)
                                .size(ButtonSize::Sm),
                        );
                        tooltip(lang_btn.clone(), s.toggle_lang_tooltip);
                        if lang_btn.clicked() {
                            let next = self.settings.language.toggle();
                            self.settings.language = next;
                            self.settings.save();
                            actions.new_language = Some(next);
                        }

                        let is_dark = ui.ctx().theme() == egui::Theme::Dark;
                        let theme_icon = if is_dark { lucide::SUN } else { lucide::MOON };
                        let theme_btn = ui.add(
                            Button::new(s.toggle_theme_tooltip)
                                .icon(theme_icon)
                                .variant(ButtonVariant::Outline)
                                .size(ButtonSize::IconSm),
                        );
                        tooltip(theme_btn.clone(), s.toggle_theme_tooltip);
                        if theme_btn.clicked() {
                            let next_mode = if is_dark {
                                ThemeMode::Light
                            } else {
                                ThemeMode::Dark
                            };
                            self.settings.theme_mode = next_mode;
                            self.settings.save();
                            apply_theme_mode(ui.ctx(), next_mode);
                        }
                    });

                    muted_or_destructive_text(ui, s.app_subtitle, false);
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(p.background)
                    .inner_margin(Margin::same(PAGE_PADDING)),
            )
            .show(ui, |ui| {
                ScrollArea::vertical().show(ui, |ui| {
                    match self.active_tab {
                        DashboardTab::RemoteDesktop => {
                            self.draw_remote_desktop_tab(ui, bridge, conn_state);
                        }
                        DashboardTab::HostMode => {
                            self.draw_host_tab(ui, bridge);
                        }
                        DashboardTab::FilesAndSync => {
                            self.draw_files_sync_tab(ui, bridge);
                        }
                        DashboardTab::ObsPlugin => {
                            self.draw_obs_tab(ui);
                        }
                        DashboardTab::Settings => {
                            self.draw_settings_tab(ui, actions);
                        }
                    }
                });
            });
    }

    fn draw_remote_desktop_tab(
        &mut self,
        ui: &mut egui::Ui,
        bridge: &SessionBridge,
        conn_state: &ConnectionState,
    ) {
        let s = tr(self.settings.language);
        layout::vstack(ui, SECTION_GAP, |ui| {
            page_header(ui, s.remote_title, s.remote_desc);

            if let ConnectionState::Error(msg) = conn_state {
                ui.add(
                    Alert::new()
                        .variant(AlertVariant::Destructive)
                        .icon(lucide::CIRCLE_ALERT)
                        .title(s.err_prefix)
                        .description(msg),
                );
            } else if matches!(conn_state, ConnectionState::Connecting) {
                Alert::new()
                    .title(s.connecting_title)
                    .description(s.connecting_desc)
                    .show(ui, |ui| {
                        alert_action(ui, |ui| {
                            if ui
                                .add(Button::new(s.cancel_btn).size(ButtonSize::Xs))
                                .clicked()
                            {
                                bridge.disconnect();
                            }
                        });
                    });
            }

            // Card 1: mDNS LAN discovery
            Card::new().show(ui, |ui| {
                layout::vstack(ui, CARD_GAP, |ui| {
                    card_header(ui, s.discovered_title, s.discovered_desc);
                    let hosts = bridge.discovered.read().clone();
                    if hosts.is_empty() {
                        layout::row(ui, ITEM_GAP, |ui| {
                            ui.add(Spinner::new());
                            muted_or_destructive_text(ui, s.scanning_mdns, false);
                        });
                    } else {
                        ItemGroup::new().variant(ItemVariant::Outline).show(ui, |ui| {
                            for (idx, host) in hosts.iter().enumerate() {
                                if idx > 0 {
                                    item_separator(ui);
                                }
                                let ip_str = host
                                    .addresses
                                    .first()
                                    .map(|a| format!("{a}:{}", host.port))
                                    .unwrap_or_default();
                                let desc = format!(
                                    "{ip_str} • {} {} • fp:{}",
                                    host.monitors, s.monitors_suffix, host.cert_fp_prefix
                                );
                                Item::new()
                                    .size(ItemSize::Sm)
                                    .icon(lucide::LAPTOP)
                                    .title(&host.host_name)
                                    .description(desc)
                                    .show(ui, |ui| {
                                        if !ip_str.is_empty() {
                                            if ui
                                                .add(
                                                    Button::new(s.select_btn)
                                                        .variant(ButtonVariant::Outline)
                                                        .size(ButtonSize::Sm),
                                                )
                                                .clicked()
                                            {
                                                self.settings.manual_addr = ip_str.clone();
                                                self.sync_peer_addr = ip_str.clone();
                                                self.settings.save();
                                            }
                                            if ui
                                                .add(
                                                    Button::new(s.connect_btn)
                                                        .icon(lucide::PLUG)
                                                        .size(ButtonSize::Sm),
                                                )
                                                .clicked()
                                            {
                                                self.settings.manual_addr = ip_str.clone();
                                                self.sync_peer_addr = ip_str;
                                                self.settings.save();
                                                self.trigger_connect(bridge);
                                            }
                                        }
                                    });
                            }
                        });
                    }
                });
            });

            // Card 2: Connection & Stream Settings
            let connecting = matches!(conn_state, ConnectionState::Connecting);
            let mut do_connect = false;
            Card::new()
                .footer(|ui| {
                    layout::space_between(
                        ui,
                        |_| {},
                        |ui| {
                            let btn = if connecting {
                                Button::new(s.connecting_title).icon(Glyph::Spinner)
                            } else {
                                Button::new(s.connect_btn).icon(lucide::PLUG)
                            };
                            if ui.add_enabled(!connecting, btn).clicked() {
                                do_connect = true;
                            }
                        },
                    );
                })
                .show(ui, |ui| {
                    layout::vstack(ui, CARD_GAP, |ui| {
                        card_header(ui, s.connect_settings_title, s.connect_settings_desc);
                        separator(ui);
                        FieldGroup::new().show(ui, |ui| {
                            let mut changed = false;

                            Field::new()
                                .horizontal()
                                .label(s.host_addr_label)
                                .show(ui, |ui| {
                                    if ui
                                        .add(
                                            Input::new(&mut self.settings.manual_addr)
                                                .monospace(true)
                                                .max_width(MONO_FIELD_W)
                                                .hint(s.host_addr_hint),
                                        )
                                        .changed()
                                    {
                                        changed = true;
                                    }
                                });

                            Field::new()
                                .horizontal()
                                .label(s.password_label)
                                .show(ui, |ui| {
                                    layout::row(ui, ITEM_GAP, |ui| {
                                        if ui
                                            .add(
                                                Input::new(&mut self.settings.password)
                                                    .password(!self.show_connect_password)
                                                    .max_width(MONO_FIELD_W)
                                                    .hint(s.password_hint),
                                            )
                                            .changed()
                                        {
                                            changed = true;
                                        }
                                        let eye_icon = if self.show_connect_password {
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
                                            self.show_connect_password =
                                                !self.show_connect_password;
                                        }
                                    });
                                });

                            let mut codec_idx = match self.settings.codec {
                                VideoCodec::H264 => 0,
                                VideoCodec::Hevc => 1,
                            };
                            Field::new().horizontal().label(s.codec_label).show(ui, |ui| {
                                if ui
                                    .add(
                                        Select::new(
                                            "zc_codec",
                                            &mut codec_idx,
                                            &["H.264 (Low Latency)", "HEVC / H.265"],
                                        )
                                        .width(SELECT_W),
                                    )
                                    .changed()
                                {
                                    self.settings.codec = if codec_idx == 1 {
                                        VideoCodec::Hevc
                                    } else {
                                        VideoCodec::H264
                                    };
                                    changed = true;
                                }
                            });

                            let mut fps_idx = match self.settings.target_fps {
                                120 => 1,
                                144 => 2,
                                _ => 0,
                            };
                            Field::new().horizontal().label(s.fps_label).show(ui, |ui| {
                                if ui
                                    .add(
                                        Select::new(
                                            "zc_fps",
                                            &mut fps_idx,
                                            &["60 FPS", "120 FPS", "144 FPS"],
                                        )
                                        .width(SELECT_W),
                                    )
                                    .changed()
                                {
                                    self.settings.target_fps = match fps_idx {
                                        1 => 120,
                                        2 => 144,
                                        _ => 60,
                                    };
                                    changed = true;
                                }
                            });

                            let mut fec_idx = (self.settings.fec_parity as usize).min(2);
                            Field::new().horizontal().label(s.fec_label).show(ui, |ui| {
                                if ui
                                    .add(
                                        Select::new(
                                            "zc_fec",
                                            &mut fec_idx,
                                            &[s.fec_lan, s.fec_balanced, s.fec_wifi],
                                        )
                                        .width(SELECT_W),
                                    )
                                    .changed()
                                {
                                    self.settings.fec_parity = fec_idx as u8;
                                    changed = true;
                                }
                            });

                            let mut bitrate_f = self.settings.target_bitrate_mbps as f32;
                            Field::new()
                                .horizontal()
                                .label(s.bitrate_label)
                                .show(ui, |ui| {
                                    layout::row(ui, ITEM_GAP, |ui| {
                                        if ui
                                            .add(
                                                Slider::new(&mut bitrate_f, 5.0..=100.0)
                                                    .step(1.0)
                                                    .label(s.bitrate_label),
                                            )
                                            .changed()
                                        {
                                            self.settings.target_bitrate_mbps =
                                                bitrate_f.round() as u32;
                                            changed = true;
                                        }
                                        ui.add(
                                            Badge::new(format!(
                                                "{} Mbps",
                                                self.settings.target_bitrate_mbps
                                            ))
                                            .variant(BadgeVariant::Secondary),
                                        );
                                    });
                                });

                            Field::new()
                                .horizontal()
                                .label(s.audio_label)
                                .description(s.audio_desc)
                                .show(ui, |ui| {
                                    if ui
                                        .add(Switch::new(&mut self.settings.audio_enabled))
                                        .changed()
                                    {
                                        changed = true;
                                    }
                                });

                            Field::new()
                                .horizontal()
                                .label(s.vsync_label)
                                .description(s.vsync_desc)
                                .show(ui, |ui| {
                                    if ui.add(Switch::new(&mut self.settings.vsync)).changed() {
                                        changed = true;
                                    }
                                });

                            Field::new()
                                .horizontal()
                                .label(s.auto_reconnect_label)
                                .description(s.auto_reconnect_desc)
                                .show(ui, |ui| {
                                    if ui
                                        .add(Switch::new(&mut self.settings.auto_reconnect))
                                        .changed()
                                    {
                                        changed = true;
                                    }
                                });

                            if changed {
                                self.settings.save();
                            }
                        });
                    });
                });
            if do_connect {
                self.trigger_connect(bridge);
            }
        });
    }

    fn trigger_connect(&self, bridge: &SessionBridge) {
        let s = tr(self.settings.language);
        match self.settings.manual_addr.trim().parse::<SocketAddr>() {
            Ok(addr) => {
                bridge.connect(ConnectRequest {
                    addr,
                    host_key: addr.to_string(),
                    password: self.settings.password.clone(),
                    config: StreamConfig {
                        monitor_index: 0,
                        codec: self.settings.codec,
                        target_bitrate_kbps: self.settings.target_bitrate_mbps * 1000,
                        target_fps: self.settings.target_fps,
                        fec_parity_packets: self.settings.fec_parity,
                        audio_enabled: self.settings.audio_enabled,
                    },
                    auto_reconnect: self.settings.auto_reconnect,
                });
            }
            Err(err) => {
                *bridge.state.write() =
                    ConnectionState::Error(format!("{}: {err}", s.err_invalid_addr));
            }
        }
    }

    fn draw_host_tab(&mut self, ui: &mut egui::Ui, bridge: &SessionBridge) {
        let s = tr(self.settings.language);
        let d = bridge.daemon_info.read().clone();

        let mut do_refresh = false;
        let mut do_start_host = false;
        let mut do_stop_host = false;

        layout::vstack(ui, SECTION_GAP, |ui| {
            page_header(ui, s.host_title, s.host_desc);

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
                            if d.online {
                                if ui
                                    .add(
                                        Button::new(s.stop_host_btn)
                                            .icon(lucide::SQUARE)
                                            .variant(DANGER_OUTLINE),
                                    )
                                    .clicked()
                                {
                                    do_stop_host = true;
                                }
                            } else if ui
                                .add(Button::new(s.start_host_btn).icon(lucide::PLAY))
                                .clicked()
                            {
                                do_start_host = true;
                            }
                        },
                    );
                })
                .show(ui, |ui| {
                    layout::vstack(ui, CARD_GAP, |ui| {
                        layout::space_between(
                            ui,
                            |ui| {
                                layout::vstack(ui, COMPACT_GAP, |ui| {
                                    card_title(ui, s.host_status_card_title);
                                    card_description(ui, s.host_status_card_desc);
                                });
                            },
                            |ui| {
                                if d.online {
                                    ui.add(
                                        Badge::new(s.host_running_label)
                                            .icon(lucide::WIFI)
                                            .variant(BADGE_SUCCESS),
                                    );
                                } else {
                                    ui.add(
                                        Badge::new(s.host_stopped_label)
                                            .variant(BadgeVariant::Outline),
                                    );
                                }
                            },
                        );

                        separator(ui);

                        let port = if d.online {
                            d.quic_port
                        } else {
                            self.settings.host_quic_port
                        };
                        let lan_addr = format!("{}:{port}", self.lan_ip_cached);
                        let recently_copied = self
                            .copied_lan_until
                            .is_some_and(|t| t > Instant::now());

                        Field::new()
                            .horizontal()
                            .label(s.lan_address_label)
                            .show(ui, |ui| {
                                layout::row(ui, ITEM_GAP, |ui| {
                                    ui.add(
                                        Badge::new(&lan_addr).variant(BadgeVariant::Secondary),
                                    );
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
                                        ui.ctx().copy_text(lan_addr);
                                        self.copied_lan_until =
                                            Some(Instant::now() + Duration::from_secs(2));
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
                            layout::row(ui, CARD_GAP, |ui| {
                                if !d.host_name.is_empty() {
                                    ui.add(
                                        Badge::new(&d.host_name).variant(BadgeVariant::Secondary),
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
                            });
                        }
                    });
                });

            Card::new().show(ui, |ui| {
                layout::vstack(ui, CARD_GAP, |ui| {
                    card_header(ui, s.host_config_title, s.host_config_desc);
                    separator(ui);
                    FieldGroup::new().show(ui, |ui| {
                        Field::new()
                            .horizontal()
                            .label(s.host_password_label)
                            .show(ui, |ui| {
                                layout::row(ui, ITEM_GAP, |ui| {
                                    if ui
                                        .add(
                                            Input::new(&mut self.settings.host_password)
                                                .password(!self.show_host_password)
                                                .max_width(MONO_FIELD_W),
                                        )
                                        .changed()
                                    {
                                        self.settings.save();
                                    }
                                    let eye_icon = if self.show_host_password {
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
                                        self.show_host_password = !self.show_host_password;
                                    }
                                });
                            });

                        Field::new()
                            .horizontal()
                            .label(s.quic_port_label)
                            .show(ui, |ui| {
                                ui.add(
                                    Input::new(&mut self.host_quic_port_str)
                                        .monospace(true)
                                        .max_width(PORT_FIELD_W),
                                );
                            });

                        Field::new()
                            .horizontal()
                            .label(s.udp_port_label)
                            .show(ui, |ui| {
                                ui.add(
                                    Input::new(&mut self.host_udp_port_str)
                                        .monospace(true)
                                        .max_width(PORT_FIELD_W),
                                );
                            });
                    });
                });
            });

            ui.add(
                Alert::new()
                    .icon(lucide::CIRCLE_ALERT)
                    .title(s.service_tip_title)
                    .description(s.service_tip_desc),
            );
        });

        if do_refresh {
            self.lan_ip_cached = detect_local_lan_ip();
            bridge.refresh_ipc();
        }
        if do_stop_host {
            bridge.stop_local_host();
        }
        if do_start_host {
            let qp = self
                .host_quic_port_str
                .trim()
                .parse::<u16>()
                .unwrap_or(self.settings.host_quic_port);
            let up = self
                .host_udp_port_str
                .trim()
                .parse::<u16>()
                .unwrap_or(self.settings.host_udp_port);
            self.settings.host_quic_port = qp;
            self.settings.host_udp_port = up;
            self.settings.save();
            bridge.start_local_host(self.settings.host_password.clone(), qp, up);
        }
    }

    fn draw_files_sync_tab(&mut self, ui: &mut egui::Ui, bridge: &SessionBridge) {
        let s = tr(self.settings.language);
        let d = bridge.daemon_info.read().clone();

        layout::vstack(ui, SECTION_GAP, |ui| {
            page_header(ui, s.files_title, s.files_desc);

            if !d.online {
                ui.add(
                    Alert::new()
                        .icon(lucide::CIRCLE_ALERT)
                        .title(s.host_stopped_label)
                        .description(s.daemon_required_alert),
                );
            }

            // Card 1: Ad-Hoc File Transfer
            Card::new().show(ui, |ui| {
                layout::vstack(ui, CARD_GAP, |ui| {
                    card_header(ui, s.adhoc_title, s.adhoc_desc);
                    separator(ui);
                    Field::new().horizontal().label(s.file_path_label).show(ui, |ui| {
                        layout::row(ui, ITEM_GAP, |ui| {
                            ui.add(
                                Input::new(&mut self.adhoc_file_path)
                                    .monospace(true)
                                    .max_width(MONO_FIELD_W)
                                    .hint(s.file_path_hint),
                            );
                            if ui
                                .add(
                                    Button::new(s.browse_btn)
                                        .icon(lucide::FOLDER_OPEN)
                                        .variant(ButtonVariant::Outline),
                                )
                                .clicked()
                                && let Some(picked) = rfd::FileDialog::new().pick_file()
                            {
                                self.adhoc_file_path = picked.display().to_string();
                            }
                            let can_send = d.online && !self.adhoc_file_path.trim().is_empty();
                            if ui
                                .add_enabled(
                                    can_send,
                                    Button::new(s.send_now_btn).icon(lucide::UPLOAD),
                                )
                                .clicked()
                            {
                                bridge.send_ipc(IpcRequest::TriggerAdHocSend {
                                    peer_addr: self.sync_peer_addr.trim().to_string(),
                                    password: self.settings.password.clone(),
                                    file_path: PathBuf::from(self.adhoc_file_path.trim())
                                        .display()
                                        .to_string(),
                                });
                            }
                        });
                    });

                    let tx_list = bridge.transfers.read().clone();
                    if !tx_list.is_empty() {
                        ItemGroup::new().variant(ItemVariant::Outline).show(ui, |ui| {
                            for (idx, t) in tx_list.iter().enumerate() {
                                if idx > 0 {
                                    item_separator(ui);
                                }
                                let frac = if t.total_bytes > 0 {
                                    (t.transferred_bytes as f32 / t.total_bytes as f32)
                                        .clamp(0.0, 1.0)
                                } else {
                                    1.0
                                };
                                Item::new()
                                    .size(ItemSize::Sm)
                                    .icon(lucide::FILE_UP)
                                    .title(&t.file_name)
                                    .show(ui, |ui| {
                                        ui.add(Progress::new(frac).desired_width(140.0));
                                        if let Some(err) = &t.error {
                                            ui.add(
                                                Badge::new(format!("{}: {err}", s.transfer_failed))
                                                    .variant(BadgeVariant::Destructive),
                                            );
                                        } else if t.done {
                                            ui.add(
                                                Badge::new(s.transfer_done).variant(BADGE_SUCCESS),
                                            );
                                        } else {
                                            ui.add(
                                                Badge::new(s.transfer_sending)
                                                    .variant(BadgeVariant::Secondary),
                                            );
                                        }
                                    });
                            }
                        });
                    }
                });
            });

            // Card 2: Continuous Folder Sync
            let can_add_sync = d.online && !self.sync_root_dir.trim().is_empty();
            let mut do_add_sync = false;
            Card::new()
                .footer(|ui| {
                    layout::space_between(
                        ui,
                        |_| {},
                        |ui| {
                            if ui
                                .add_enabled(
                                    can_add_sync,
                                    Button::new(s.register_sync_btn).icon(lucide::FOLDER_SYNC),
                                )
                                .clicked()
                            {
                                do_add_sync = true;
                            }
                        },
                    );
                })
                .show(ui, |ui| {
                    layout::vstack(ui, CARD_GAP, |ui| {
                        card_header(ui, s.folder_sync_title, s.folder_sync_desc);
                        separator(ui);
                        FieldGroup::new().show(ui, |ui| {
                            Field::new()
                                .horizontal()
                                .label(s.folder_id_label)
                                .show(ui, |ui| {
                                    ui.add(
                                        Input::new(&mut self.sync_folder_id)
                                            .monospace(true)
                                            .max_width(MONO_FIELD_W),
                                    );
                                });
                            Field::new()
                                .horizontal()
                                .label(s.local_dir_label)
                                .show(ui, |ui| {
                                    layout::row(ui, ITEM_GAP, |ui| {
                                        ui.add(
                                            Input::new(&mut self.sync_root_dir)
                                                .monospace(true)
                                                .max_width(MONO_FIELD_W)
                                                .hint(s.local_dir_hint),
                                        );
                                        if ui
                                            .add(
                                                Button::new(s.browse_btn)
                                                    .icon(lucide::FOLDER_OPEN)
                                                    .variant(ButtonVariant::Outline),
                                            )
                                            .clicked()
                                            && let Some(dir) = rfd::FileDialog::new().pick_folder()
                                        {
                                            self.sync_root_dir = dir.display().to_string();
                                        }
                                    });
                                });
                            Field::new()
                                .horizontal()
                                .label(s.peer_addr_label)
                                .show(ui, |ui| {
                                    ui.add(
                                        Input::new(&mut self.sync_peer_addr)
                                            .monospace(true)
                                            .max_width(MONO_FIELD_W),
                                    );
                                });
                            Field::new()
                                .horizontal()
                                .label(s.sync_mode_label)
                                .show(ui, |ui| {
                                    ui.add(
                                        Select::new(
                                            "zc_sync_mode",
                                            &mut self.sync_mode_idx,
                                            &[s.sync_two_way, s.sync_send_only, s.sync_recv_only],
                                        )
                                        .width(SELECT_W),
                                    );
                                });
                        });

                        separator(ui);
                        let folders = bridge.sync_folders.read().clone();
                        if folders.is_empty() {
                            muted_or_destructive_text(ui, s.no_sync_folders, false);
                        } else {
                            ItemGroup::new().variant(ItemVariant::Outline).show(ui, |ui| {
                                for (idx, f) in folders.iter().enumerate() {
                                    if idx > 0 {
                                        item_separator(ui);
                                    }
                                    Item::new()
                                        .size(ItemSize::Sm)
                                        .icon(lucide::FOLDER_OPEN)
                                        .title(&f.folder_id)
                                        .description(format!(
                                            "{} ({}) — {} {}",
                                            f.root_dir, f.mode, f.file_count, s.tracked_files_unit
                                        ))
                                        .show(ui, |ui| {
                                            if ui
                                                .add(
                                                    Button::new(s.remove_btn)
                                                        .icon(lucide::TRASH_2)
                                                        .variant(DANGER_OUTLINE)
                                                        .size(ButtonSize::Sm),
                                                )
                                                .clicked()
                                            {
                                                bridge.send_ipc(IpcRequest::RemoveSyncFolder {
                                                    folder_id: f.folder_id.clone(),
                                                });
                                            }
                                        });
                                }
                            });
                        }
                    });
                });
            if do_add_sync {
                let mode_str = match self.sync_mode_idx {
                    1 => "send-only",
                    2 => "receive-only",
                    _ => "two-way",
                };
                bridge.send_ipc(IpcRequest::AddSyncFolder {
                    folder_id: self.sync_folder_id.trim().to_string(),
                    root_dir: self.sync_root_dir.trim().to_string(),
                    mode: mode_str.to_string(),
                    peer_addr: self.sync_peer_addr.trim().to_string(),
                    password: self.settings.password.clone(),
                });
            }
        });
    }

    fn draw_obs_tab(&mut self, ui: &mut egui::Ui) {
        let s = tr(self.settings.language);
        let plugin_path = obs_plugin_installed_path();
        let installed = plugin_path.exists();

        let mut do_install_obs = false;
        layout::vstack(ui, SECTION_GAP, |ui| {
            page_header(ui, s.obs_title, s.obs_desc);

            Card::new()
                .footer(|ui| {
                    layout::space_between(
                        ui,
                        |_| {},
                        |ui| {
                            if ui
                                .add(Button::new(s.obs_install_btn).icon(lucide::CLAPPERBOARD))
                                .clicked()
                            {
                                do_install_obs = true;
                            }
                        },
                    );
                })
                .show(ui, |ui| {
                    layout::vstack(ui, CARD_GAP, |ui| {
                        layout::space_between(
                            ui,
                            |ui| {
                                layout::vstack(ui, COMPACT_GAP, |ui| {
                                    card_title(ui, s.obs_status_title);
                                    card_description(ui, s.obs_status_desc);
                                });
                            },
                            |ui| {
                                if installed {
                                    ui.add(
                                        Badge::new(s.obs_installed_badge)
                                            .icon(lucide::CHECK)
                                            .variant(BADGE_SUCCESS),
                                    );
                                } else {
                                    ui.add(
                                        Badge::new(s.obs_missing_badge)
                                            .variant(BadgeVariant::Outline),
                                    );
                                }
                            },
                        );

                        separator(ui);

                        Field::new()
                            .horizontal()
                            .label(s.obs_plugin_path_label)
                            .show(ui, |ui| {
                                ui.add(
                                    Badge::new(plugin_path.display().to_string())
                                        .variant(BadgeVariant::Secondary),
                                );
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

            Card::new().show(ui, |ui| {
                layout::vstack(ui, CARD_GAP, |ui| {
                    card_header(ui, s.obs_guide_title, s.obs_guide_desc);
                    separator(ui);
                    layout::vstack(ui, ITEM_GAP, |ui| {
                        label(ui, s.obs_step_1);
                        label(ui, s.obs_step_2);
                        label(ui, s.obs_step_3);
                        label(ui, s.obs_step_4);
                    });
                });
            });
        });

        if do_install_obs {
            match install_obs_plugin_from_app() {
                Ok(p) => {
                    self.obs_install_feedback = Some((true, p.display().to_string()));
                }
                Err(err) => {
                    self.obs_install_feedback = Some((false, err));
                }
            }
        }
    }

    fn draw_settings_tab(&mut self, ui: &mut egui::Ui, actions: &mut UiFrameActions) {
        let s = tr(self.settings.language);
        layout::vstack(ui, SECTION_GAP, |ui| {
            page_header(ui, s.settings_title, s.settings_desc);

            Card::new().show(ui, |ui| {
                layout::vstack(ui, CARD_GAP, |ui| {
                    card_header(ui, s.appearance_title, s.appearance_desc);
                    separator(ui);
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
                                        .width(SELECT_W),
                                    )
                                    .changed()
                                {
                                    let next = if lang_idx == 1 {
                                        Language::En
                                    } else {
                                        Language::Vi
                                    };
                                    self.settings.language = next;
                                    self.settings.save();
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
                                    .width(SELECT_W),
                                )
                                .changed()
                            {
                                let next_mode = match theme_idx {
                                    1 => ThemeMode::Light,
                                    2 => ThemeMode::System,
                                    _ => ThemeMode::Dark,
                                };
                                self.settings.theme_mode = next_mode;
                                self.settings.save();
                                apply_theme_mode(ui.ctx(), next_mode);
                            }
                        });
                    });
                });
            });

            Card::new().show(ui, |ui| {
                layout::vstack(ui, CARD_GAP, |ui| {
                    card_header(ui, s.shortcuts_title, s.shortcuts_desc);
                    separator(ui);
                    shortcut_row(ui, s.shortcut_mouse_lock, &["Ctrl", "Alt", "Shift"]);
                    shortcut_row(ui, s.shortcut_toggle_hud, &["Ctrl", "Alt", "H"]);
                });
            });

            Card::new().show(ui, |ui| {
                layout::vstack(ui, CARD_GAP, |ui| {
                    card_header(ui, s.about_title, s.about_desc);
                    separator(ui);
                    let cfg_dir = HostIdentity::default_config_dir()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    Field::new()
                        .horizontal()
                        .label(s.config_dir_label)
                        .show(ui, |ui| {
                            ui.add(Badge::new(cfg_dir).variant(BadgeVariant::Secondary));
                        });
                });
            });
        });
    }
}

fn page_header(ui: &mut egui::Ui, title: &str, desc: &str) {
    layout::vstack(ui, COMPACT_GAP, |ui| {
        card_title(ui, title);
        field_description(ui, desc);
    });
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

/// Keeps `CornerRadius` / `unused` imports clean if needed; helper unused-import guard is avoided.
#[allow(dead_code)]
fn _keep_radius_import_clean(_: CornerRadius) {}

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
