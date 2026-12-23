use std::path::{Path, PathBuf};

use zerocast_media::enumerate_monitors;
use zerocast_protocol::MonitorInfo;
use zerocast_sync::RemoteDropTarget;

const ERR_NOT_EXPLORER_OR_DESKTOP: &str =
    "Chỉ hỗ trợ kéo thả vào cửa sổ File Explorer hoặc Desktop trên máy từ xa.";
const ERR_VIRTUAL_FOLDER: &str =
    "Thư mục đang mở không phải thư mục lưu trữ thật (ví dụ This PC / Home). Hãy mở một thư mục cụ thể hoặc thả ra Desktop.";

/// Maps normalized coordinates (0..=65535) inside `monitor` to physical desktop pixels.
pub fn norm_to_screen_point(monitor: &MonitorInfo, x_norm: u16, y_norm: u16) -> (i32, i32) {
    let w = monitor.width.saturating_sub(1) as f64;
    let h = monitor.height.saturating_sub(1) as f64;
    let x = monitor.origin_x + ((x_norm as f64 / 65535.0) * w).round() as i32;
    let y = monitor.origin_y + ((y_norm as f64 / 65535.0) * h).round() as i32;
    (x, y)
}

/// Resolves a remote drag-and-drop position strictly to the real filesystem folder under the cursor
/// (an active File Explorer tab or the Windows Desktop). Returns `Err` if dropped anywhere else.
pub fn resolve_remote_drop_folder(
    target: RemoteDropTarget,
    fallback_monitors: &[MonitorInfo],
) -> Result<PathBuf, String> {
    let live_monitors = enumerate_monitors().ok().filter(|m| !m.is_empty());
    let monitors = live_monitors.as_deref().unwrap_or(fallback_monitors);
    let monitor = monitors
        .iter()
        .find(|m| m.index == target.monitor_index)
        .ok_or_else(|| {
            format!(
                "Không tìm thấy màn hình đích #{} trên máy Server.",
                target.monitor_index
            )
        })?;

    let (screen_x, screen_y) = norm_to_screen_point(monitor, target.x_norm, target.y_norm);

    // Run COM/Shell inspection on a dedicated STA thread to avoid interfering with Tokio MTA workers.
    std::thread::spawn(move || resolve_folder_at_point_sta(screen_x, screen_y))
        .join()
        .map_err(|_| "Không thể kiểm tra vị trí cửa sổ đích trên máy Server.".to_string())?
}

struct ComStaGuard(bool);

impl ComStaGuard {
    fn init() -> Result<Self, String> {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            Ok(Self(true))
        } else {
            Err(format!("Không thể khởi tạo COM (0x{:08X}).", hr.0 as u32))
        }
    }
}

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

struct CoTaskMemGuard(*mut std::ffi::c_void);

impl Drop for CoTaskMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows::Win32::System::Com::CoTaskMemFree(Some(self.0));
            }
        }
    }
}

