use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::c_void,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use zerocast_protocol::InputEventPayload;
use windows::Win32::{
    System::{
        StationsAndDesktops::{
            CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetThreadDesktop,
            GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
        },
        Threading::GetCurrentThreadId,
    },
    UI::{
        Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
            KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
            MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
            MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
            MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
            VIRTUAL_KEY,
        },
        WindowsAndMessaging::{
            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
        },
    },
};

use crate::InputError;

const XBUTTON1_DATA: u32 = 0x0001;
const XBUTTON2_DATA: u32 = 0x0002;
const DESKTOP_SYNC_INTERVAL: Duration = Duration::from_millis(200);
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
const INJECTOR_QUEUE_CAP: usize = 512;

/// Bounding rectangle of a physical monitor in virtual-desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorRect {
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
}

/// Maps normalized `(0..=65535)` coordinates within `monitor` into Win32 `MOUSEEVENTF_VIRTUALDESK` coordinates.
pub fn map_monitor_norm_to_virtual_desk(
    x_norm: u16,
    y_norm: u16,
    monitor: MonitorRect,
    virtual_origin_x: i32,
    virtual_origin_y: i32,
    virtual_width: i32,
    virtual_height: i32,
) -> (i32, i32) {
    if virtual_width <= 1 || virtual_height <= 1 || monitor.width == 0 || monitor.height == 0 {
        return (x_norm as i32, y_norm as i32);
    }
    let px = monitor.origin_x as f64
        + (x_norm as f64 / 65535.0) * monitor.width.saturating_sub(1) as f64;
    let py = monitor.origin_y as f64
        + (y_norm as f64 / 65535.0) * monitor.height.saturating_sub(1) as f64;
    let vx = (((px - virtual_origin_x as f64) / (virtual_width - 1) as f64) * 65535.0)
        .clamp(0.0, 65535.0)
        .round() as i32;
    let vy = (((py - virtual_origin_y as f64) / (virtual_height - 1) as f64) * 65535.0)
        .clamp(0.0, 65535.0)
        .round() as i32;
    (vx, vy)
}

#[derive(Default)]
struct PressedInputState {
    keys: HashSet<(u16, bool)>,
    buttons: HashSet<u8>,
}

impl PressedInputState {
    fn record(&mut self, event: &InputEventPayload) {
        match *event {
            InputEventPayload::KeyScancode {
                scancode,
                extended,
                pressed,
            } => {
                if pressed {
                    self.keys.insert((scancode, extended));
                } else {
                    self.keys.remove(&(scancode, extended));
                }
            }
            InputEventPayload::MouseButton { button, pressed } if button <= 4 => {
                if pressed {
                    self.buttons.insert(button);
                } else {
                    self.buttons.remove(&button);
                }
            }
            _ => {}
        }
    }

    fn drain_releases(&mut self) -> Vec<InputEventPayload> {
        let mut out = Vec::with_capacity(self.keys.len() + self.buttons.len());
        for (scancode, extended) in self.keys.drain() {
            out.push(InputEventPayload::KeyScancode {
                scancode,
                extended,
                pressed: false,
            });
        }
        for button in self.buttons.drain() {
            out.push(InputEventPayload::MouseButton {
                button,
                pressed: false,
            });
        }
        out
    }

    fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }
}

struct ThreadDesktopState {
    /// Handle we explicitly opened and assigned via `SetThreadDesktop` (never the initial system desktop).
    owned_hdesk: Option<isize>,
    last_check: Option<Instant>,
}

impl ThreadDesktopState {
    fn new() -> Self {
        Self {
            owned_hdesk: None,
            last_check: None,
        }
    }
}

impl Drop for ThreadDesktopState {
    fn drop(&mut self) {
        if let Some(raw) = self.owned_hdesk.take() {
            unsafe {
                let _ = CloseDesktop(HDESK(raw as *mut c_void));
            }
        }
    }
}

