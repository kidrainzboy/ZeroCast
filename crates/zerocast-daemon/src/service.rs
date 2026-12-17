use std::{
    ffi::OsStr,
    net::SocketAddr,
    os::windows::ffi::OsStrExt,
    path::Path,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE, WAIT_OBJECT_0},
        Security::{
            DuplicateTokenEx, SecurityIdentification, TokenPrimary,
        },
        System::{
            Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
            RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken},
            Services::{
                CloseServiceHandle, ControlService, CreateServiceW, DeleteService, OpenSCManagerW,
                OpenServiceW, RegisterServiceCtrlHandlerExW, SC_MANAGER_ALL_ACCESS,
                SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONTROL_INTERROGATE,
                SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_ERROR_NORMAL,
                SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_HANDLE,
                SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW,
                SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW,
            },
            Threading::{
                CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
                GetExitCodeProcess, PROCESS_INFORMATION, STARTUPINFOW, TerminateProcess,
                WaitForSingleObject,
            },
        },
    },
    core::{PCWSTR, PWSTR},
};
use zerocast_protocol::{AGENT_PIPE_NAME, DEFAULT_QUIC_PORT, DEFAULT_UDP_PORT};

pub const SERVICE_NAME: &str = "ZeroCastService";
pub const SERVICE_DISPLAY_NAME: &str = "ZeroCast Background Server & Sync Service";

#[derive(Debug, Clone)]
pub struct ServiceLaunchConfig {
    pub bind: SocketAddr,
    pub udp_port: u16,
    pub password: String,
    pub sync_password: String,
    pub name: Option<String>,
    pub no_mdns: bool,
}

static SERVICE_CFG: OnceLock<ServiceLaunchConfig> = OnceLock::new();
static SERVICE_CANCEL: OnceLock<CancellationToken> = OnceLock::new();
static STATUS_HANDLE: OnceLock<isize> = OnceLock::new();

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Formats the Windows Service `lpBinaryPathName` command line for `CreateServiceW`.
pub fn format_service_bin_path(
    exe_path: &Path,
    password: &str,
    sync_password: Option<&str>,
    quic_port: u16,
    udp_port: u16,
) -> String {
    let escaped_pw = password.replace('"', "\\\"");
    let mut cmd = format!(
        "\"{}\" --service server --bind 0.0.0.0:{} --udp-port {} --password \"{}\"",
        exe_path.display(),
        quic_port,
        udp_port,
        escaped_pw
    );
    if let Some(sp) = sync_password {
        let escaped_sync_pw = sp.replace('"', "\\\"");
        cmd.push_str(&format!(" --sync-password \"{escaped_sync_pw}\""));
    }
    cmd
}

/// Installs `ZeroCastService` into the Windows Service Control Manager (requires Administrator).
pub fn install_service(
    password: &str,
    sync_password: Option<&str>,
    quic_port: u16,
    udp_port: u16,
) -> Result<()> {
    let exe = std::env::current_exe().context("resolve zerocast-daemon executable path")?;
    let bin_cmd = format_service_bin_path(&exe, password, sync_password, quic_port, udp_port);
    let svc_name = to_wide_null(SERVICE_NAME);
    let disp_name = to_wide_null(SERVICE_DISPLAY_NAME);
    let bin_wide = to_wide_null(&bin_cmd);

    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS).map_err(
            |e| {
                if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
                    anyhow::anyhow!(
                        "Access denied opening Service Control Manager. Run this command from an Administrator terminal."
                    )
                } else {
                    anyhow::anyhow!("OpenSCManagerW failed: {e}")
                }
            },
        )?;

        let res = CreateServiceW(
            scm,
            PCWSTR(svc_name.as_ptr()),
            PCWSTR(disp_name.as_ptr()),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(bin_wide.as_ptr()),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        );

        match res {
            Ok(service) => {
                let _ = CloseServiceHandle(service);
                let _ = CloseServiceHandle(scm);
                info!(service = SERVICE_NAME, %bin_cmd, "Windows Service installed");
                Ok(())
            }
            Err(err) => {
                let _ = CloseServiceHandle(scm);
                Err(anyhow::anyhow!("CreateServiceW failed: {err}"))
            }
        }
    }
}

