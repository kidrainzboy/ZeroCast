use std::{
    net::UdpSocket,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Child,
};

use zerocast_net::ServerIdentity;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub(crate) use zerocast_net::quote_win32_arg;

pub(crate) fn system32_exe(rel: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .unwrap_or_else(|| std::ffi::OsString::from(r"C:\Windows"));
    PathBuf::from(root).join("System32").join(rel)
}

fn strip_verbatim_prefix(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p
    }
}

pub(crate) fn find_sibling_daemon_exe() -> Option<PathBuf> {
    let cur = std::env::current_exe().ok()?;
    let dir = cur.parent()?;
    let direct = dir.join("zerocast-daemon.exe");
    if direct.exists() {
        return Some(direct);
    }
    None
}

pub fn detect_local_lan_ip() -> String {
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
        && sock.connect("8.8.8.8:80").is_ok()
        && let Ok(local) = sock.local_addr()
    {
        return local.ip().to_string();
    }
    "127.0.0.1".to_string()
}

pub fn obs_plugin_installed_path() -> PathBuf {
    let prog_data = std::env::var_os("ProgramData")
        .unwrap_or_else(|| std::ffi::OsString::from(r"C:\ProgramData"));
    PathBuf::from(prog_data)
        .join("obs-studio")
        .join("plugins")
        .join("zerocast-obs")
        .join("bin")
        .join("64bit")
        .join("zerocast-obs.dll")
}