unsafe fn query_desktop_name(desk: HDESK) -> Option<String> {
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    let ok = unsafe {
        GetUserObjectInformationW(
            windows::Win32::Foundation::HANDLE(desk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            std::mem::size_of_val(&buf) as u32,
            Some(&mut needed),
        )
    };
    if ok.is_err() {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// Ensures the dedicated injector thread is attached to the active interactive input desktop (`Default` or `Winlogon`).
fn sync_thread_to_input_desktop(st: &mut ThreadDesktopState, force: bool) -> bool {
    if !force
        && let Some(last) = st.last_check
        && last.elapsed() < DESKTOP_SYNC_INTERVAL
    {
        return false;
    }
    st.last_check = Some(Instant::now());

    unsafe {
        let Ok(input_desk) = OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(MAXIMUM_ALLOWED),
        ) else {
            return false;
        };
        let current_desk = GetThreadDesktop(GetCurrentThreadId()).unwrap_or_default();
        let input_name = query_desktop_name(input_desk);
        let current_name = if current_desk.0.is_null() {
            None
        } else {
            query_desktop_name(current_desk)
        };

        if let (Some(in_n), Some(cur_n)) = (&input_name, &current_name)
            && in_n.eq_ignore_ascii_case(cur_n)
        {
            let _ = CloseDesktop(input_desk);
            return false;
        }

        if SetThreadDesktop(input_desk).is_ok() {
            if let Some(prev) = st.owned_hdesk.replace(input_desk.0 as isize) {
                let _ = CloseDesktop(HDESK(prev as *mut c_void));
            }
            true
        } else {
            let _ = CloseDesktop(input_desk);
            false
        }
    }
}

fn build_inputs(event: &InputEventPayload, monitor: Option<MonitorRect>) -> Vec<INPUT> {
    let mut out = Vec::with_capacity(2);
    match *event {
        InputEventPayload::MouseMoveRel { dx, dy } => out.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }),
        InputEventPayload::MouseMoveAbs { x_norm, y_norm } => {
            let mut dw_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE;
            let (vx, vy) = if let Some(mon) = monitor {
                dw_flags |= MOUSEEVENTF_VIRTUALDESK;
                unsafe {
                    map_monitor_norm_to_virtual_desk(
                        x_norm,
                        y_norm,
                        mon,
                        GetSystemMetrics(SM_XVIRTUALSCREEN),
                        GetSystemMetrics(SM_YVIRTUALSCREEN),
                        GetSystemMetrics(SM_CXVIRTUALSCREEN),
                        GetSystemMetrics(SM_CYVIRTUALSCREEN),
                    )
                }
            } else {
                (x_norm as i32, y_norm as i32)
            };
            out.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: vx,
                        dy: vy,
                        mouseData: 0,
                        dwFlags: dw_flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        InputEventPayload::MouseButton { button, pressed } => {
            let (dw_flags, mouse_data) = match (button, pressed) {
                (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                (0, false) => (MOUSEEVENTF_LEFTUP, 0),
                (1, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                (1, false) => (MOUSEEVENTF_RIGHTUP, 0),
                (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                (3, true) => (MOUSEEVENTF_XDOWN, XBUTTON1_DATA),
                (3, false) => (MOUSEEVENTF_XUP, XBUTTON1_DATA),
                (4, true) => (MOUSEEVENTF_XDOWN, XBUTTON2_DATA),
                (4, false) => (MOUSEEVENTF_XUP, XBUTTON2_DATA),
                _ => return out,
            };
            out.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: mouse_data,
                        dwFlags: dw_flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        InputEventPayload::MouseWheel { delta_x, delta_y } => {
            if delta_y != 0 {
                out.push(INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: 0,
                            dy: 0,
                            mouseData: (delta_y as i32) as u32,
                            dwFlags: MOUSEEVENTF_WHEEL,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
            if delta_x != 0 {
                out.push(INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: 0,
                            dy: 0,
                            mouseData: (delta_x as i32) as u32,
                            dwFlags: MOUSEEVENTF_HWHEEL,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
        }
        InputEventPayload::KeyScancode {
            scancode,
            extended,
            pressed,
        } => {
            let mut flags = KEYEVENTF_SCANCODE;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            out.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: scancode,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
    }
    out
}

fn send_inputs_on_thread(
    desk_state: &mut ThreadDesktopState,
    inputs: &[INPUT],
) -> Result<(), InputError> {
    if inputs.is_empty() {
        return Ok(());
    }
    let expected = inputs.len() as u32;
    sync_thread_to_input_desktop(desk_state, false);

    unsafe {
        let mut sent = SendInput(inputs, std::mem::size_of::<INPUT>() as i32);
        // Capture Win32 error immediately before OpenInputDesktop/CloseDesktop can overwrite it.
        let mut last_err = if sent != expected {
            Some(windows::core::Error::from_win32())
        } else {
            None
        };
        if sent != expected && sync_thread_to_input_desktop(desk_state, true) {
            sent = SendInput(inputs, std::mem::size_of::<INPUT>() as i32);
            last_err = if sent != expected {
                Some(windows::core::Error::from_win32())
            } else {
                None
            };
        }
        if sent != expected {
            return Err(InputError::InjectRejected {
                sent,
                expected,
                reason: last_err.map_or_else(|| "unknown error".to_string(), |e| e.to_string()),
            });
        }
    }
    Ok(())
}

enum InjectorMsg {
    Event {
        session_token: u32,
        event: InputEventPayload,
        monitor: Option<MonitorRect>,
    },
    ReleaseSession(u32),
}

impl InjectorMsg {
    fn is_motion(&self) -> bool {
        matches!(
            self,
            Self::Event {
                event: InputEventPayload::MouseMoveRel { .. }
                    | InputEventPayload::MouseMoveAbs { .. },
                ..
            }
        )
    }
}

struct InjectorQueue {
    items: VecDeque<InjectorMsg>,
    closed: bool,
}

fn drop_oldest_motion(items: &mut VecDeque<InjectorMsg>) -> bool {
    if let Some(pos) = items.iter().position(InjectorMsg::is_motion) {
        items.remove(pos);
        true
    } else {
        false
    }
}

/// Non-blocking bounded enqueue preserving clicks/keys/releases by dropping oldest motion first.
fn enqueue_injector_msg(
    q: &mut InjectorQueue,
    msg: InjectorMsg,
    cap: usize,
) -> Result<(), InputError> {
    if q.closed {
        return Err(InputError::InjectRejected {
            sent: 0,
            expected: 1,
            reason: "input injector thread disconnected".into(),
        });
    }
    match &msg {
        InjectorMsg::ReleaseSession(_) => {
            if q.items.len() >= cap {
                let _ = drop_oldest_motion(&mut q.items);
            }
            q.items.push_back(msg);
            Ok(())
        }
        _ if msg.is_motion() => {
            if q.items.len() >= cap && !drop_oldest_motion(&mut q.items) {
                return Ok(());
            }
            q.items.push_back(msg);
            Ok(())
        }
        _ => {
            if q.items.len() >= cap && !drop_oldest_motion(&mut q.items) {
                return Err(InputError::InjectRejected {
                    sent: 0,
                    expected: 1,
                    reason: "input injector queue full".into(),
                });
            }
            q.items.push_back(msg);
            Ok(())
        }
    }
}

/// Platform-agnostic remote input injection trait.
pub trait InputInjector: Send + Sync {
    fn inject(&self, event: &InputEventPayload) -> Result<(), InputError>;
}

/// Win32 `SendInput` injector hosted on a dedicated OS thread so `SetThreadDesktop` never mutates Tokio workers.
pub struct Win32InputInjector {
    queue: Arc<(Mutex<InjectorQueue>, Condvar)>,
    last_error: Arc<Mutex<Option<InputError>>>,
}

impl Drop for Win32InputInjector {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        lock.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
        cvar.notify_all();
    }
}

impl std::fmt::Debug for Win32InputInjector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Win32InputInjector").finish_non_exhaustive()
    }
}

impl Default for Win32InputInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl Win32InputInjector {
    pub fn new() -> Self {
        let queue = Arc::new((
            Mutex::new(InjectorQueue {
                items: VecDeque::with_capacity(INJECTOR_QUEUE_CAP),
                closed: false,
            }),
            Condvar::new(),
        ));
        let queue_bg = queue.clone();
        let last_error = Arc::new(Mutex::new(None));
        let last_error_bg = last_error.clone();

        let _ = std::thread::Builder::new()
            .name("zerocast-input-injector".into())
            .spawn(move || {
                let mut desk_state = ThreadDesktopState::new();
                let mut pressed_by_session: HashMap<u32, PressedInputState> = HashMap::new();
                let (lock, cvar) = &*queue_bg;

                loop {
                    let msg = {
                        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while q.items.is_empty() && !q.closed {
                            q = cvar.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                        match q.items.pop_front() {
                            Some(m) => m,
                            None => break,
                        }
                    };
                    match msg {
                        InjectorMsg::Event {
                            session_token,
                            event,
                            monitor,
                        } => {
                            let inputs = build_inputs(&event, monitor);
                            if !inputs.is_empty() {
                                let res = send_inputs_on_thread(&mut desk_state, &inputs);
                                match res {
                                    Ok(()) => {
                                        let entry =
                                            pressed_by_session.entry(session_token).or_default();
                                        entry.record(&event);
                                        if entry.is_empty() {
                                            pressed_by_session.remove(&session_token);
                                        }
                                    }
                                    Err(err) => {
                                        *last_error_bg.lock().unwrap_or_else(|e| e.into_inner()) =
                                            Some(err);
                                    }
                                }
                            }
                        }
                        InjectorMsg::ReleaseSession(session_token) => {
                            if let Some(mut state) = pressed_by_session.remove(&session_token) {
                                for rel in state.drain_releases() {
                                    let inputs = build_inputs(&rel, None);
                                    let _ = send_inputs_on_thread(&mut desk_state, &inputs);
                                }
                            }
                        }
                    }
                }

                // Release all remaining held keys/buttons when injector shuts down.
                for (_, mut state) in pressed_by_session.drain() {
                    for rel in state.drain_releases() {
                        let inputs = build_inputs(&rel, None);
                        let _ = send_inputs_on_thread(&mut desk_state, &inputs);
                    }
                }
            });

        Self { queue, last_error }
    }

    pub fn inject_for_session(
        &self,
        session_token: u32,
        event: &InputEventPayload,
        monitor: Option<MonitorRect>,
    ) -> Result<(), InputError> {
        let msg = InjectorMsg::Event {
            session_token,
            event: event.clone(),
            monitor,
        };
        let (lock, cvar) = &*self.queue;
        let res = {
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            enqueue_injector_msg(&mut q, msg, INJECTOR_QUEUE_CAP)
        };
        if res.is_ok() {
            cvar.notify_one();
        }
        res?;

        if let Some(err) = self.last_error.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return Err(err);
        }
        Ok(())
    }

    pub fn release_session(&self, session_token: u32) {
        let (lock, cvar) = &*self.queue;
        let res = {
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            enqueue_injector_msg(&mut q, InjectorMsg::ReleaseSession(session_token), INJECTOR_QUEUE_CAP)
        };
        if res.is_ok() {
            cvar.notify_one();
        }
    }
}

impl InputInjector for Win32InputInjector {
    fn inject(&self, event: &InputEventPayload) -> Result<(), InputError> {
        self.inject_for_session(0, event, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_monitor_norm_handles_single_dual_negative_vertical_and_degenerate() {
        let single = MonitorRect {
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(
            map_monitor_norm_to_virtual_desk(0, 0, single, 0, 0, 1920, 1080),
            (0, 0)
        );
        assert_eq!(
            map_monitor_norm_to_virtual_desk(65535, 65535, single, 0, 0, 1920, 1080),
            (65535, 65535)
        );

        // Dual horizontal: primary 1920x1080 at (0,0), secondary 1920x1080 at (1920,0).
        let right = MonitorRect {
            origin_x: 1920,
            origin_y: 0,
            width: 1920,
            height: 1080,
        };
        let (rx0, ry0) = map_monitor_norm_to_virtual_desk(0, 0, right, 0, 0, 3840, 1080);
        assert!((rx0 - 32776).abs() <= 2, "expected right origin ~32776, got {rx0}");
        assert_eq!(ry0, 0);
        assert_eq!(
            map_monitor_norm_to_virtual_desk(65535, 65535, right, 0, 0, 3840, 1080),
            (65535, 65535)
        );

        // Negative-origin left monitor: 1920x1080 at (-1920, 0), virtual width 3840 starting at -1920.
        let left = MonitorRect {
            origin_x: -1920,
            origin_y: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(
            map_monitor_norm_to_virtual_desk(0, 0, left, -1920, 0, 3840, 1080),
            (0, 0)
        );
        let (lx_max, _) = map_monitor_norm_to_virtual_desk(65535, 0, left, -1920, 0, 3840, 1080);
        assert!((lx_max - 32759).abs() <= 2, "expected left right-edge ~32759, got {lx_max}");

        // Vertical stack: bottom 1920x1080 at (0, 1080), virtual height 2160.
        let bottom = MonitorRect {
            origin_x: 0,
            origin_y: 1080,
            width: 1920,
            height: 1080,
        };
        let (_, by0) = map_monitor_norm_to_virtual_desk(0, 0, bottom, 0, 0, 1920, 2160);
        assert!((by0 - 32783).abs() <= 2, "expected bottom origin ~32783, got {by0}");

        // Degenerate virtual screen falls back to raw normalized coordinates.
        assert_eq!(
            map_monitor_norm_to_virtual_desk(1234, 5678, single, 0, 0, 0, 1080),
            (1234, 5678)
        );
    }

    #[test]
    fn pressed_input_state_tracks_and_drains_releases() {
        let mut st = PressedInputState::default();
        st.record(&InputEventPayload::KeyScancode {
            scancode: 0x1D,
            extended: false,
            pressed: true,
        });
        st.record(&InputEventPayload::KeyScancode {
            scancode: 0x1D,
            extended: false,
            pressed: true,
        });
        st.record(&InputEventPayload::KeyScancode {
            scancode: 0x38,
            extended: true,
            pressed: true,
        });
        st.record(&InputEventPayload::KeyScancode {
            scancode: 0x38,
            extended: true,
            pressed: false,
        });
        st.record(&InputEventPayload::MouseButton {
            button: 0,
            pressed: true,
        });
        st.record(&InputEventPayload::MouseButton {
            button: 1,
            pressed: true,
        });
        st.record(&InputEventPayload::MouseButton {
            button: 1,
            pressed: false,
        });

        let releases = st.drain_releases();
        assert_eq!(releases.len(), 2);
        assert!(releases.contains(&InputEventPayload::KeyScancode {
            scancode: 0x1D,
            extended: false,
            pressed: false,
        }));
        assert!(releases.contains(&InputEventPayload::MouseButton {
            button: 0,
            pressed: false,
        }));
        assert!(st.is_empty());
    }

    #[test]
    fn mouse_move_abs_sets_virtualdesk_only_when_monitor_is_some() {
        let ev = InputEventPayload::MouseMoveAbs {
            x_norm: 32768,
            y_norm: 32768,
        };
        let without_mon = build_inputs(&ev, None);
        let flags_none = unsafe { without_mon[0].Anonymous.mi.dwFlags };
        assert!(!flags_none.contains(MOUSEEVENTF_VIRTUALDESK));
        assert!(flags_none.contains(MOUSEEVENTF_ABSOLUTE));

        let with_mon = build_inputs(
            &ev,
            Some(MonitorRect {
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            }),
        );
        let flags_some = unsafe { with_mon[0].Anonymous.mi.dwFlags };
        assert!(flags_some.contains(MOUSEEVENTF_VIRTUALDESK));
    }

    #[test]
    fn enqueue_injector_msg_is_non_blocking_and_drops_oldest_motion() {
        let mut q = InjectorQueue {
            items: VecDeque::new(),
            closed: false,
        };
        let motion = |dx| InjectorMsg::Event {
            session_token: 1,
            event: InputEventPayload::MouseMoveRel { dx, dy: 0 },
            monitor: None,
        };
        let click = InjectorMsg::Event {
            session_token: 1,
            event: InputEventPayload::MouseButton {
                button: 0,
                pressed: true,
            },
            monitor: None,
        };

        enqueue_injector_msg(&mut q, motion(1), 2).unwrap();
        enqueue_injector_msg(&mut q, motion(2), 2).unwrap();
        // Adding a 3rd motion drops oldest motion(1).
        enqueue_injector_msg(&mut q, motion(3), 2).unwrap();
        assert_eq!(q.items.len(), 2);

        // Click evicts motion(2) to make room.
        enqueue_injector_msg(&mut q, click, 2).unwrap();
        assert_eq!(q.items.len(), 2);

        // Fill completely with non-motion events -> next non-motion returns Err immediately.
        let click2 = InjectorMsg::Event {
            session_token: 1,
            event: InputEventPayload::MouseButton {
                button: 0,
                pressed: false,
            },
            monitor: None,
        };
        enqueue_injector_msg(&mut q, click2, 2).unwrap();
        let click3 = InjectorMsg::Event {
            session_token: 1,
            event: InputEventPayload::MouseButton {
                button: 1,
                pressed: true,
            },
            monitor: None,
        };
        assert!(enqueue_injector_msg(&mut q, click3, 2).is_err());
    }
}