/// Stops and uninstalls `ZeroCastService` from the Windows Service Control Manager.
pub fn uninstall_service() -> Result<()> {
    let svc_name = to_wide_null(SERVICE_NAME);
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS).map_err(
            |e| {
                if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
                    anyhow::anyhow!(
                        "Access denied opening Service Control Manager. Run this command from an Administrator terminal."
                    )
                } else {
                    anyhow::anyhow!("OpenSCManagerW failed: {e}")
                }
            },
        )?;

        let service = match OpenServiceW(scm, PCWSTR(svc_name.as_ptr()), SERVICE_ALL_ACCESS) {
            Ok(s) => s,
            Err(err) => {
                let _ = CloseServiceHandle(scm);
                return Err(anyhow::anyhow!("OpenServiceW failed: {err}"));
            }
        };

        let mut status = SERVICE_STATUS::default();
        let _ = ControlService(service, SERVICE_CONTROL_STOP, &mut status);
        let del_res = DeleteService(service);
        let _ = CloseServiceHandle(service);
        let _ = CloseServiceHandle(scm);

        del_res.context("DeleteService failed")?;
        info!(service = SERVICE_NAME, "Windows Service uninstalled");
        Ok(())
    }
}

/// Runs `zerocast-daemon` as a Windows Session-0 Service via `StartServiceCtrlDispatcherW`.
pub fn run_windows_service(cfg: ServiceLaunchConfig) -> Result<()> {
    let _ = SERVICE_CFG.set(cfg);
    let _ = SERVICE_CANCEL.set(CancellationToken::new());

    let mut svc_name = to_wide_null(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(svc_name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR::null(),
            lpServiceProc: None,
        },
    ];

    unsafe {
        StartServiceCtrlDispatcherW(table.as_ptr())
            .context("StartServiceCtrlDispatcherW failed (must be started by Windows SCM)")?;
    }
    Ok(())
}

fn report_service_status(state: u32, exit_code: u32, wait_hint_ms: u32) {
    let Some(&raw_handle) = STATUS_HANDLE.get() else {
        return;
    };
    let handle = SERVICE_STATUS_HANDLE(raw_handle as *mut _);
    let controls = if state == SERVICE_START_PENDING.0 {
        0
    } else {
        0x0000_0001 | 0x0000_0004 // SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
    };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE(state),
        dwControlsAccepted: controls,
        dwWin32ExitCode: exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: wait_hint_ms,
    };
    unsafe {
        let _ = SetServiceStatus(handle, &status);
    }
}

unsafe extern "system" fn service_ctrl_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut std::ffi::c_void,
    _context: *mut std::ffi::c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            report_service_status(SERVICE_STOP_PENDING.0, 0, 3000);
            if let Some(cancel) = SERVICE_CANCEL.get() {
                cancel.cancel();
            }
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => 0,
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let svc_name = to_wide_null(SERVICE_NAME);
    unsafe {
        if let Ok(handle) = RegisterServiceCtrlHandlerExW(
            PCWSTR(svc_name.as_ptr()),
            Some(service_ctrl_handler),
            None,
        ) {
            let _ = STATUS_HANDLE.set(handle.0 as isize);
        }
    }
    report_service_status(SERVICE_START_PENDING.0, 0, 3000);

    let cfg = SERVICE_CFG.get().cloned().unwrap_or(ServiceLaunchConfig {
        bind: SocketAddr::from(([0, 0, 0, 0], DEFAULT_QUIC_PORT)),
        udp_port: DEFAULT_UDP_PORT,
        password: "zerocast".to_string(),
        sync_password: "zerocast".to_string(),
        name: None,
        no_mdns: false,
    });
    let cancel = SERVICE_CANCEL
        .get()
        .cloned()
        .unwrap_or_else(CancellationToken::new);

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            warn!(?err, "failed to create tokio runtime in Windows service");
            report_service_status(SERVICE_STOPPED.0, 1, 0);
            return;
        }
    };

    report_service_status(SERVICE_RUNNING.0, 0, 0);

    let exit_code = rt.block_on(async move {
        let agent_cancel = cancel.clone();
        let agent_supervisor = tokio::spawn(run_session_agent_supervisor(agent_cancel));
        let server_res = crate::run_server_with_cancel(
            cfg.bind,
            cfg.udp_port,
            cfg.password,
            cfg.sync_password,
            cfg.name,
            cfg.no_mdns,
            None,
            true,
            true,
            cancel.clone(),
        )
        .await;
        cancel.cancel();
        let _ = agent_supervisor.await;
        if server_res.is_err() { 1u32 } else { 0u32 }
    });

    report_service_status(SERVICE_STOPPED.0, exit_code, 0);
}

