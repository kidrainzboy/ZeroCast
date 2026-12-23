use std::{
    fs::OpenOptions,
    io::Write,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::daemon_launch::{find_sibling_daemon_exe, quote_win32_arg, system32_exe};

static TEMP_XML_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempXmlGuard(PathBuf);

impl Drop for TempXmlGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_unique_temp_xml(bytes: &[u8]) -> Result<TempXmlGuard, String> {
    let base_dir = directories::ProjectDirs::from("", "", "ZeroCast")
        .map(|d| d.config_local_dir().to_path_buf())
        .filter(|d| std::fs::create_dir_all(d).is_ok())
        .unwrap_or_else(std::env::temp_dir);
    let pid = std::process::id();
    for _ in 0..32 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TEMP_XML_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = base_dir.join(format!("zerocast-autostart-{pid}-{nanos}-{seq}.xml"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => {
                if let Err(err) = f.write_all(bytes) {
                    drop(f);
                    let _ = std::fs::remove_file(&path);
                    return Err(format!("Không ghi được tệp cấu hình tạm: {err}"));
                }
                return Ok(TempXmlGuard(path));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("Không tạo được tệp cấu hình tạm: {err}")),
        }
    }
    Err("Không tạo được tệp cấu hình tạm duy nhất.".to_string())
}

fn remove_legacy_run_key() {
    let _ = Command::new(system32_exe("reg.exe"))
        .args([
            "delete",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "ZeroCastDaemon",
            "/f",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
}

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const AUTOSTART_TASK_NAME: &str = "ZeroCastServerAutoStart";

fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

pub fn build_task_xml(daemon_exe: &Path, run_as_admin: bool) -> String {
    let run_level = if run_as_admin {
        "HighestAvailable"
    } else {
        "LeastPrivilege"
    };
    let escaped_exe = escape_xml(&daemon_exe.display().to_string());
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n\
<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\r\n\
  <RegistrationInfo>\r\n\
    <Description>Start ZeroCast Server daemon automatically at Windows logon.</Description>\r\n\
  </RegistrationInfo>\r\n\
  <Triggers>\r\n\
    <LogonTrigger>\r\n\
      <Enabled>true</Enabled>\r\n\
    </LogonTrigger>\r\n\
  </Triggers>\r\n\
  <Principals>\r\n\
    <Principal id=\"Author\">\r\n\
      <LogonType>InteractiveToken</LogonType>\r\n\
      <RunLevel>{run_level}</RunLevel>\r\n\
    </Principal>\r\n\
  </Principals>\r\n\
  <Settings>\r\n\
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\r\n\
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\r\n\
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\r\n\
    <AllowHardTerminate>true</AllowHardTerminate>\r\n\
    <StartWhenAvailable>true</StartWhenAvailable>\r\n\
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>\r\n\
    <AllowStartOnDemand>true</AllowStartOnDemand>\r\n\
    <Enabled>true</Enabled>\r\n\
    <Hidden>false</Hidden>\r\n\
    <RunOnlyIfIdle>false</RunOnlyIfIdle>\r\n\
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\r\n\
    <Priority>7</Priority>\r\n\
  </Settings>\r\n\
  <Actions Context=\"Author\">\r\n\
    <Exec>\r\n\
      <Command>{escaped_exe}</Command>\r\n\
      <Arguments>--user-daemon</Arguments>\r\n\
    </Exec>\r\n\
  </Actions>\r\n\
</Task>\r\n"
    )
}

fn encode_utf16le_bom(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + text.len() * 2);
    bytes.extend_from_slice(&0xFEFFu16.to_le_bytes());
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

fn run_schtasks(args: &[&str]) -> Result<(), (Option<i32>, String)> {
    let output = Command::new(system32_exe("schtasks.exe"))
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| (None, format!("Không chạy được schtasks.exe: {e}")))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let msg = if !stderr.is_empty() { stderr } else { stdout };
        Err((output.status.code(), msg))
    }
}

