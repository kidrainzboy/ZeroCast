#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod brand;
mod daemon_launch;
mod egui_d3d11;
mod i18n;
mod renderer;
mod session;
mod settings;
mod theme;
mod tray;
mod ui;

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tracing::{error, info, warn};
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::{DeviceEvent, DeviceId, ElementState, KeyEvent, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    keyboard::{KeyCode, ModifiersState, PhysicalKey},
    window::{CursorGrabMode, Fullscreen, Window, WindowAttributes, WindowId},
};
use zerocast_input::set_cursor_lock;
use zerocast_media::D3D11Context;
use zerocast_protocol::InputEventPayload;
use zerocast_sync::RemoteDropTarget;

use crate::{
    egui_d3d11::EguiD3D11Painter,
    renderer::D3D11ViewportRenderer,
    session::{
        AppWakeup, ConnectRequest, ConnectionState, RemoteSessionHandle, SessionBridge, SessionId,
    },
    settings::ServerStreamSettings,
    tray::{SystemTrayState, TrayAction},
    ui::{
        AppUiState, RemoteWindowUiState, draw_remote_window_ui, make_abs_mouse_event,
        physical_key_to_scancode, winit_button_to_index,
    },
};

struct HubWindow {
    window: Arc<Window>,
    hwnd: isize,
    renderer: Option<D3D11ViewportRenderer>,
    painter: EguiD3D11Painter,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    next_repaint_at: Option<Instant>,
    hidden: bool,
}

impl HubWindow {
    fn is_renderable(&self) -> bool {
        if self.hidden || self.window.is_minimized() == Some(true) {
            return false;
        }
        let sz = self.window.inner_size();
        sz.width > 0 && sz.height > 0
    }

    fn request_redraw_if_visible(&self) {
        if self.is_renderable() {
            self.window.request_redraw();
        }
    }
}

struct RemoteWindow {
    session: Arc<RemoteSessionHandle>,
    window: Arc<Window>,
    hwnd: isize,
    renderer: Option<D3D11ViewportRenderer>,
    painter: EguiD3D11Painter,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    ui_state: RemoteWindowUiState,
    modifiers: ModifiersState,
    next_repaint_at: Option<Instant>,
    base_request: ConnectRequest,
    last_title_name: String,
    ui_dirty: bool,
    last_ui_refresh: Instant,
    cached_primitives: Vec<egui::ClippedPrimitive>,
    cached_pixels_per_point: f32,
}

impl RemoteWindow {
    fn is_renderable(&self) -> bool {
        if self.window.is_minimized() == Some(true) {
            return false;
        }
        let sz = self.window.inner_size();
        sz.width > 0 && sz.height > 0
    }

    fn request_redraw_if_visible(&self) {
        if self.is_renderable() {
            self.window.request_redraw();
        }
    }

    fn apply_mouse_lock(&mut self, locked: bool) {
        self.ui_state.mouse_locked = locked;
        if locked {
            let _ = self
                .window
                .set_cursor_grab(CursorGrabMode::Locked)
                .or_else(|_| self.window.set_cursor_grab(CursorGrabMode::Confined));
            self.window.set_cursor_visible(false);
        } else {
            let _ = self.window.set_cursor_grab(CursorGrabMode::None);
            self.window.set_cursor_visible(true);
        }
        if self.hwnd != 0 {
            let _ = set_cursor_lock(self.hwnd, locked);
        }
        self.ui_dirty = true;
        self.request_redraw_if_visible();
    }

    fn apply_fullscreen(&mut self, fullscreen: bool) {
        self.ui_state.fullscreen = fullscreen;
        if fullscreen {
            self.window
                .set_fullscreen(Some(Fullscreen::Borderless(None)));
        } else {
            self.window.set_fullscreen(None);
        }
        self.ui_dirty = true;
    }
}

struct ZeroCastApp {
    proxy: winit::event_loop::EventLoopProxy<AppWakeup>,
    d3d11_ctx: Option<D3D11Context>,
    window_icon: Option<winit::window::Icon>,
    hub: Option<HubWindow>,
    remotes: HashMap<WindowId, RemoteWindow>,
    session_to_window: HashMap<SessionId, WindowId>,
    bridge: Option<SessionBridge>,
    tray: Option<SystemTrayState>,
    ui_state: AppUiState,
    last_hub_visible: bool,
}

impl ZeroCastApp {
    fn new(proxy: winit::event_loop::EventLoopProxy<AppWakeup>) -> Self {
        Self {
            proxy,
            d3d11_ctx: None,
            window_icon: None,
            hub: None,
            remotes: HashMap::new(),
            session_to_window: HashMap::new(),
            bridge: None,
            tray: None,
            ui_state: AppUiState::default(),
            last_hub_visible: true,
        }
    }

    fn active_renderable_window_count(&self) -> usize {
        let hub_vis = usize::from(self.hub.as_ref().is_some_and(|h| h.is_renderable()));
        let rem_vis = self.remotes.values().filter(|rw| rw.is_renderable()).count();
        hub_vis + rem_vis
    }

    fn sync_hub_visibility(&mut self) {
        let vis = self.hub.as_ref().is_some_and(|h| h.is_renderable());
        if vis != self.last_hub_visible {
            self.last_hub_visible = vis;
            if let Some(bridge) = &self.bridge {
                bridge.set_hub_visible(vis);
            }
        }
    }

    fn focus_remote_session(&self, session_id: SessionId) {
        if let Some(wid) = self.session_to_window.get(&session_id)
            && let Some(rw) = self.remotes.get(wid)
        {
            rw.window.set_minimized(false);
            rw.window.set_visible(true);
            rw.window.focus_window();
            rw.window.request_redraw();
        }
    }

