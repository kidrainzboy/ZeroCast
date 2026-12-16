#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod egui_d3d11;
mod i18n;
mod renderer;
mod session;
mod settings;
mod theme;
mod tray;
mod ui;

use std::{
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
    window::{CursorGrabMode, Window, WindowAttributes, WindowId},
};
use zerocast_input::set_cursor_lock;
use zerocast_protocol::InputEventPayload;

use crate::{
    egui_d3d11::EguiD3D11Painter,
    renderer::D3D11ViewportRenderer,
    session::{AppWakeup, ConnectionState, SessionBridge},
    tray::{SystemTrayState, TrayAction},
    ui::{AppUiState, make_abs_mouse_event, physical_key_to_scancode, winit_button_to_index},
};

struct ZeroCastApp {
    proxy: winit::event_loop::EventLoopProxy<AppWakeup>,
    window: Option<Arc<Window>>,
    hwnd: isize,
    renderer: Option<D3D11ViewportRenderer>,
    painter: Option<EguiD3D11Painter>,
    egui_ctx: egui::Context,
    egui_state: Option<egui_winit::State>,
    bridge: Option<SessionBridge>,
    tray: Option<SystemTrayState>,
    ui_state: AppUiState,
    modifiers: ModifiersState,
    next_repaint_at: Option<Instant>,
}

impl ZeroCastApp {
    fn new(proxy: winit::event_loop::EventLoopProxy<AppWakeup>) -> Self {
        Self {
            proxy,
            window: None,
            hwnd: 0,
            renderer: None,
            painter: None,
            egui_ctx: egui::Context::default(),
            egui_state: None,
            bridge: None,
            tray: None,
            ui_state: AppUiState::default(),
            modifiers: ModifiersState::empty(),
            next_repaint_at: None,
        }
    }

    fn apply_mouse_lock(&mut self, locked: bool) {
        self.ui_state.mouse_locked = locked;
        if let Some(win) = &self.window {
            if locked {
                let _ = win
                    .set_cursor_grab(CursorGrabMode::Locked)
                    .or_else(|_| win.set_cursor_grab(CursorGrabMode::Confined));
                win.set_cursor_visible(false);
            } else {
                let _ = win.set_cursor_grab(CursorGrabMode::None);
                win.set_cursor_visible(true);
            }
        }
        if self.hwnd != 0 {
            let _ = set_cursor_lock(self.hwnd, locked);
        }
    }

    fn is_connected(&self) -> bool {
        self.bridge
            .as_ref()
            .is_some_and(|b| matches!(*b.state.read(), ConnectionState::Connected { .. }))
    }

    fn poll_tray(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(tray) = &self.tray
            && let Some(action) = tray.poll_action()
        {
            match action {
                TrayAction::Show => {
                    if let Some(win) = &self.window {
                        win.set_visible(true);
                        win.focus_window();
                        win.request_redraw();
                    }
                }
                TrayAction::Quit => {
                    self.apply_mouse_lock(false);
                    if let Some(b) = &self.bridge {
                        b.shutdown();
                    }
                    event_loop.exit();
                }
            }
        }
    }
}

