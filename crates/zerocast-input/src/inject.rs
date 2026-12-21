use std::{
    cell::RefCell,
    ffi::c_void,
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
    UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
        MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
    },
};

use crate::InputError;

const XBUTTON1_DATA: u32 = 0x0001;
const XBUTTON2_DATA: u32 = 0x0002;
const DESKTOP_SYNC_INTERVAL: Duration = Duration::from_millis(200);
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;

struct ThreadDesktopState {
    /// Handle we explicitly opened and assigned via `SetThreadDesktop` (never the initial system desktop).
    owned_hdesk: Option<isize>,
    last_check: Option<Instant>,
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

thread_local! {
    static THREAD_DESKTOP: RefCell<ThreadDesktopState> = const {
        RefCell::new(ThreadDesktopState {
            owned_hdesk: None,
            last_check: None,
        })
    };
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

/// Ensures the calling thread is attached to the active interactive input desktop (`Default` or `Winlogon`).
fn sync_thread_to_input_desktop(force: bool) -> bool {
    THREAD_DESKTOP.with(|cell| {
        let mut st = cell.borrow_mut();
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
    })
}

/// Platform-agnostic remote input injection trait.
pub trait InputInjector: Send + Sync {
    fn inject(&self, event: &InputEventPayload) -> Result<(), InputError>;
}

/// Win32 `SendInput` injector supporting scancodes, relative deltas, and absolute virtual-desktop positioning.
#[derive(Debug, Default)]
pub struct Win32InputInjector;

impl InputInjector for Win32InputInjector {
    fn inject(&self, event: &InputEventPayload) -> Result<(), InputError> {
        let input = match *event {
            InputEventPayload::MouseMoveRel { dx, dy } => INPUT {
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
            },
            InputEventPayload::MouseMoveAbs { x_norm, y_norm } => INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: x_norm as i32,
                        dy: y_norm as i32,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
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
                    _ => return Ok(()),
                };
                INPUT {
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
                }
            }
            InputEventPayload::MouseWheel { delta_x, delta_y } => {
                if delta_y != 0 {
                    INPUT {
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
                    }
                } else if delta_x != 0 {
                    INPUT {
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
                    }
                } else {
                    return Ok(());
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
                INPUT {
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
                }
            }
        };

        sync_thread_to_input_desktop(false);

        unsafe {
            let mut sent = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
            if sent != 1 && sync_thread_to_input_desktop(true) {
                sent = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
            }
            if sent != 1 {
                let last_err = windows::core::Error::from_win32();
                return Err(InputError::InjectRejected {
                    sent,
                    expected: 1,
                    reason: last_err.to_string(),
                });
            }
        }
        Ok(())
    }
}