fn run_schtasks_elevated(args_str: &str) -> Result<(), String> {
    use windows::Win32::{
        Foundation::{CloseHandle, HWND},
        System::Threading::{GetExitCodeProcess, WaitForSingleObject},
        UI::{
            Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
            WindowsAndMessaging::SW_HIDE,
        },
    };
    use windows_core::{HSTRING, PCWSTR, w};

    let schtasks_exe = system32_exe("schtasks.exe");
    let exe_w = HSTRING::from(schtasks_exe.as_os_str());
    let params_w = HSTRING::from(args_str);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        hwnd: HWND(std::ptr::null_mut()),
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe_w.as_ptr()),
        lpParameters: PCWSTR(params_w.as_ptr()),
        lpDirectory: PCWSTR::null(),
        nShow: SW_HIDE.0,
        ..Default::default()
    };

    unsafe {
        ShellExecuteExW(&mut info)
            .map_err(|_| "Đã huỷ xác nhận UAC hoặc không có quyền Administrator.".to_string())?;
    }

    let hproc = info.hProcess;
    if hproc.0.is_null() {
        return Err("Không theo dõi được tiến trình schtasks.exe.".to_string());
    }

    let wait_res = unsafe { WaitForSingleObject(hproc, 30_000) };
    let mut exit_code: u32 = 1;
    let got_code = unsafe { GetExitCodeProcess(hproc, &mut exit_code) }.is_ok();
    unsafe {
        let _ = CloseHandle(hproc);
    }

    if wait_res.0 != 0 {
        return Err("Quá thời gian cập nhật tác vụ khởi động Windows.".to_string());
    }
    if !got_code || exit_code != 0 {
        return Err(format!(
            "Không cập nhật được tác vụ khởi động Windows (mã {exit_code})."
        ));
    }
    Ok(())
}

pub fn is_server_autostart_enabled() -> bool {
    run_schtasks(&["/Query", "/TN", AUTOSTART_TASK_NAME]).is_ok()
}

pub fn apply_server_autostart(enabled: bool, run_as_admin: bool) -> Result<(), String> {
    if !enabled {
        remove_legacy_run_key();
        if !is_server_autostart_enabled() {
            return Ok(());
        }
        match run_schtasks(&["/Delete", "/TN", AUTOSTART_TASK_NAME, "/F"]) {
            Ok(()) => return Ok(()),
            Err((_, err)) => {
                if !is_server_autostart_enabled() {
                    return Ok(());
                }
                let args = format!("/Delete /TN {} /F", quote_win32_arg(AUTOSTART_TASK_NAME));
                return run_schtasks_elevated(&args).map_err(|e| {
                    if err.is_empty() {
                        e
                    } else {
                        format!("{e} ({err})")
                    }
                });
            }
        }
    }

    let daemon_exe = find_sibling_daemon_exe()
        .ok_or_else(|| "Không tìm thấy zerocast-daemon.exe cạnh zerocast.exe.".to_string())?;
    let xml = build_task_xml(&daemon_exe, run_as_admin);
    let xml_guard = write_unique_temp_xml(&encode_utf16le_bom(&xml))?;
    let xml_str = xml_guard.0.display().to_string();
    let result = if run_as_admin {
        let args = format!(
            "/Create /TN {} /XML {} /F",
            quote_win32_arg(AUTOSTART_TASK_NAME),
            quote_win32_arg(&xml_str)
        );
        run_schtasks_elevated(&args)
    } else {
        match run_schtasks(&["/Create", "/TN", AUTOSTART_TASK_NAME, "/XML", &xml_str, "/F"]) {
            Ok(()) => Ok(()),
            Err((_, err)) => {
                let args = format!(
                    "/Create /TN {} /XML {} /F",
                    quote_win32_arg(AUTOSTART_TASK_NAME),
                    quote_win32_arg(&xml_str)
                );
                run_schtasks_elevated(&args).map_err(|e| {
                    if err.is_empty() {
                        e
                    } else {
                        format!("{e} ({err})")
                    }
                })
            }
        }
    };

    drop(xml_guard);
    if result.is_ok() {
        remove_legacy_run_key();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_task_xml_escapes_path_and_sets_run_level_and_power_flags() {
        let path = Path::new(r"C:\Program Files\Zero & Cast\zerocast-daemon.exe");
        let admin_xml = build_task_xml(path, true);
        assert!(admin_xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(admin_xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(admin_xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(admin_xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(admin_xml.contains("<Arguments>--user-daemon</Arguments>"));
        assert!(admin_xml.contains("Zero &amp; Cast"));

        let std_xml = build_task_xml(path, false);
        assert!(std_xml.contains("<RunLevel>LeastPrivilege</RunLevel>"));
    }

    #[test]
    fn unique_temp_xml_creates_distinct_files_and_cleans_up_on_drop() {
        let g1 = write_unique_temp_xml(&encode_utf16le_bom("<Task/>")).unwrap();
        let g2 = write_unique_temp_xml(&encode_utf16le_bom("<Task/>")).unwrap();
        let p1 = g1.0.clone();
        let p2 = g2.0.clone();
        assert_ne!(p1, p2);
        assert!(p1.exists());
        assert!(p2.exists());
        assert_eq!(std::fs::read(&p1).unwrap()[..2], [0xFF, 0xFE]);
        drop(g1);
        drop(g2);
        assert!(!p1.exists());
        assert!(!p2.exists());
    }
}