    fn recover_d3d11(&mut self) {
        // Drop every existing flip-model SwapChain and GPU frame reference before creating
        // a new D3D11Context or calling CreateSwapChainForHwnd on the same HWNDs.
        if let Some(hub) = &mut self.hub {
            hub.renderer = None;
        }
        for rw in self.remotes.values_mut() {
            rw.renderer = None;
            rw.session.latest_frame.lock().take();
        }
        self.d3d11_ctx = None;
        if let Some(bridge) = &self.bridge {
            bridge.clear_d3d11_context();
        }

        let new_ctx = match D3D11Context::default_hardware() {
            Ok(c) => c,
            Err(err) => {
                error!(?err, "failed to recreate D3D11Context after device lost");
                return;
            }
        };
        self.d3d11_ctx = Some(new_ctx.clone());
        if let Some(bridge) = &self.bridge {
            bridge.update_d3d11_context(new_ctx.clone());
        }

        if let Some(hub) = &mut self.hub {
            let sz = hub.window.inner_size();
            match D3D11ViewportRenderer::new_with_context(
                new_ctx.clone(),
                hub.hwnd,
                sz.width,
                sz.height,
            ) {
                Ok(new_r) => {
                    if let Err(err) = hub
                        .painter
                        .recreate_for_device(&new_r.ctx.device, &new_r.ctx.context)
                    {
                        error!(?err, "failed to recreate Hub egui painter after device lost");
                    } else {
                        hub.renderer = Some(new_r);
                        hub.request_redraw_if_visible();
                    }
                }
                Err(err) => {
                    error!(?err, "failed to recreate Hub SwapChain after device lost");
                }
            }
        }

        for rw in self.remotes.values_mut() {
            let sz = rw.window.inner_size();
            match D3D11ViewportRenderer::new_with_context(
                new_ctx.clone(),
                rw.hwnd,
                sz.width,
                sz.height,
            ) {
                Ok(new_r) => {
                    if let Err(err) = rw
                        .painter
                        .recreate_for_device(&new_r.ctx.device, &new_r.ctx.context)
                    {
                        error!(?err, "failed to recreate Remote egui painter after device lost");
                    } else {
                        rw.renderer = Some(new_r);
                        rw.ui_dirty = true;
                        rw.request_redraw_if_visible();
                    }
                }
                Err(err) => {
                    error!(?err, "failed to recreate Remote SwapChain after device lost");
                }
            }
            if !matches!(*rw.session.state.read(), ConnectionState::Disconnected) {
                rw.session.reconnect(rw.base_request.clone());
            }
        }
        info!("D3D11 device-lost recovery completed");
    }