fn hwnd_class_name(hwnd: windows::Win32::Foundation::HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { windows::Win32::UI::WindowsAndMessaging::GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

fn is_running_as_local_system() -> bool {
    zerocast_net::secrets::current_user_sid_string().is_ok_and(|sid| sid == "S-1-5-18")
}

struct HandleGuard(windows::Win32::Foundation::HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

fn resolve_desktop_dir() -> Result<PathBuf, String> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
    use windows::Win32::UI::Shell::{FOLDERID_Desktop, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

    let mut _token_guard = None;
    let token_handle = if is_running_as_local_system() {
        let session_id = unsafe { WTSGetActiveConsoleSessionId() };
        if session_id == u32::MAX {
            return Err(
                "Không có phiên người dùng đang hoạt động để thả tệp ra Desktop.".to_string(),
            );
        }
        let mut user_token = HANDLE::default();
        unsafe { WTSQueryUserToken(session_id, &mut user_token) }.map_err(|e| {
            format!(
                "Không truy vấn được token phiên người dùng để lấy Desktop khi chạy dưới Windows Service: {e}"
            )
        })?;
        _token_guard = Some(HandleGuard(user_token));
        user_token
    } else {
        HANDLE::default()
    };

    let pwstr = unsafe { SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, token_handle) }
        .map_err(|e| format!("Không lấy được đường dẫn Desktop: {e}"))?;
    let _guard = CoTaskMemGuard(pwstr.0 as *mut std::ffi::c_void);
    let path_str = unsafe { pwstr.to_string() }
        .map_err(|e| format!("Đường dẫn Desktop không hợp lệ: {e}"))?;
    let path = PathBuf::from(path_str);
    if path.is_dir() {
        Ok(path)
    } else {
        Err("Không truy cập được thư mục Desktop trên máy Server.".to_string())
    }
}

fn find_active_explorer_tab_hwnd(
    root_hwnd: windows::Win32::Foundation::HWND,
    hit_hwnd: windows::Win32::Foundation::HWND,
) -> Option<windows::Win32::Foundation::HWND> {
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, GetParent, IsWindowVisible};
    use windows::core::w;

    // 1. Walk up from the hit HWND in case the drop landed directly inside a ShellTabWindowClass child.
    let mut cur = hit_hwnd;
    for _ in 0..16 {
        if cur.0.is_null() {
            break;
        }
        if hwnd_class_name(cur) == "ShellTabWindowClass" {
            return Some(cur);
        }
        if cur == root_hwnd {
            break;
        }
        match unsafe { GetParent(cur) } {
            Ok(parent) if parent != cur => cur = parent,
            _ => break,
        }
    }

    // 2. Fallback for Windows 11 tabbed Explorer: enumerate ShellTabWindowClass children and pick the visible one.
    let mut prev = windows::Win32::Foundation::HWND(std::ptr::null_mut());
    while let Ok(child) =
        unsafe { FindWindowExW(root_hwnd, prev, w!("ShellTabWindowClass"), None) }
    {
        if child.0.is_null() {
            break;
        }
        if unsafe { IsWindowVisible(child) }.as_bool() {
            return Some(child);
        }
        prev = child;
    }
    None
}

fn resolve_explorer_folder(
    root_hwnd: windows::Win32::Foundation::HWND,
    hit_hwnd: windows::Win32::Foundation::HWND,
) -> Result<PathBuf, String> {
    use windows::Win32::{
        System::Com::{CLSCTX_ALL, CoCreateInstance, IServiceProvider},
        UI::Shell::{
            GPFIDL_DEFAULT, IFolderView, IPersistFolder2, IShellBrowser, IShellView,
            IShellWindows, IWebBrowserApp, SHGetPathFromIDListEx, SID_STopLevelBrowser,
            ShellWindows,
        },
    };
    use windows::core::{Interface, VARIANT};

    let active_tab_hwnd = find_active_explorer_tab_hwnd(root_hwnd, hit_hwnd);
    let is_system = is_running_as_local_system();
    let err_service_explorer = || {
        "Không thể xác định thư mục File Explorer khi chạy dưới Windows Service (SYSTEM). Hãy thả tệp ra Desktop hoặc chạy ZeroCast ở chế độ User Daemon.".to_string()
    };
    let shell_windows: IShellWindows =
        unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL) }.map_err(|_| {
            if is_system {
                err_service_explorer()
            } else {
                ERR_NOT_EXPLORER_OR_DESKTOP.to_string()
            }
        })?;
    let count = unsafe { shell_windows.Count() }.map_err(|_| {
        if is_system {
            err_service_explorer()
        } else {
            ERR_NOT_EXPLORER_OR_DESKTOP.to_string()
        }
    })?;

    for idx in 0..count {
        let Ok(disp) = (unsafe { shell_windows.Item(&VARIANT::from(idx)) }) else {
            continue;
        };
        let Ok(wb) = disp.cast::<IWebBrowserApp>() else {
            continue;
        };
        let Ok(hwnd_ptr) = (unsafe { wb.HWND() }) else {
            continue;
        };
        if hwnd_ptr.0 != root_hwnd.0 as isize {
            continue;
        }

        let Ok(service_provider) = disp.cast::<IServiceProvider>() else {
            continue;
        };
        let Ok(browser) =
            (unsafe { service_provider.QueryService::<IShellBrowser>(&SID_STopLevelBrowser) })
        else {
            continue;
        };

        if let Some(tab_hwnd) = active_tab_hwnd {
            let Ok(browser_hwnd) = (unsafe { browser.GetWindow() }) else {
                continue;
            };
            if browser_hwnd != tab_hwnd {
                continue;
            }
        }

        let view: IShellView = unsafe { browser.QueryActiveShellView() }
            .map_err(|_| ERR_VIRTUAL_FOLDER.to_string())?;
        let folder_view: IFolderView = view
            .cast()
            .map_err(|_| ERR_VIRTUAL_FOLDER.to_string())?;
        let persist: IPersistFolder2 = unsafe { folder_view.GetFolder() }
            .map_err(|_| ERR_VIRTUAL_FOLDER.to_string())?;
        let pidl = unsafe { persist.GetCurFolder() }
            .map_err(|_| ERR_VIRTUAL_FOLDER.to_string())?;
        let _pidl_guard = CoTaskMemGuard(pidl as *mut std::ffi::c_void);

        let mut path_buf = vec![0u16; 32768];
        let ok = unsafe { SHGetPathFromIDListEx(pidl, &mut path_buf, GPFIDL_DEFAULT) }.as_bool();
        if !ok {
            return Err(ERR_VIRTUAL_FOLDER.to_string());
        }
        let end = path_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(path_buf.len());
        let path_str = String::from_utf16_lossy(&path_buf[..end]);
        let path = Path::new(&path_str);
        if !path_str.is_empty() && path.is_dir() {
            return Ok(path.to_path_buf());
        }
        return Err(ERR_VIRTUAL_FOLDER.to_string());
    }

    if is_system {
        Err(err_service_explorer())
    } else {
        Err(ERR_VIRTUAL_FOLDER.to_string())
    }
}

