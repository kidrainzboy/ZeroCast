use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::ClientToScreen,
    UI::WindowsAndMessaging::{ClipCursor, GetClientRect, ShowCursor},
};

use crate::InputError;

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