    fn open_remote_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        req: ConnectRequest,
        display_name: String,
    ) {
        let Some(bridge) = &self.bridge else {
            return;
        };
        if let Some(existing) = bridge.find_session_by_addr(req.addr) {
            self.focus_remote_session(existing.id);
            return;
        }
        let Some(d3d_ctx) = &self.d3d11_ctx else {
            return;
        };

        let title_name = if display_name.trim().is_empty() {
            req.addr.to_string()
        } else {
            display_name.clone()
        };
        let attrs = WindowAttributes::default()
            .with_title(format!("ZeroCast • {title_name} ({})", req.addr))
            .with_window_icon(self.window_icon.clone())
            .with_inner_size(LogicalSize::new(1280.0, 760.0))
            .with_min_inner_size(LogicalSize::new(640.0, 400.0));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(err) => {
                error!(?err, "failed to create remote desktop window");
                return;
            }
        };

        let hwnd = match window.window_handle().expect("window handle").as_raw() {
            RawWindowHandle::Win32(h) => h.hwnd.get(),
            other => panic!("unsupported window handle: {other:?}"),
        };

        let size = window.inner_size();
        let renderer = match D3D11ViewportRenderer::new_with_context(
            d3d_ctx.clone(),
            hwnd,
            size.width,
            size.height,
        ) {
            Ok(r) => r,
            Err(err) => {
                error!(?err, "failed to initialize D3D11 SwapChain for remote window");
                return;
            }
        };
        let painter = match EguiD3D11Painter::new(&renderer.ctx.device) {
            Ok(p) => p,
            Err(err) => {
                error!(?err, "failed to initialize EguiD3D11Painter for remote window");
                return;
            }
        };

        let session = bridge.open_session(req.clone(), title_name.clone());
        let sess_id = session.id;
        let egui_ctx = egui::Context::default();
        theme::setup_theme(&egui_ctx, self.ui_state.settings.theme_mode);

        let repaint_proxy = self.proxy.clone();
        egui_ctx.set_request_repaint_callback(move |info| {
            if info.delay <= Duration::from_millis(8) {
                let _ = repaint_proxy.send_event(AppWakeup::SessionRepaint(sess_id));
            } else if info.delay < Duration::from_secs(60) {
                let _ = repaint_proxy
                    .send_event(AppWakeup::SessionRepaintAt(sess_id, Instant::now() + info.delay));
            }
        });

        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            None,
        );

        let wid = window.id();
        window.request_redraw();
        let effective_stream = self
            .ui_state
            .settings
            .effective_stream_settings(&req.server_key);
        let has_custom_stream = self
            .ui_state
            .settings
            .has_custom_stream_settings(&req.server_key);
        let scale_factor = window.scale_factor() as f32;
        let rw = RemoteWindow {
            session,
            window,
            hwnd,
            renderer: Some(renderer),
            painter,
            egui_ctx,
            egui_state,
            ui_state: RemoteWindowUiState::new(
                effective_stream,
                has_custom_stream,
                req.password.clone(),
            ),
            modifiers: ModifiersState::empty(),
            next_repaint_at: None,
            base_request: req,
            last_title_name: title_name,
            ui_dirty: true,
            last_ui_refresh: Instant::now(),
            cached_primitives: Vec::new(),
            cached_pixels_per_point: scale_factor,
        };
        self.remotes.insert(wid, rw);
        self.session_to_window.insert(sess_id, wid);
        if let Some(hub) = &self.hub {
            hub.request_redraw_if_visible();
        }
    }

    fn close_remote_window(&mut self, window_id: WindowId) {
        if let Some(mut rw) = self.remotes.remove(&window_id) {
            if rw.ui_state.mouse_locked {
                rw.apply_mouse_lock(false);
            }
            let sid = rw.session.id;
            self.session_to_window.remove(&sid);
            if let Some(b) = &self.bridge {
                b.close_session(sid);
            }
            if let Some(hub) = &self.hub {
                hub.request_redraw_if_visible();
            }
        }
    }

    fn close_all_remote_windows(&mut self) {
        for (_, mut rw) in self.remotes.drain() {
            if rw.ui_state.mouse_locked {
                rw.apply_mouse_lock(false);
            }
        }
        self.session_to_window.clear();
        if let Some(b) = &self.bridge {
            b.close_all_sessions();
        }
        if let Some(hub) = &self.hub {
            hub.request_redraw_if_visible();
        }
    }

    fn poll_tray(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(tray) = &self.tray
            && let Some(action) = tray.poll_action()
        {
            match action {
                TrayAction::Show => {
                    if let Some(hub) = &mut self.hub {
                        hub.hidden = false;
                        hub.window.set_minimized(false);
                        hub.window.set_visible(true);
                        hub.window.focus_window();
                        hub.window.request_redraw();
                    }
                    self.sync_hub_visibility();
                }
                TrayAction::Quit => {
                    self.ui_state.flush_settings_now();
                    self.close_all_remote_windows();
                    if let Some(b) = &self.bridge {
                        b.shutdown();
                    }
                    event_loop.exit();
                }
            }
        }
    }

    fn handle_hub_event(&mut self, event_loop: &ActiveEventLoop, event: WindowEvent) {
        let has_renderable_remote = self.remotes.values().any(|rw| rw.is_renderable());
        let Some(hub) = &mut self.hub else {
            return;
        };

        let resp = hub.egui_state.on_window_event(&hub.window, &event);
        if resp.repaint {
            hub.request_redraw_if_visible();
        }

        match event {
            WindowEvent::CloseRequested => {
                self.ui_state.flush_settings_now();
                if self.tray.is_some() {
                    // Hide Hub to System Tray so Server/Sync & open remote sessions stay active.
                    hub.hidden = true;
                    hub.next_repaint_at = None;
                    hub.window.set_visible(false);
                    if self.last_hub_visible {
                        self.last_hub_visible = false;
                        if let Some(b) = &self.bridge {
                            b.set_hub_visible(false);
                        }
                    }
                    return;
                }
                self.close_all_remote_windows();
                if let Some(b) = &self.bridge {
                    b.shutdown();
                }
                event_loop.exit();
            }
            WindowEvent::DroppedFile(path) => {
                if !self.ui_state.adhoc_files.contains(&path) {
                    self.ui_state.adhoc_files.push(path);
                }
                hub.request_redraw_if_visible();
            }
            WindowEvent::Resized(new_size) => {
                if new_size.width > 0 && new_size.height > 0 {
                    let resize_failed = match hub.renderer.as_mut() {
                        Some(r) => r.resize(new_size.width, new_size.height).is_err(),
                        None => true,
                    };
                    if resize_failed {
                        self.recover_d3d11();
                    } else if let Some(h) = &self.hub {
                        h.request_redraw_if_visible();
                    }
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                let new_size = hub.window.inner_size();
                if new_size.width > 0 && new_size.height > 0 {
                    let resize_failed = match hub.renderer.as_mut() {
                        Some(r) => r.resize(new_size.width, new_size.height).is_err(),
                        None => true,
                    };
                    if resize_failed {
                        self.recover_d3d11();
                    } else if let Some(h) = &self.hub {
                        h.request_redraw_if_visible();
                    }
                } else {
                    hub.request_redraw_if_visible();
                }
            }
            WindowEvent::Occluded(false) => {
                hub.request_redraw_if_visible();
            }
            WindowEvent::RedrawRequested => {
                if !hub.is_renderable() {
                    hub.next_repaint_at = None;
                    if self.last_hub_visible {
                        self.last_hub_visible = false;
                        if let Some(b) = &self.bridge {
                            b.set_hub_visible(false);
                        }
                    }
                    return;
                }
                let Some(renderer) = hub.renderer.as_mut() else {
                    self.recover_d3d11();
                    return;
                };
                if has_renderable_remote && !renderer.try_acquire_present_slot(0) {
                    hub.next_repaint_at = Some(Instant::now() + Duration::from_millis(8));
                    return;
                }
                let Some(bridge) = &self.bridge else {
                    return;
                };
                let raw_input = hub.egui_state.take_egui_input(&hub.window);
                let mut ui_actions = ui::UiFrameActions::default();
                let full_output = hub.egui_ctx.run_ui(raw_input, |ui| {
                    ui_actions = self.ui_state.draw(ui, bridge);
                });
                hub.egui_state
                    .handle_platform_output(&hub.window, full_output.platform_output);

                let delay = full_output
                    .viewport_output
                    .get(&egui::ViewportId::ROOT)
                    .map(|v| v.repaint_delay)
                    .unwrap_or(Duration::MAX);
                hub.next_repaint_at = if delay < Duration::from_secs(60) {
                    Some(Instant::now() + delay.max(Duration::from_millis(33)))
                } else {
                    None
                };

                let primitives = hub
                    .egui_ctx
                    .tessellate(full_output.shapes, full_output.pixels_per_point);

                let server_online = bridge.daemon_info.read().online;
                let render_res = renderer.render_frame(
                    None,
                    0.0,
                    true,
                    |device, context, screen_px| {
                        hub.painter
                            .upload_textures(device, context, &full_output.textures_delta)?;
                        let res = hub.painter.paint(
                            device,
                            context,
                            screen_px,
                            full_output.pixels_per_point,
                            &primitives,
                        );
                        hub.painter.free_textures(&full_output.textures_delta);
                        res
                    },
                );
                let need_d3d_recovery = if let Err(err) = render_res {
                    error!(?err, "Hub render_frame error; scheduling full D3D11 device recovery");
                    true
                } else {
                    false
                };

                if let Some(tray) = &mut self.tray {
                    if let Some(new_lang) = ui_actions.new_language {
                        tray.set_language(new_lang);
                    }
                    tray.set_server_online(server_online);
                }

                if ui_actions.new_language.is_some() || ui_actions.new_theme_mode.is_some() {
                    for rw in self.remotes.values_mut() {
                        if let Some(mode) = ui_actions.new_theme_mode {
                            theme::apply_theme_mode(&rw.egui_ctx, mode);
                        }
                        rw.ui_dirty = true;
                        rw.window.request_redraw();
                    }
                }

                if ui_actions.close_all_sessions {
                    self.close_all_remote_windows();
                } else if let Some(sid) = ui_actions.close_session {
                    if let Some(&wid) = self.session_to_window.get(&sid) {
                        self.close_remote_window(wid);
                    }
                } else if let Some(sid) = ui_actions.focus_session {
                    self.focus_remote_session(sid);
                }

                if let Some((addr_str, new_cfg, has_custom)) = ui_actions.apply_server_stream_settings
                {
                    for rw in self.remotes.values_mut() {
                        if rw.base_request.server_key == addr_str
                            || rw.session.addr.to_string() == addr_str
                        {
                            Self::apply_live_stream_settings_to_window(rw, new_cfg, has_custom);
                        }
                    }
                }

                if let Some((req, display_name)) = ui_actions.open_remote {
                    self.open_remote_window(event_loop, req, display_name);
                }
                if need_d3d_recovery {
                    self.recover_d3d11();
                }
            }
            _ => {}
        }
    }

    fn apply_live_stream_settings_to_window(
        rw: &mut RemoteWindow,
        new_cfg: ServerStreamSettings,
        has_custom: bool,
    ) {
        rw.ui_state.stream_settings = new_cfg;
        rw.ui_state.has_custom_stream_settings = has_custom;
        rw.ui_state.vsync = new_cfg.vsync;
        let active_mon = rw.session.metrics.read().active_monitor;
        let new_stream_cfg = new_cfg.to_stream_config(active_mon);
        if rw.base_request.config != new_stream_cfg
            || rw.base_request.auto_reconnect != new_cfg.auto_reconnect
        {
            rw.base_request.config = new_stream_cfg;
            rw.base_request.auto_reconnect = new_cfg.auto_reconnect;
            rw.session.reconnect(rw.base_request.clone());
        }
        rw.ui_dirty = true;
        rw.window.request_redraw();
    }

    fn handle_remote_event(&mut self, window_id: WindowId, event: WindowEvent) {
        let multi_window = self.active_renderable_window_count() > 1;
        let mut close_this_window = false;
        let mut sync_vsync = None;
        let mut save_stream_cfg: Option<(String, String, u32, ServerStreamSettings)> = None;
        let mut reset_stream_cfg: Option<(String, String, u32)> = None;
        let mut retry_pw_update: Option<(String, String)> = None;
        let mut need_d3d_recovery = false;

        {
            let Some(rw) = self.remotes.get_mut(&window_id) else {
                return;
            };

            let bypass_egui_input = rw.ui_state.mouse_locked
                && !rw.ui_state.stream_dialog_open
                && matches!(
                    &event,
                    WindowEvent::KeyboardInput { .. }
                        | WindowEvent::ModifiersChanged(_)
                        | WindowEvent::CursorMoved { .. }
                        | WindowEvent::CursorEntered { .. }
                        | WindowEvent::CursorLeft { .. }
                        | WindowEvent::MouseInput { .. }
                        | WindowEvent::MouseWheel { .. }
                        | WindowEvent::AxisMotion { .. }
                        | WindowEvent::Ime(_)
                );
            let egui_consumed = if bypass_egui_input {
                false
            } else {
                let resp = rw.egui_state.on_window_event(&rw.window, &event);
                if resp.repaint {
                    rw.ui_dirty = true;
                    rw.request_redraw_if_visible();
                } else {
                    match &event {
                        WindowEvent::RedrawRequested => {}
                        WindowEvent::CursorMoved { position, .. } => {
                            if !rw.ui_state.mouse_locked
                                && (rw.ui_state.hud_hover_open
                                    || rw.ui_state.hud_pinned
                                    || position.y <= 36.0)
                            {
                                rw.ui_dirty = true;
                            }
                        }
                        _ => {
                            rw.ui_dirty = true;
                        }
                    }
                }
                resp.consumed && !rw.ui_state.mouse_locked
            };

            let is_connected = rw.session.is_connected();

            match event {
                WindowEvent::CloseRequested => {
                    close_this_window = true;
                }
                WindowEvent::DroppedFile(path) => {
                    if is_connected {
                        let drop_target = rw.renderer.as_ref().and_then(|r| {
                            cursor_drop_target_for_remote(
                                rw.hwnd,
                                r.video_rect_px,
                                rw.session.metrics.read().active_monitor,
                            )
                        });
                        if let Some(dt) = drop_target {
                            info!(
                                file = %path.display(),
                                monitor = dt.monitor_index,
                                x_norm = dt.x_norm,
                                y_norm = dt.y_norm,
                                "dropped file queued for remote-folder QUIC transfer"
                            );
                            rw.session.send_file_at(path, Some(dt));
                        } else {
                            let file_name = path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("file")
                                .to_string();
                            rw.session.push_local_transfer_error(
                                file_name,
                                "Hãy thả tệp trực tiếp vào cửa sổ File Explorer hoặc Desktop trên màn hình từ xa."
                                    .to_string(),
                            );
                            rw.ui_dirty = true;
                            rw.request_redraw_if_visible();
                        }
                    }
                }
                WindowEvent::Resized(new_size) => {
                    if new_size.width > 0 && new_size.height > 0 {
                        let failed = match rw.renderer.as_mut() {
                            Some(r) => r.resize(new_size.width, new_size.height).is_err(),
                            None => true,
                        };
                        if failed {
                            need_d3d_recovery = true;
                        } else {
                            rw.request_redraw_if_visible();
                        }
                    }
                }
                WindowEvent::ScaleFactorChanged { .. } => {
                    let new_size = rw.window.inner_size();
                    if new_size.width > 0 && new_size.height > 0 {
                        let failed = match rw.renderer.as_mut() {
                            Some(r) => r.resize(new_size.width, new_size.height).is_err(),
                            None => true,
                        };
                        if failed {
                            need_d3d_recovery = true;
                        }
                    }
                    rw.window.request_redraw();
                }
                WindowEvent::ModifiersChanged(new_mods) => {
                    rw.modifiers = new_mods.state();
                }
                WindowEvent::Focused(false) => {
                    if rw.ui_state.mouse_locked {
                        rw.apply_mouse_lock(false);
                    }
                }
                WindowEvent::KeyboardInput {
                    event:
                        KeyEvent {
                            physical_key,
                            state,
                            repeat: false,
                            ..
                        },
                    ..
                } => {
                    let pressed = state == ElementState::Pressed;
                    if pressed
                        && matches!(physical_key, PhysicalKey::Code(KeyCode::F11))
                        && !rw.modifiers.control_key()
                        && !rw.modifiers.alt_key()
                    {
                        rw.apply_fullscreen(!rw.ui_state.fullscreen);
                        rw.window.request_redraw();
                        return;
                    }
                    if pressed
                        && rw.modifiers.control_key()
                        && rw.modifiers.alt_key()
                        && is_connected
                    {
                        match physical_key {
                            PhysicalKey::Code(KeyCode::ShiftLeft | KeyCode::ShiftRight) => {
                                rw.apply_mouse_lock(!rw.ui_state.mouse_locked);
                                return;
                            }
                            PhysicalKey::Code(KeyCode::KeyH) => {
                                rw.ui_state.hud_pinned = !rw.ui_state.hud_pinned;
                                rw.ui_state.hud_hover_open = false;
                                rw.ui_state.hud_hide_deadline = None;
                                rw.ui_dirty = true;
                                rw.window.request_redraw();
                                return;
                            }
                            _ => {}
                        }
                    }

                    if is_connected
                        && (!egui_consumed || rw.ui_state.mouse_locked)
                        && let Some((scancode, extended)) = physical_key_to_scancode(physical_key)
                    {
                        rw.session.send_input(InputEventPayload::KeyScancode {
                            scancode,
                            extended,
                            pressed,
                        });
                    }
                }
                WindowEvent::CursorMoved { position, .. } => {
                    if is_connected
                        && !rw.ui_state.mouse_locked
                        && !egui_consumed
                        && let Some(r) = rw.renderer.as_ref()
                        && let Some(evt) =
                            make_abs_mouse_event(position.x, position.y, r.video_rect_px)
                    {
                        rw.session.send_input(evt);
                    }
                }
                WindowEvent::MouseInput { state, button, .. } => {
                    if is_connected
                        && (!egui_consumed || rw.ui_state.mouse_locked)
                        && let Some(btn_idx) = winit_button_to_index(button)
                    {
                        rw.session.send_input(InputEventPayload::MouseButton {
                            button: btn_idx,
                            pressed: state == ElementState::Pressed,
                        });
                    }
                }
                WindowEvent::MouseWheel { delta, .. } => {
                    if is_connected && (!egui_consumed || rw.ui_state.mouse_locked) {
                        let (dx, dy) = match delta {
                            MouseScrollDelta::LineDelta(x, y) => {
                                ((x * 120.0) as i16, (y * 120.0) as i16)
                            }
                            MouseScrollDelta::PixelDelta(p) => (p.x as i16, p.y as i16),
                        };
                        if dx != 0 || dy != 0 {
                            rw.session.send_input(InputEventPayload::MouseWheel {
                                delta_x: dx,
                                delta_y: dy,
                            });
                        }
                    }
                }
                WindowEvent::RedrawRequested => 'redraw: {
                    if !rw.is_renderable() {
                        rw.next_repaint_at = None;
                        return;
                    }
                    let Some(renderer) = rw.renderer.as_mut() else {
                        need_d3d_recovery = true;
                        break 'redraw;
                    };
                    if rw.ui_state.vsync
                        && multi_window
                        && !renderer.try_acquire_present_slot(0)
                    {
                        rw.next_repaint_at = Some(Instant::now() + Duration::from_millis(4));
                        return;
                    }
                    let cur_name = rw.session.display_name.read().clone();
                    if cur_name != rw.last_title_name {
                        rw.last_title_name = cur_name.clone();
                        rw.window
                            .set_title(&format!("ZeroCast • {cur_name} ({})", rw.session.addr));
                    }

                    if rw.ui_state.hud_pinned
                        && rw.last_ui_refresh.elapsed() >= Duration::from_millis(500)
                    {
                        rw.ui_dirty = true;
                    }

                    let mut remote_actions = ui::RemoteFrameActions::default();
                    let mut textures_delta = None;
                    if rw.ui_dirty || rw.cached_primitives.is_empty() {
                        let raw_input = rw.egui_state.take_egui_input(&rw.window);
                        let lang = self.ui_state.settings.language;
                        let full_output = rw.egui_ctx.run_ui(raw_input, |ui| {
                            remote_actions = draw_remote_window_ui(
                                ui,
                                &mut rw.ui_state,
                                &rw.session,
                                &rw.base_request,
                                lang,
                            );
                        });
                        rw.egui_state
                            .handle_platform_output(&rw.window, full_output.platform_output);

                        let delay = full_output
                            .viewport_output
                            .get(&egui::ViewportId::ROOT)
                            .map(|v| v.repaint_delay)
                            .unwrap_or(Duration::MAX);
                        rw.next_repaint_at = if delay < Duration::from_secs(60) {
                            Some(Instant::now() + delay.max(Duration::from_millis(8)))
                        } else {
                            None
                        };

                        rw.cached_pixels_per_point = full_output.pixels_per_point;
                        rw.cached_primitives = rw
                            .egui_ctx
                            .tessellate(full_output.shapes, full_output.pixels_per_point);
                        rw.ui_dirty = false;
                        rw.last_ui_refresh = Instant::now();
                        textures_delta = Some(full_output.textures_delta);
                    }

                    let is_connected = matches!(
                        *rw.session.state.read(),
                        ConnectionState::Connected { .. }
                    );
                    let frame_opt = if is_connected {
                        rw.session.latest_frame.lock().clone()
                    } else {
                        None
                    };
                    let nv12_ref = frame_opt
                        .as_ref()
                        .map(|f| (&f.texture, f.width, f.height));
                    let top_inset_px = if rw.ui_state.hud_pinned {
                        rw.ui_state.hud_pinned_height_pts * rw.cached_pixels_per_point
                    } else {
                        0.0
                    };

                    let render_res = renderer.render_frame(
                        nv12_ref,
                        top_inset_px,
                        rw.ui_state.vsync,
                        |device, context, screen_px| {
                            if let Some(delta) = textures_delta.as_ref() {
                                rw.painter.upload_textures(device, context, delta)?;
                            }
                            let res = rw.painter.paint(
                                device,
                                context,
                                screen_px,
                                rw.cached_pixels_per_point,
                                &rw.cached_primitives,
                            );
                            if let Some(delta) = textures_delta.as_ref() {
                                rw.painter.free_textures(delta);
                            }
                            res
                        },
                    );
                    if let Err(err) = render_res {
                        error!(?err, "Remote render_frame error; scheduling full D3D11 device recovery");
                        need_d3d_recovery = true;
                    }

                    if let Some(new_lock) = remote_actions.toggle_mouse_lock {
                        rw.apply_mouse_lock(new_lock);
                    }
                    if let Some(new_fs) = remote_actions.toggle_fullscreen {
                        rw.apply_fullscreen(new_fs);
                    }
                    if let Some(v) = remote_actions.vsync_changed {
                        let addr_str = rw.base_request.server_key.clone();
                        let display_name = rw.session.display_name.read().clone();
                        let monitors = rw.session.metrics.read().monitors.len().max(1) as u32;
                        rw.ui_state.stream_settings.vsync = v;
                        sync_vsync = Some((
                            addr_str,
                            display_name,
                            monitors,
                            rw.ui_state.has_custom_stream_settings,
                            rw.ui_state.stream_settings,
                            v,
                        ));
                    }
                    if let Some(pw) = remote_actions.retry_password_submitted {
                        rw.base_request.password = pw.clone();
                        retry_pw_update = Some((rw.base_request.server_key.clone(), pw));
                    }
                    if let Some(new_cfg) = remote_actions.save_stream_settings {
                        let addr_str = rw.base_request.server_key.clone();
                        let display_name = rw.session.display_name.read().clone();
                        let monitors = rw.session.metrics.read().monitors.len().max(1) as u32;
                        save_stream_cfg = Some((display_name, addr_str, monitors, new_cfg));
                    } else if remote_actions.reset_stream_settings {
                        let addr_str = rw.base_request.server_key.clone();
                        let display_name = rw.session.display_name.read().clone();
                        let monitors = rw.session.metrics.read().monitors.len().max(1) as u32;
                        reset_stream_cfg = Some((display_name, addr_str, monitors));
                    }
                    if remote_actions.close_window {
                        close_this_window = true;
                    }
                }
                _ => {}
            }
        }

        if need_d3d_recovery {
            self.recover_d3d11();
        }
        if let Some((addr_str, new_pw)) = retry_pw_update
            && self
                .ui_state
                .settings
                .update_saved_password_if_remembered(&addr_str, new_pw)
            && let Some(hub) = &self.hub
        {
            hub.request_redraw_if_visible();
        }
        if let Some((display_name, addr_str, monitors, new_cfg)) = save_stream_cfg {
            self.ui_state.settings.set_server_stream_settings(
                display_name,
                addr_str,
                monitors,
                Some(new_cfg),
            );
            if let Some(rw) = self.remotes.get_mut(&window_id) {
                Self::apply_live_stream_settings_to_window(rw, new_cfg, true);
            }
            if let Some(hub) = &self.hub {
                hub.request_redraw_if_visible();
            }
        } else if let Some((display_name, addr_str, monitors)) = reset_stream_cfg {
            self.ui_state.settings.set_server_stream_settings(
                display_name,
                addr_str,
                monitors,
                None,
            );
            let default_cfg = self.ui_state.settings.default_stream_settings();
            if let Some(rw) = self.remotes.get_mut(&window_id) {
                Self::apply_live_stream_settings_to_window(rw, default_cfg, false);
            }
            if let Some(hub) = &self.hub {
                hub.request_redraw_if_visible();
            }
        } else if let Some((addr_str, display_name, monitors, has_custom, custom_cfg, v)) = sync_vsync
        {
            if has_custom {
                self.ui_state.settings.set_server_stream_settings(
                    display_name,
                    addr_str,
                    monitors,
                    Some(custom_cfg),
                );
            } else {
                self.ui_state.settings.vsync = v;
                self.ui_state.mark_settings_dirty();
            }
            if let Some(hub) = &self.hub {
                hub.request_redraw_if_visible();
            }
        }
        if close_this_window {
            self.close_remote_window(window_id);
        }
    }
}