impl ApplicationHandler<AppWakeup> for ZeroCastApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = WindowAttributes::default()
            .with_title("ZeroCast")
            .with_inner_size(LogicalSize::new(1280.0, 780.0));
        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .expect("create main window"),
        );

        let hwnd = match window.window_handle().expect("window handle").as_raw() {
            RawWindowHandle::Win32(h) => h.hwnd.get(),
            other => panic!("unsupported window handle: {other:?}"),
        };

        let size = window.inner_size();
        let renderer = D3D11ViewportRenderer::new(hwnd, size.width, size.height)
            .expect("initialize Direct D3D11 SwapChain renderer");
        let painter = EguiD3D11Painter::new(&renderer.ctx.device).expect("init egui D3D11 painter");
        let bridge = SessionBridge::start(renderer.ctx.clone(), self.proxy.clone());

        let tray = match SystemTrayState::create(self.ui_state.settings.language) {
            Ok(t) => Some(t),
            Err(err) => {
                warn!(?err, "failed to create system tray icon");
                None
            }
        };

        theme::setup_theme(&self.egui_ctx, self.ui_state.settings.theme_mode);
        let repaint_proxy = self.proxy.clone();
        self.egui_ctx.set_request_repaint_callback(move |info| {
            if info.delay <= Duration::from_millis(8) {
                let _ = repaint_proxy.send_event(AppWakeup::Repaint);
            } else {
                let proxy_delayed = repaint_proxy.clone();
                let delay = info.delay;
                std::thread::spawn(move || {
                    std::thread::sleep(delay);
                    let _ = proxy_delayed.send_event(AppWakeup::Repaint);
                });
            }
        });

        let egui_state = egui_winit::State::new(
            self.egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            None,
        );

        window.request_redraw();
        self.window = Some(window);
        self.hwnd = hwnd;
        self.renderer = Some(renderer);
        self.painter = Some(painter);
        self.egui_state = Some(egui_state);
        self.bridge = Some(bridge);
        self.tray = tray;
        info!("ZeroCast Pure-Rust D3D11 + shadcn-egui viewport + System Tray ready");
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.poll_tray(event_loop);
        if let Some(at) = self.next_repaint_at {
            if Instant::now() >= at {
                self.next_repaint_at = None;
                if let Some(win) = &self.window {
                    win.request_redraw();
                }
                event_loop.set_control_flow(ControlFlow::Wait);
            } else {
                event_loop.set_control_flow(ControlFlow::WaitUntil(at));
            }
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: AppWakeup) {
        if let Some(win) = &self.window {
            win.request_redraw();
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        if self.ui_state.mouse_locked
            && self.is_connected()
            && let DeviceEvent::MouseMotion { delta: (dx, dy) } = event
            && let Some(bridge) = &self.bridge
        {
            let rdx = dx.round() as i32;
            let rdy = dy.round() as i32;
            if rdx != 0 || rdy != 0 {
                bridge.send_input(InputEventPayload::MouseMoveRel { dx: rdx, dy: rdy });
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        self.poll_tray(event_loop);

        let mut egui_consumed = false;
        if let (Some(win), Some(es)) = (&self.window, &mut self.egui_state) {
            let resp = es.on_window_event(win, &event);
            egui_consumed = resp.consumed && !self.ui_state.mouse_locked;
            if resp.repaint {
                win.request_redraw();
            }
        }

        match event {
            WindowEvent::CloseRequested => {
                self.apply_mouse_lock(false);
                if self.tray.is_some()
                    && let Some(win) = &self.window
                {
                    // Hide to System Tray so Host/Sync background tasks stay active.
                    win.set_visible(false);
                    return;
                }
                if let Some(b) = &self.bridge {
                    b.shutdown();
                }
                event_loop.exit();
            }
            WindowEvent::DroppedFile(path) => {
                if self.is_connected()
                    && let Some(bridge) = &self.bridge
                {
                    info!(file = %path.display(), "dropped file queued for resumable QUIC transfer");
                    bridge.send_file(path);
                } else {
                    self.ui_state.adhoc_file_path = path.display().to_string();
                }
            }
            WindowEvent::Resized(new_size) => {
                if let Some(r) = &mut self.renderer
                    && new_size.width > 0
                    && new_size.height > 0
                {
                    let _ = r.resize(new_size.width, new_size.height);
                }
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                self.modifiers = new_mods.state();
            }
            WindowEvent::Focused(false) => {
                if self.ui_state.mouse_locked {
                    self.apply_mouse_lock(false);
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
                    && self.modifiers.control_key()
                    && self.modifiers.alt_key()
                    && self.is_connected()
                {
                    match physical_key {
                        PhysicalKey::Code(KeyCode::ShiftLeft | KeyCode::ShiftRight) => {
                            self.apply_mouse_lock(!self.ui_state.mouse_locked);
                            return;
                        }
                        PhysicalKey::Code(KeyCode::KeyH) => {
                            self.ui_state.show_hud = !self.ui_state.show_hud;
                            if let Some(w) = &self.window {
                                w.request_redraw();
                            }
                            return;
                        }
                        _ => {}
                    }
                }

                if self.is_connected()
                    && (!egui_consumed || self.ui_state.mouse_locked)
                    && let Some((scancode, extended)) = physical_key_to_scancode(physical_key)
                    && let Some(bridge) = &self.bridge
                {
                    bridge.send_input(InputEventPayload::KeyScancode {
                        scancode,
                        extended,
                        pressed,
                    });
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if self.is_connected()
                    && !self.ui_state.mouse_locked
                    && !egui_consumed
                    && let (Some(r), Some(bridge)) = (&self.renderer, &self.bridge)
                    && let Some(evt) = make_abs_mouse_event(position.x, position.y, r.video_rect_px)
                {
                    bridge.send_input(evt);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if self.is_connected()
                    && (!egui_consumed || self.ui_state.mouse_locked)
                    && let Some(btn_idx) = winit_button_to_index(button)
                    && let Some(bridge) = &self.bridge
                {
                    bridge.send_input(InputEventPayload::MouseButton {
                        button: btn_idx,
                        pressed: state == ElementState::Pressed,
                    });
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if self.is_connected()
                    && (!egui_consumed || self.ui_state.mouse_locked)
                    && let Some(bridge) = &self.bridge
                {
                    let (dx, dy) = match delta {
                        MouseScrollDelta::LineDelta(x, y) => {
                            ((x * 120.0) as i16, (y * 120.0) as i16)
                        }
                        MouseScrollDelta::PixelDelta(p) => (p.x as i16, p.y as i16),
                    };
                    if dx != 0 || dy != 0 {
                        bridge.send_input(InputEventPayload::MouseWheel {
                            delta_x: dx,
                            delta_y: dy,
                        });
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                let (Some(win), Some(renderer), Some(painter), Some(es), Some(bridge)) = (
                    &self.window,
                    &mut self.renderer,
                    &mut self.painter,
                    &mut self.egui_state,
                    &self.bridge,
                ) else {
                    return;
                };

                let raw_input = es.take_egui_input(win);
                let mut ui_actions = ui::UiFrameActions::default();
                let full_output = self.egui_ctx.run_ui(raw_input, |ui| {
                    ui_actions = self.ui_state.draw(ui, bridge);
                });
                es.handle_platform_output(win, full_output.platform_output);

                let delay = full_output
                    .viewport_output
                    .get(&egui::ViewportId::ROOT)
                    .map(|v| v.repaint_delay)
                    .unwrap_or(Duration::MAX);
                self.next_repaint_at = if delay < Duration::from_secs(60) {
                    Some(Instant::now() + delay.max(Duration::from_millis(8)))
                } else {
                    None
                };

                let primitives = self
                    .egui_ctx
                    .tessellate(full_output.shapes, full_output.pixels_per_point);

                let is_connected = matches!(
                    *bridge.state.read(),
                    ConnectionState::Connected { .. }
                );
                let frame_opt = if is_connected {
                    bridge.latest_frame.lock().clone()
                } else {
                    None
                };
                let nv12_ref = frame_opt
                    .as_ref()
                    .map(|f| (&f.texture, f.width, f.height));

                let render_res = renderer.render_frame(
                    nv12_ref,
                    self.ui_state.settings.vsync,
                    |device, context, screen_px| {
                        painter.upload_textures(device, context, &full_output.textures_delta)?;
                        let res = painter.paint(
                            device,
                            context,
                            screen_px,
                            full_output.pixels_per_point,
                            &primitives,
                        );
                        painter.free_textures(&full_output.textures_delta);
                        res
                    },
                );
                if let Err(err) = render_res {
                    error!(?err, "render_frame error; attempting D3D11 SwapChain recovery");
                    let sz = win.inner_size();
                    if let Ok(new_r) =
                        D3D11ViewportRenderer::new(self.hwnd, sz.width, sz.height)
                        && let Ok(new_p) = EguiD3D11Painter::new(&new_r.ctx.device)
                    {
                        self.renderer = Some(new_r);
                        self.painter = Some(new_p);
                    }
                }

                if let Some(new_lock) = ui_actions.toggle_mouse_lock {
                    self.apply_mouse_lock(new_lock);
                }
                if let Some(new_lang) = ui_actions.new_language
                    && let Some(tray) = &self.tray
                {
                    tray.set_language(new_lang);
                }
            }
            _ => {}
        }
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let event_loop = EventLoop::<AppWakeup>::with_user_event()
        .build()
        .expect("create event loop");
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();

    let mut app = ZeroCastApp::new(proxy);
    event_loop.run_app(&mut app).expect("run event loop");
}