fn resolve_folder_at_point_sta(screen_x: i32, screen_y: i32) -> Result<PathBuf, String> {
    use windows::Win32::{
        Foundation::POINT,
        UI::WindowsAndMessaging::{FindWindowExW, GA_ROOT, GetAncestor, WindowFromPoint},
    };
    use windows::core::w;

    let _com = ComStaGuard::init()?;
    let pt = POINT {
        x: screen_x,
        y: screen_y,
    };
    let hit_hwnd = unsafe { WindowFromPoint(pt) };
    if hit_hwnd.0.is_null() {
        return Err(ERR_NOT_EXPLORER_OR_DESKTOP.to_string());
    }
    let root_candidate = unsafe { GetAncestor(hit_hwnd, GA_ROOT) };
    let root_hwnd = if root_candidate.0.is_null() {
        hit_hwnd
    } else {
        root_candidate
    };

    let root_class = hwnd_class_name(root_hwnd);
    let hit_class = hwnd_class_name(hit_hwnd);

    match root_class.as_str() {
        "CabinetWClass" | "ExploreWClass" => resolve_explorer_folder(root_hwnd, hit_hwnd),
        "Progman" => {
            let has_defview = unsafe {
                FindWindowExW(root_hwnd, None, w!("SHELLDLL_DefView"), None)
            }
            .is_ok_and(|h| !h.0.is_null());
            let is_desktop_surface = has_defview
                || matches!(hit_class.as_str(), "SysListView32" | "SHELLDLL_DefView");
            if is_desktop_surface {
                resolve_desktop_dir()
            } else {
                Err(ERR_NOT_EXPLORER_OR_DESKTOP.to_string())
            }
        }
        "WorkerW" => {
            // Only the wallpaper/desktop WorkerW hosting SHELLDLL_DefView is the Desktop surface.
            let has_defview = unsafe {
                FindWindowExW(root_hwnd, None, w!("SHELLDLL_DefView"), None)
            }
            .is_ok_and(|h| !h.0.is_null());
            if has_defview {
                resolve_desktop_dir()
            } else {
                Err(ERR_NOT_EXPLORER_OR_DESKTOP.to_string())
            }
        }
        _ => Err(ERR_NOT_EXPLORER_OR_DESKTOP.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_to_screen_point_handles_primary_and_negative_origin() {
        let primary = MonitorInfo {
            index: 0,
            name: "Primary".into(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            is_primary: true,
            origin_x: 0,
            origin_y: 0,
        };
        assert_eq!(norm_to_screen_point(&primary, 0, 0), (0, 0));
        assert_eq!(norm_to_screen_point(&primary, 65535, 65535), (1919, 1079));

        let left_monitor = MonitorInfo {
            index: 1,
            name: "Left".into(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            is_primary: false,
            origin_x: -1920,
            origin_y: -120,
        };
        assert_eq!(norm_to_screen_point(&left_monitor, 0, 0), (-1920, -120));
        assert_eq!(norm_to_screen_point(&left_monitor, 65535, 65535), (-1, 959));
    }

    #[test]
    fn resolve_remote_drop_folder_rejects_unknown_monitor_index() {
        let primary = MonitorInfo {
            index: 0,
            name: "Primary".into(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            is_primary: true,
            origin_x: 0,
            origin_y: 0,
        };
        let err = resolve_remote_drop_folder(
            RemoteDropTarget {
                monitor_index: 99,
                x_norm: 32768,
                y_norm: 32768,
            },
            &[primary],
        )
        .unwrap_err();
        assert!(err.contains("#99"), "unexpected error: {err}");
    }
}