impl ApplicationHandler<AppWakeup> for ZeroCastApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.hub.is_some() {
            return;
        }
        let window_icon =
            winit::window::Icon::from_rgba(brand::render_app_icon_rgba(64, false), 64, 64).ok();
        let (init_w, init_h) = if let Some(mon) = event_loop.primary_monitor() {
            let scale = mon.scale_factor().max(1.0);
            let mon_w = mon.size().width as f64 / scale;
            let mon_h = mon.size().height as f64 / scale;
            (
                (mon_w - 60.0).clamp(780.0, 1240.0),
                (mon_h - 90.0).clamp(520.0, 760.0),
            )
        } else {
            (1240.0, 760.0)
        };
        let attrs = WindowAttributes::default()
            .with_title("ZeroCast")
            .with_window_icon(window_icon.clone())
            .with_inner_size(LogicalSize::new(init_w, init_h))
            .with_min_inner_size(LogicalSize::new(780.0, 520.0));
        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .expect("create main hub window"),
        );

        let hwnd = match window.window_handle().expect("window handle").as_raw() {
            RawWindowHandle::Win32(h) => h.hwnd.get(),
            other => panic!("unsupported window handle: {other:?}"),
        };

        let size = window.inner_size();
        let renderer = D3D11ViewportRenderer::new(hwnd, size.width, size.height)
            .expect("initialize Direct D3D11 SwapChain renderer");
        let shared_d3d = renderer.ctx.clone();
        let painter = EguiD3D11Painter::new(&shared_d3d.device).expect("init egui D3D11 painter");
        let bridge = SessionBridge::start(shared_d3d.clone(), self.proxy.clone());
        let actual_autostart = autostart::is_server_autostart_enabled();
        if self.ui_state.settings.start_server_with_windows != actual_autostart {
            self.ui_state.settings.start_server_with_windows = actual_autostart;
            self.ui_state.mark_settings_dirty();
        }
        if self.ui_state.settings.sync_auto_start {
            bridge.apply_sync_auto_start(
                self.ui_state.settings.server_password.clone(),
                self.ui_state.settings.sync_server_password.clone(),
                self.ui_state.settings.server_quic_port,
                self.ui_state.settings.server_udp_port,
                self.ui_state.settings.server_recv_dir.clone(),
                self.ui_state.settings.run_server_as_admin,
            );
        }

        let tray = match SystemTrayState::create(self.ui_state.settings.language) {
            Ok(t) => Some(t),
            Err(err) => {
                warn!(?err, "failed to create system tray icon");
                None
            }
        };

        let egui_ctx = egui::Context::default();
        theme::setup_theme(&egui_ctx, self.ui_state.settings.theme_mode);
        let repaint_proxy = self.proxy.clone();
        egui_ctx.set_request_repaint_callback(move |info| {
            if info.delay.is_zero() {
                let _ = repaint_proxy.send_event(AppWakeup::HubRepaint);
            } else if info.delay < Duration::from_secs(60) {
                let _ = repaint_proxy.send_event(AppWakeup::HubRepaintAt(
                    Instant::now() + info.delay.max(Duration::from_millis(33)),
                ));
            }
        });

        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            None,
        );

        window.request_redraw();
        self.d3d11_ctx = Some(shared_d3d);
        self.window_icon = window_icon;
        self.hub = Some(HubWindow {
            window,
            hwnd,
            renderer: Some(renderer),
            painter,
            egui_ctx,
            egui_state,
            next_repaint_at: None,
            hidden: false,
        });
        self.bridge = Some(bridge);
        self.tray = tray;
        info!(
            version = env!("CARGO_PKG_VERSION"),
            "ZeroCast Multi-Server D3D11 + VNC Hub + Remote Windows ready"
        );
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.poll_tray(event_loop);
        self.sync_hub_visibility();
        let now = Instant::now();
        let mut earliest: Option<Instant> = None;

        if let Some(due) = self.ui_state.flush_settings_if_due(Duration::from_millis(400)) {
            earliest = Some(due);
        }

        if let Some(hub) = &mut self.hub {
            if !hub.is_renderable() {
                hub.next_repaint_at = None;
            } else if let Some(at) = hub.next_repaint_at {
                if now >= at {
                    hub.next_repaint_at = None;
                    hub.window.request_redraw();
                } else {
                    earliest = Some(earliest.map_or(at, |e| e.min(at)));
                }
            }
        }

        for rw in self.remotes.values_mut() {
            if !rw.is_renderable() {
                rw.next_repaint_at = None;
                continue;
            }
            if let Some(at) = rw.next_repaint_at {
                if now >= at {
                    rw.next_repaint_at = None;
                    rw.ui_dirty = true;
                    rw.window.request_redraw();
                } else {
                    earliest = Some(earliest.map_or(at, |e| e.min(at)));
                }
            }
        }

        if let Some(at) = earliest {
            event_loop.set_control_flow(ControlFlow::WaitUntil(at));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: AppWakeup) {
        match event {
            AppWakeup::HubRepaintAt(at) => {
                if let Some(hub) = &mut self.hub
                    && hub.is_renderable()
                {
                    hub.next_repaint_at = Some(hub.next_repaint_at.map_or(at, |prev| prev.min(at)));
                }
            }
            AppWakeup::HubStateChanged | AppWakeup::HubRepaint => {
                if let Some(hub) = &self.hub {
                    hub.request_redraw_if_visible();
                }
            }
            AppWakeup::SessionRepaintAt(sid, at) => {
                if let Some(wid) = self.session_to_window.get(&sid)
                    && let Some(rw) = self.remotes.get_mut(wid)
                    && rw.is_renderable()
                {
                    rw.next_repaint_at = Some(rw.next_repaint_at.map_or(at, |prev| prev.min(at)));
                }
            }
            AppWakeup::SessionFrame(sid) => {
                if let Some(wid) = self.session_to_window.get(&sid)
                    && let Some(rw) = self.remotes.get(wid)
                {
                    rw.request_redraw_if_visible();
                }
            }
            AppWakeup::SessionRepaint(sid) => {
                if let Some(wid) = self.session_to_window.get(&sid)
                    && let Some(rw) = self.remotes.get_mut(wid)
                {
                    rw.ui_dirty = true;
                    rw.request_redraw_if_visible();
                }
            }
            AppWakeup::SessionStateChanged(sid) => {
                if let Some(wid) = self.session_to_window.get(&sid)
                    && let Some(rw) = self.remotes.get_mut(wid)
                {
                    rw.ui_dirty = true;
                    rw.request_redraw_if_visible();
                }
                if let Some(hub) = &self.hub {
                    hub.request_redraw_if_visible();
                }
            }
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            let rdx = dx.round() as i32;
            let rdy = dy.round() as i32;
            if rdx == 0 && rdy == 0 {
                return;
            }
            for rw in self.remotes.values() {
                if rw.ui_state.mouse_locked && rw.session.is_connected() {
                    rw.session
                        .send_input(InputEventPayload::MouseMoveRel { dx: rdx, dy: rdy });
                    break;
                }
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        self.poll_tray(event_loop);

        let is_hub = self
            .hub
            .as_ref()
            .is_some_and(|hub| hub.window.id() == window_id);
        if is_hub {
            self.handle_hub_event(event_loop, event);
        } else if self.remotes.contains_key(&window_id) {
            self.handle_remote_event(window_id, event);
        }
    }
}

fn cursor_drop_target_for_remote(
    hwnd: isize,
    video_rect_px: [f32; 4],
    monitor_index: u32,
) -> Option<RemoteDropTarget> {
    use windows::Win32::{
        Foundation::{HWND, POINT},
        Graphics::Gdi::ScreenToClient,
        UI::WindowsAndMessaging::GetCursorPos,
    };

    let mut pt = POINT::default();
    unsafe {
        GetCursorPos(&mut pt).ok()?;
        if !ScreenToClient(HWND(hwnd as *mut std::ffi::c_void), &mut pt).as_bool() {
            return None;
        }
    }
    let [vx, vy, vw, vh] = video_rect_px;
    if vw <= 1.0 || vh <= 1.0 {
        return None;
    }
    let rx = pt.x as f32;
    let ry = pt.y as f32;
    if rx < vx || rx >= vx + vw || ry < vy || ry >= vy + vh {
        return None;
    }
    let x_norm = (((rx - vx) / vw).clamp(0.0, 1.0) * 65535.0).round() as u16;
    let y_norm = (((ry - vy) / vh).clamp(0.0, 1.0) * 65535.0).round() as u16;
    Some(RemoteDropTarget {
        monitor_index,
        x_norm,
        y_norm,
    })
}

fn open_rolling_log_file(file_name: &str) -> Option<std::sync::Arc<std::sync::Mutex<std::fs::File>>> {
    let dir = zerocast_net::ServerIdentity::default_config_dir()
        .ok()?
        .join("logs");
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

fn main() {
    zerocast_media::enable_per_monitor_dpi_awareness();
    let log_file = open_rolling_log_file("zerocast-app.log");
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .with_ansi(false)
        .with_writer(move || TeeLogWriter(log_file.clone()))
        .init();

    let event_loop = EventLoop::<AppWakeup>::with_user_event()
        .build()
        .expect("create event loop");
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();

    let mut app = ZeroCastApp::new(proxy);
    event_loop.run_app(&mut app).expect("run event loop");
}