/// Supervises the Session-1 interactive Desktop Agent (`--desktop-agent`) from Session-0.
async fn run_session_agent_supervisor(cancel: CancellationToken) {
    let connected = Arc::new(AtomicBool::new(false));
    let active_session = Arc::new(AtomicU32::new(u32::MAX));

    // Named Pipe heartbeat server for the spawned Session-1 desktop agent.
    let pipe_cancel = cancel.clone();
    let pipe_connected = connected.clone();
    let pipe_task = tokio::spawn(async move {
        let mut server = match ServerOptions::new()
            .first_pipe_instance(true)
            .create(AGENT_PIPE_NAME)
        {
            Ok(s) => s,
            Err(err) => {
                warn!(?err, "failed to create Session-0 agent Named Pipe");
                return;
            }
        };

        loop {
            tokio::select! {
                _ = pipe_cancel.cancelled() => break,
                res = server.connect() => {
                    if res.is_err() {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                    let mut conn = server;
                    server = match ServerOptions::new().create(AGENT_PIPE_NAME) {
                        Ok(next) => next,
                        Err(_) => break,
                    };
                    let conn_flag = pipe_connected.clone();
                    let conn_cancel = pipe_cancel.clone();
                    tokio::spawn(async move {
                        conn_flag.store(true, Ordering::Release);
                        let mut ping = [0u8; 4];
                        loop {
                            tokio::select! {
                                _ = conn_cancel.cancelled() => {
                                    let _ = conn.write_all(b"STOP").await;
                                    break;
                                }
                                r = conn.read_exact(&mut ping) => {
                                    if r.is_err() {
                                        break;
                                    }
                                    if conn.write_all(b"PONG").await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                        conn_flag.store(false, Ordering::Release);
                    });
                }
            }
        }
    });

    let mut child_process: Option<isize> = None;
    while !cancel.is_cancelled() {
        let session_id = unsafe { WTSGetActiveConsoleSessionId() };
        let prev_session = active_session.load(Ordering::Acquire);

        let needs_restart = if let Some(h_raw) = child_process {
            let h = HANDLE(h_raw as *mut _);
            let mut exit_code = 0u32;
            let exited = unsafe {
                WaitForSingleObject(h, 0) == WAIT_OBJECT_0
                    || (GetExitCodeProcess(h, &mut exit_code).is_ok() && exit_code != 259)
            };
            if exited || (session_id != u32::MAX && session_id != prev_session) {
                unsafe {
                    if !exited {
                        let _ = TerminateProcess(h, 0);
                    }
                    let _ = CloseHandle(h);
                }
                child_process = None;
                true
            } else {
                false
            }
        } else {
            true
        };

        if needs_restart && session_id != 0xFFFF_FFFF {
            match spawn_desktop_agent_in_session(session_id) {
                Ok(proc_handle) => {
                    active_session.store(session_id, Ordering::Release);
                    child_process = Some(proc_handle.0 as isize);
                    info!(session_id, "spawned ZeroCast Session-1 desktop agent");
                }
                Err(err) => {
                    warn!(?err, session_id, "unable to spawn Session-1 desktop agent yet");
                }
            }
        }

        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }

    if let Some(h_raw) = child_process {
        let h = HANDLE(h_raw as *mut _);
        unsafe {
            let _ = TerminateProcess(h, 0);
            let _ = CloseHandle(h);
        }
    }
    let _ = pipe_task.await;
}

fn spawn_desktop_agent_in_session(session_id: u32) -> Result<HANDLE> {
    let exe = std::env::current_exe().context("current_exe")?;
    let mut cmd_wide = to_wide_null(&format!("\"{}\" --desktop-agent", exe.display()));
    let mut desktop_wide = to_wide_null("winsta0\\default");

    unsafe {
        let mut user_token = HANDLE::default();
        WTSQueryUserToken(session_id, &mut user_token).context("WTSQueryUserToken")?;

        let mut primary_token = HANDLE::default();
        let dup_res = DuplicateTokenEx(
            user_token,
            windows::Win32::Security::TOKEN_ALL_ACCESS,
            None,
            SecurityIdentification,
            TokenPrimary,
            &mut primary_token,
        );
        let _ = CloseHandle(user_token);
        dup_res.context("DuplicateTokenEx")?;

        let mut env_block: *mut std::ffi::c_void = std::ptr::null_mut();
        let has_env = CreateEnvironmentBlock(&mut env_block, primary_token, false).is_ok();

        let si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop_wide.as_mut_ptr()),
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();

        let flags = CREATE_NO_WINDOW
            | if has_env {
                CREATE_UNICODE_ENVIRONMENT
            } else {
                Default::default()
            };

        let create_res = CreateProcessAsUserW(
            primary_token,
            PCWSTR::null(),
            PWSTR(cmd_wide.as_mut_ptr()),
            None,
            None,
            false,
            flags,
            if has_env { Some(env_block) } else { None },
            PCWSTR::null(),
            &si,
            &mut pi,
        );

        if has_env && !env_block.is_null() {
            let _ = DestroyEnvironmentBlock(env_block);
        }
        let _ = CloseHandle(primary_token);

        create_res.context("CreateProcessAsUserW")?;
        let _ = CloseHandle(pi.hThread);
        Ok(pi.hProcess)
    }
}

/// Session-1 interactive desktop agent entrypoint (`zerocast-daemon --desktop-agent`).
pub async fn run_desktop_agent() -> Result<()> {
    info!(pipe = AGENT_PIPE_NAME, "ZeroCast Session-1 desktop agent started");
    loop {
        match ClientOptions::new().open(AGENT_PIPE_NAME) {
            Ok(mut pipe) => {
                let mut reply = [0u8; 4];
                loop {
                    if pipe.write_all(b"PING").await.is_err() {
                        break;
                    }
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => return Ok(()),
                        res = pipe.read_exact(&mut reply) => {
                            if res.is_err() || &reply == b"STOP" {
                                return Ok(());
                            }
                        }
                    }
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => return Ok(()),
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                }
            }
            Err(_) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => return Ok(()),
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn service_bin_path_quotes_exe_and_password() {
        let p = PathBuf::from(r"C:\Program Files\ZeroCast\zerocast-daemon.exe");
        let cmd = format_service_bin_path(&p, "my-secret", None, 27800, 27801);
        assert_eq!(
            cmd,
            r#""C:\Program Files\ZeroCast\zerocast-daemon.exe" --service server --bind 0.0.0.0:27800 --udp-port 27801 --password "my-secret""#
        );
    }

    #[test]
    fn service_bin_path_includes_sync_password_when_provided() {
        let p = PathBuf::from(r"C:\Program Files\ZeroCast\zerocast-daemon.exe");
        let cmd = format_service_bin_path(&p, "screen-pw", Some("sync-pw"), 27800, 27801);
        assert_eq!(
            cmd,
            r#""C:\Program Files\ZeroCast\zerocast-daemon.exe" --service server --bind 0.0.0.0:27800 --udp-port 27801 --password "screen-pw" --sync-password "sync-pw""#
        );
    }
}
