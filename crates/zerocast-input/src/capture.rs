use zerocast_protocol::InputEventPayload;
use windows::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::ClientToScreen,
    Foundation::POINT,
    UI::{
        Input::{
            GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
            RID_INPUT, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE,
            RegisterRawInputDevices,
        },
        WindowsAndMessaging::{
            ClipCursor, GetClientRect, RI_KEY_BREAK, RI_KEY_E0, RI_MOUSE_BUTTON_4_DOWN,
            RI_MOUSE_BUTTON_4_UP, RI_MOUSE_BUTTON_5_DOWN, RI_MOUSE_BUTTON_5_UP,
            RI_MOUSE_HWHEEL, RI_MOUSE_LEFT_BUTTON_DOWN, RI_MOUSE_LEFT_BUTTON_UP,
            RI_MOUSE_MIDDLE_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_UP, RI_MOUSE_RIGHT_BUTTON_DOWN,
            RI_MOUSE_RIGHT_BUTTON_UP, RI_MOUSE_WHEEL, ShowCursor,
        },
    },
};

use crate::InputError;

const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;
const HID_USAGE_GENERIC_KEYBOARD: u16 = 0x06;
const MOUSE_MOVE_ABSOLUTE: u16 = 0x01;

/// Registers `hwnd` to receive `WM_INPUT` raw mouse and keyboard events.
pub fn register_raw_input(hwnd: isize, enable: bool) -> Result<(), InputError> {
    unsafe {
        let flags = if enable { Default::default() } else { RIDEV_REMOVE };
        let target = if enable {
            HWND(hwnd as *mut _)
        } else {
            HWND::default()
        };
        let devices = [
            RAWINPUTDEVICE {
                usUsagePage: HID_USAGE_PAGE_GENERIC,
                usUsage: HID_USAGE_GENERIC_MOUSE,
                dwFlags: flags,
                hwndTarget: target,
            },
            RAWINPUTDEVICE {
                usUsagePage: HID_USAGE_PAGE_GENERIC,
                usUsage: HID_USAGE_GENERIC_KEYBOARD,
                dwFlags: flags,
                hwndTarget: target,
            },
        ];
        RegisterRawInputDevices(&devices, std::mem::size_of::<RAWINPUTDEVICE>() as u32)?;
        Ok(())
    }
}

/// Parses one `WM_INPUT` `LPARAM` (`HRAWINPUT`) into zero or more [`InputEventPayload`]s.
pub fn parse_wm_input(lparam: isize) -> Result<Vec<InputEventPayload>, InputError> {
    unsafe {
        let hraw = HRAWINPUT(lparam as *mut _);
        let mut size = 0u32;
        let header_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
        GetRawInputData(hraw, RID_INPUT, None, &mut size, header_size);
        if size == 0 {
            return Ok(Vec::new());
        }

        let mut buf = vec![0u8; size as usize];
        let read = GetRawInputData(
            hraw,
            RID_INPUT,
            Some(buf.as_mut_ptr().cast()),
            &mut size,
            header_size,
        );
        if read == u32::MAX || (read as usize) < std::mem::size_of::<RAWINPUTHEADER>() {
            return Ok(Vec::new());
        }

        let raw = &*(buf.as_ptr().cast::<RAWINPUT>());
        let mut events = Vec::new();

        if raw.header.dwType == RIM_TYPEMOUSE.0 {
            let mouse = raw.data.mouse;
            let is_abs = (mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE) != 0;
            if !is_abs && (mouse.lLastX != 0 || mouse.lLastY != 0) {
                events.push(InputEventPayload::MouseMoveRel {
                    dx: mouse.lLastX,
                    dy: mouse.lLastY,
                });
            }

            let btn_flags = mouse.Anonymous.Anonymous.usButtonFlags as u32;
            let button_pairs = [
                (RI_MOUSE_LEFT_BUTTON_DOWN, 0u8, true),
                (RI_MOUSE_LEFT_BUTTON_UP, 0u8, false),
                (RI_MOUSE_RIGHT_BUTTON_DOWN, 1u8, true),
                (RI_MOUSE_RIGHT_BUTTON_UP, 1u8, false),
                (RI_MOUSE_MIDDLE_BUTTON_DOWN, 2u8, true),
                (RI_MOUSE_MIDDLE_BUTTON_UP, 2u8, false),
                (RI_MOUSE_BUTTON_4_DOWN, 3u8, true),
                (RI_MOUSE_BUTTON_4_UP, 3u8, false),
                (RI_MOUSE_BUTTON_5_DOWN, 4u8, true),
                (RI_MOUSE_BUTTON_5_UP, 4u8, false),
            ];
            for (mask, btn, pressed) in button_pairs {
                if (btn_flags & mask) != 0 {
                    events.push(InputEventPayload::MouseButton {
                        button: btn,
                        pressed,
                    });
                }
            }

            if (btn_flags & RI_MOUSE_WHEEL) != 0 {
                let delta = mouse.Anonymous.Anonymous.usButtonData as i16;
                events.push(InputEventPayload::MouseWheel {
                    delta_x: 0,
                    delta_y: delta,
                });
            }
            if (btn_flags & RI_MOUSE_HWHEEL) != 0 {
                let delta = mouse.Anonymous.Anonymous.usButtonData as i16;
                events.push(InputEventPayload::MouseWheel {
                    delta_x: delta,
                    delta_y: 0,
                });
            }
        } else if raw.header.dwType == RIM_TYPEKEYBOARD.0 {
            let kb = raw.data.keyboard;
            let scancode = kb.MakeCode;
            if scancode != 0 {
                let flags = kb.Flags as u32;
                let extended = (flags & RI_KEY_E0) != 0;
                let pressed = (flags & RI_KEY_BREAK) == 0;
                events.push(InputEventPayload::KeyScancode {
                    scancode,
                    extended,
                    pressed,
                });
            }
        }

        Ok(events)
    }
}

/// Confines and hides the cursor inside `hwnd` when relative mouse lock is active.
pub fn set_cursor_lock(hwnd: isize, locked: bool) -> Result<(), InputError> {
    unsafe {
        if locked {
            let h = HWND(hwnd as *mut _);
            let mut rect = RECT::default();
            GetClientRect(h, &mut rect)?;
            let mut tl = POINT {
                x: rect.left,
                y: rect.top,
            };
            let mut br = POINT {
                x: rect.right,
                y: rect.bottom,
            };
            let _ = ClientToScreen(h, &mut tl);
            let _ = ClientToScreen(h, &mut br);
            let clip = RECT {
                left: tl.x,
                top: tl.y,
                right: br.x,
                bottom: br.y,
            };
            ClipCursor(Some(&clip))?;
            while ShowCursor(false) >= 0 {}
        } else {
            let _ = ClipCursor(None);
            while ShowCursor(true) < 0 {}
        }
        Ok(())
    }
}