fn find_source_obs_dll() -> Option<PathBuf> {
    if let Ok(cur) = std::env::current_exe()
        && let Some(dir) = cur.parent()
    {
        for candidate in [
            dir.join("obs-plugin").join("zerocast-obs.dll"),
            dir.join("obs-plugin").join("zerocast_obs.dll"),
            dir.join("zerocast-obs.dll"),
            dir.join("zerocast_obs.dll"),
        ] {
            if candidate.exists() {
                return std::fs::canonicalize(&candidate)
                    .ok()
                    .map(strip_verbatim_prefix);
            }
        }
    }
    #[cfg(debug_assertions)]
    for candidate in [
        Path::new("target/release/zerocast_obs.dll"),
        Path::new("target/debug/zerocast_obs.dll"),
    ] {
        if candidate.exists() {
            return std::fs::canonicalize(candidate)
                .ok()
                .map(strip_verbatim_prefix);
        }
    }
    None
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let (chunks, rem) = bytes.as_chunks::<3>();
    for chunk in chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
    }
    match rem {
        [a] => {
            let n = (*a as u32) << 16;
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = ((*a as u32) << 16) | ((*b as u32) << 8);
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

fn encode_powershell_utf16le_base64(script: &str) -> String {
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    encode_base64(&bytes)
}

/// Encodes a path as UTF-8 Base64 decoded at runtime inside PowerShell so neither ASCII nor
/// Unicode smart single quotes (`\u{2018}`-`\u{201B}`) can ever break out of a string literal.
fn ps_utf8_base64_expr(path: &Path) -> String {
    let b64 = encode_base64(path.to_string_lossy().as_bytes());
    format!("[System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String('{b64}'))")
}

fn build_obs_install_ps_script(
    src: &Path,
    dst_dir: &Path,
    dst: &Path,
    legacy_dll: &Path,
    locale_dir: &Path,
    locale_file: &Path,
) -> String {
    let src_e = ps_utf8_base64_expr(src);
    let dst_dir_e = ps_utf8_base64_expr(dst_dir);
    let dst_e = ps_utf8_base64_expr(dst);
    let legacy_e = ps_utf8_base64_expr(legacy_dll);
    let locale_dir_e = ps_utf8_base64_expr(locale_dir);
    let locale_file_e = ps_utf8_base64_expr(locale_file);
    format!(
        "$ErrorActionPreference = 'Stop'\n\
         $src = {src_e}\n\
         $dstDir = {dst_dir_e}\n\
         $dst = {dst_e}\n\
         $legacy = {legacy_e}\n\
         $localeDir = {locale_dir_e}\n\
         $localeFile = {locale_file_e}\n\
         [System.IO.Directory]::CreateDirectory($dstDir) | Out-Null\n\
         [System.IO.Directory]::CreateDirectory($localeDir) | Out-Null\n\
         if ([System.IO.File]::Exists($legacy)) {{ [System.IO.File]::Delete($legacy) }}\n\
         [System.IO.File]::Copy($src, $dst, $true)\n\
         $enc = New-Object System.Text.UTF8Encoding($false)\n\
         [System.IO.File]::WriteAllText($localeFile, 'ZeroCast.SourceName=\"ZeroCast Screen\"' + \"`r`n\", $enc)"
    )
}

pub fn install_obs_plugin_from_app() -> Result<PathBuf, String> {
    use windows::Win32::{
        Foundation::{CloseHandle, HWND, WAIT_OBJECT_0},
        System::Threading::{GetExitCodeProcess, WaitForSingleObject},
        UI::{
            Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
            WindowsAndMessaging::SW_HIDE,
        },
    };
    use windows_core::{HSTRING, PCWSTR, w};

    let src = find_source_obs_dll()
        .ok_or_else(|| "zerocast-obs.dll not found next to app or in target/".to_string())?;
    let dst = obs_plugin_installed_path();
    let Some(dst_dir) = dst.parent() else {
        return Err("invalid destination path".into());
    };
    let plugin_root = dst_dir
        .parent()
        .and_then(|p| p.parent())
        .ok_or_else(|| "invalid plugin root path".to_string())?;
    let locale_dir = plugin_root.join("data").join("locale");
    let locale_file = locale_dir.join("en-US.ini");
    let legacy_dll = dst_dir.join("zerocast_obs.dll");
    let locale_content = "ZeroCast.SourceName=\"ZeroCast Screen\"\r\n";

    if std::fs::create_dir_all(dst_dir).is_ok()
        && std::fs::create_dir_all(&locale_dir).is_ok()
        && std::fs::copy(&src, &dst).is_ok()
        && std::fs::write(&locale_file, locale_content).is_ok()
    {
        let _ = std::fs::remove_file(&legacy_dll);
        return Ok(dst);
    }

    // Elevate via ShellExecuteExW("runas") + UTF-16LE Base64 -EncodedCommand so paths with
    // quotes, '$', '$(...)', or '[wildcard]' cannot break syntax or inject PowerShell commands.
    let ps_script =
        build_obs_install_ps_script(&src, dst_dir, &dst, &legacy_dll, &locale_dir, &locale_file);
    let encoded = encode_powershell_utf16le_base64(&ps_script);
    let params = format!(
        "-NoProfile -NonInteractive -WindowStyle Hidden -EncodedCommand {encoded}"
    );
    let ps_exe = system32_exe(r"WindowsPowerShell\v1.0\powershell.exe");
    let exe_w = HSTRING::from(ps_exe.as_os_str());
    let params_w = HSTRING::from(params);

    let mut sei = SHELLEXECUTEINFOW {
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
        if let Err(err) = ShellExecuteExW(&mut sei) {
            return Err(format!("Elevated install was cancelled or failed: {err}"));
        }
        if sei.hProcess.0.is_null() {
            return if dst.exists() {
                Ok(dst)
            } else {
                Err("Elevated copy did not return a process handle.".to_string())
            };
        }
        let wait_res = WaitForSingleObject(sei.hProcess, 60_000);
        let mut exit_code = 1u32;
        let got_exit = GetExitCodeProcess(sei.hProcess, &mut exit_code).is_ok();
        let _ = CloseHandle(sei.hProcess);
        if wait_res == WAIT_OBJECT_0 && got_exit && exit_code == 0 && dst.exists() {
            Ok(dst)
        } else {
            Err(format!("Elevated copy failed (exit_code={exit_code})."))
        }
    }
}

pub fn open_in_explorer(path: &Path) {
    let target = if path.is_file() {
        path.parent().unwrap_or(path)
    } else {
        let _ = std::fs::create_dir_all(path);
        path
    };
    let root = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .unwrap_or_else(|| std::ffi::OsString::from(r"C:\Windows"));
    let _ = std::process::Command::new(PathBuf::from(root).join("explorer.exe"))
        .arg(target)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

fn write_app_daemon_secrets(
    screen_password: &str,
    sync_password: &str,
) -> Result<PathBuf, String> {
    let config_dir = ServerIdentity::default_config_dir()
        .map_err(|e| format!("Failed to resolve config dir: {e}"))?;
    let path = config_dir.join("daemon_secrets.json");
    zerocast_net::save_daemon_secrets(&path, screen_password, sync_password, false)
        .map_err(|e| format!("Failed to write DPAPI daemon secrets: {e}"))?;
    Ok(path)
}

pub(crate) fn spawn_daemon_process(
    screen_password: &str,
    sync_password: &str,
    quic_port: u16,
    udp_port: u16,
    recv_dir: &str,
    screen_sharing: bool,
    file_sync: bool,
) -> Result<Child, String> {
    let exe = find_sibling_daemon_exe()
        .ok_or_else(|| "zerocast-daemon.exe not found next to zerocast.exe".to_string())?;
    let secrets_path = write_app_daemon_secrets(screen_password, sync_password)?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args([
        "server",
        "--bind",
        &format!("0.0.0.0:{quic_port}"),
        "--udp-port",
        &udp_port.to_string(),
        "--secrets-file",
        &secrets_path.to_string_lossy(),
        "--screen-sharing",
        if screen_sharing { "true" } else { "false" },
        "--file-sync",
        if file_sync { "true" } else { "false" },
    ]);
    let trimmed_recv = recv_dir.trim();
    if !trimmed_recv.is_empty() {
        cmd.args(["--recv-dir", trimmed_recv]);
    }
    cmd.creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|err| format!("Failed to start zerocast-daemon: {err}"))
}

fn build_daemon_server_args(
    secrets_path: &Path,
    quic_port: u16,
    udp_port: u16,
    recv_dir: &str,
    screen_sharing: bool,
    file_sync: bool,
) -> String {
    let mut args = vec![
        "server".to_string(),
        "--bind".to_string(),
        format!("0.0.0.0:{quic_port}"),
        "--udp-port".to_string(),
        udp_port.to_string(),
        "--secrets-file".to_string(),
        secrets_path.to_string_lossy().to_string(),
        "--screen-sharing".to_string(),
        if screen_sharing { "true" } else { "false" }.to_string(),
        "--file-sync".to_string(),
        if file_sync { "true" } else { "false" }.to_string(),
    ];
    let trimmed_recv = recv_dir.trim();
    if !trimmed_recv.is_empty() {
        args.push("--recv-dir".to_string());
        args.push(trimmed_recv.to_string());
    }
    args.iter()
        .map(|a| quote_win32_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn spawn_daemon_process_elevated(
    screen_password: &str,
    sync_password: &str,
    quic_port: u16,
    udp_port: u16,
    recv_dir: &str,
    screen_sharing: bool,
    file_sync: bool,
) -> Result<(), String> {
    use windows::Win32::{
        Foundation::HWND,
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_HIDE},
    };
    use windows_core::{HSTRING, w};

    let exe = find_sibling_daemon_exe()
        .ok_or_else(|| "zerocast-daemon.exe not found next to zerocast.exe".to_string())?;
    let secrets_path = write_app_daemon_secrets(screen_password, sync_password)?;
    let exe_w = HSTRING::from(exe.as_os_str());
    let params = build_daemon_server_args(
        &secrets_path,
        quic_port,
        udp_port,
        recv_dir,
        screen_sharing,
        file_sync,
    );
    let params_w = HSTRING::from(params);

    let hinst = unsafe {
        ShellExecuteW(
            HWND(std::ptr::null_mut()),
            w!("runas"),
            &exe_w,
            &params_w,
            None,
            SW_HIDE,
        )
    };
    let code = hinst.0 as isize;
    if code <= 32 {
        return Err(format!(
            "Failed to start elevated zerocast-daemon (UAC cancelled or ShellExecuteW code {code})"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod elevation_tests {
    use super::*;

    #[test]
    fn quote_win32_arg_handles_spaces_quotes_and_trailing_backslash() {
        assert_eq!(quote_win32_arg("server"), "server");
        assert_eq!(
            quote_win32_arg(r"C:\Program Files\ZeroCast\"),
            r#""C:\Program Files\ZeroCast\\""#
        );
        assert_eq!(quote_win32_arg(r#"pw "1""#), r#""pw \"1\"""#);
    }

    #[test]
    fn encode_powershell_utf16le_base64_matches_known_vector() {
        assert_eq!(encode_powershell_utf16le_base64("abc"), "YQBiAGMA");
        assert_eq!(encode_powershell_utf16le_base64(""), "");
    }

    #[test]
    fn obs_install_ps_script_base64_encodes_unicode_quotes_and_dollar_vars() {
        let src_str =
            "C:\\Users\\O'B\u{2018}r\u{2019}i\u{201A}e\u{201B}n\\$env:TEMP\\$(calc)[1]\\zerocast-obs.dll";
        let src = Path::new(src_str);
        let dst_dir = Path::new(r"C:\ProgramData\obs-studio\plugins\zerocast-obs\bin\64bit");
        let dst = dst_dir.join("zerocast-obs.dll");
        let legacy = dst_dir.join("zerocast_obs.dll");
        let locale_dir = Path::new(r"C:\ProgramData\obs-studio\plugins\zerocast-obs\data\locale");
        let locale_file = locale_dir.join("en-US.ini");

        let script =
            build_obs_install_ps_script(src, dst_dir, &dst, &legacy, locale_dir, &locale_file);
        let expected_b64 = encode_base64(src_str.as_bytes());
        assert!(script.contains(&format!("FromBase64String('{expected_b64}')")));
        for forbidden in ["\u{2018}", "\u{2019}", "\u{201A}", "\u{201B}", "$env:TEMP", "$(calc)", "[1]"] {
            assert!(!script.contains(forbidden), "raw token {forbidden:?} leaked into PS script");
        }
        assert!(script.contains("[System.IO.File]::Copy($src, $dst, $true)"));
        assert!(script.contains("[System.IO.File]::WriteAllText($localeFile,"));
        assert!(!script.contains("Copy-Item"));
    }

    #[test]
    fn system32_exe_resolves_absolute_system_paths() {
        let schtasks = system32_exe("schtasks.exe");
        let ps = system32_exe(r"WindowsPowerShell\v1.0\powershell.exe");
        assert!(schtasks.is_absolute());
        assert!(ps.is_absolute());
        assert!(schtasks.to_string_lossy().to_ascii_lowercase().contains(r"\system32\schtasks.exe"));
        assert!(ps.to_string_lossy().to_ascii_lowercase().contains(r"\system32\windowspowershell\v1.0\powershell.exe"));
    }

    #[test]
    fn build_daemon_server_args_contains_no_passwords_and_uses_secrets_file() {
        let secrets =
            Path::new(r"C:\Users\Test User\AppData\Roaming\ZeroCast\daemon_secrets.json");
        let args = build_daemon_server_args(secrets, 27800, 27801, r"D:\Recv Dir", true, false);
        assert!(!args.contains("--password"));
        assert!(!args.contains("--sync-password"));
        assert!(args.contains("--secrets-file"));
        assert!(args.contains(r#""C:\Users\Test User\AppData\Roaming\ZeroCast\daemon_secrets.json""#));
        assert!(args.contains(r#""D:\Recv Dir""#));
    }
}
