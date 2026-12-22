use std::{
    ffi::{OsStr, c_void},
    net::SocketAddr,
    os::windows::ffi::OsStrExt,
    path::Path,
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{Context, Result};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_SERVICE_EXISTS, HANDLE, WAIT_OBJECT_0,
        },
        Security::{
            DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TOKEN_ADJUST_DEFAULT,
            TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_QUERY,
            TokenPrimary, TokenSessionId,
        },
        System::{
            Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
            RemoteDesktop::WTSGetActiveConsoleSessionId,
            Services::{
                ChangeServiceConfigW, CloseServiceHandle, ControlService, CreateServiceW,
                DeleteService, ENUM_SERVICE_TYPE, OpenSCManagerW, OpenServiceW,
                RegisterServiceCtrlHandlerExW,
                SC_MANAGER_ALL_ACCESS, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
                SERVICE_CHANGE_CONFIG, SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SESSIONCHANGE,
                SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_ERROR_NORMAL,
                SERVICE_NO_CHANGE, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
                SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING, SERVICE_STOPPED,
                SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus,
                StartServiceCtrlDispatcherW,
            },
            Threading::{
                CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
                GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, PROCESS_INFORMATION,
                STARTUPINFOW, TerminateProcess, WaitForSingleObject,
            },
        },
    },
    core::{PCWSTR, PWSTR},
};
use zerocast_net::{
    quote_win32_arg, save_daemon_secrets, send_ipc_request, service_secrets_path,
};
use zerocast_protocol::{DEFAULT_QUIC_PORT, DEFAULT_UDP_PORT, IPC_PIPE_NAME, IpcRequest};

pub const SERVICE_NAME: &str = "ZeroCastService";
pub const SERVICE_DISPLAY_NAME: &str = "ZeroCast Background Server & Sync Service";
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
const STILL_ACTIVE: u32 = 259;

#[derive(Debug, Clone)]
pub struct ServiceLaunchConfig {
    pub bind: SocketAddr,
    pub udp_port: u16,
    pub name: Option<String>,
    pub no_mdns: bool,
}

static SERVICE_CFG: OnceLock<ServiceLaunchConfig> = OnceLock::new();
static SERVICE_CANCEL: OnceLock<CancellationToken> = OnceLock::new();
static STATUS_HANDLE: OnceLock<isize> = OnceLock::new();
static SESSION_CHANGE_NOTIFY: OnceLock<Arc<Notify>> = OnceLock::new();

/// Returns `true` if the current process token is elevated (Administrator or LocalSystem).
pub fn is_process_elevated() -> bool {
    zerocast_net::is_process_elevated()
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Formats the Windows Service `lpBinaryPathName` command line for `CreateServiceW`.
/// Passwords are never placed on the command line or registry `ImagePath`; they live in DPAPI-encrypted `service_secrets.json`.
pub fn format_service_bin_path(exe_path: &Path, quic_port: u16, udp_port: u16) -> String {
    let exe_str = exe_path.display().to_string();
    [
        quote_win32_arg(&exe_str),
        "--service".to_string(),
        "server".to_string(),
        "--bind".to_string(),
        format!("0.0.0.0:{quic_port}"),
        "--udp-port".to_string(),
        udp_port.to_string(),
    ]
    .join(" ")
}

/// Formats the Session-1 SYSTEM worker command line spawned by the Session-0 Service supervisor.
/// Worker loads live passwords from `service_secrets.json` so restarts never lose IPC password updates.
pub fn format_service_worker_args(exe_path: &Path, cfg: &ServiceLaunchConfig) -> String {
    let exe_str = exe_path.display().to_string();
    let mut args = vec![
        quote_win32_arg(&exe_str),
        "--service-worker".to_string(),
        "server".to_string(),
        "--bind".to_string(),
        cfg.bind.to_string(),
        "--udp-port".to_string(),
        cfg.udp_port.to_string(),
    ];
    if let Some(name) = &cfg.name {
        args.push("--name".to_string());
        args.push(quote_win32_arg(name));
    }
    if cfg.no_mdns {
        args.push("--no-mdns".to_string());
    }
    args.join(" ")
}

/// Installs (or updates) `ZeroCastService` in the Windows Service Control Manager (requires Administrator).
pub fn install_service(
    password: &str,
    sync_password: Option<&str>,
    quic_port: u16,
    udp_port: u16,
) -> Result<()> {
    let secrets_path = service_secrets_path();
    save_daemon_secrets(
        &secrets_path,
        password,
        sync_password.unwrap_or(password),
        true,
    )
    .with_context(|| format!("persist DPAPI service secrets at {}", secrets_path.display()))?;

    let exe = std::env::current_exe().context("resolve zerocast-daemon executable path")?;
    let bin_cmd = format_service_bin_path(&exe, quic_port, udp_port);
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
                info!(
                    service = SERVICE_NAME,
                    quic_port,
                    udp_port,
                    secrets = %secrets_path.display(),
                    "Windows Service installed"
                );
                Ok(())
            }
            Err(err) if err.code() == ERROR_SERVICE_EXISTS.to_hresult() => {
                let service =
                    OpenServiceW(scm, PCWSTR(svc_name.as_ptr()), SERVICE_CHANGE_CONFIG);
                match service {
                    Ok(s) => {
                        let upd = ChangeServiceConfigW(
                            s,
                            ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
                            SERVICE_AUTO_START,
                            SERVICE_ERROR_NORMAL,
                            PCWSTR(bin_wide.as_ptr()),
                            PCWSTR::null(),
                            None,
                            PCWSTR::null(),
                            PCWSTR::null(),
                            PCWSTR::null(),
                            PCWSTR(disp_name.as_ptr()),
                        );
                        let _ = CloseServiceHandle(s);
                        let _ = CloseServiceHandle(scm);
                        upd.context("ChangeServiceConfigW failed")?;
                        info!(
                            service = SERVICE_NAME,
                            quic_port,
                            udp_port,
                            secrets = %secrets_path.display(),
                            "Windows Service configuration updated"
                        );
                        Ok(())
                    }
                    Err(open_err) => {
                        let _ = CloseServiceHandle(scm);
                        Err(anyhow::anyhow!(
                            "Service already exists and OpenServiceW failed: {open_err}"
                        ))
                    }
                }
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
    let _ = SESSION_CHANGE_NOTIFY.set(Arc::new(Notify::new()));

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
        0x0000_0001 | 0x0000_0004 | 0x0000_0080
        // SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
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
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            report_service_status(SERVICE_STOP_PENDING.0, 0, 5000);
            if let Some(cancel) = SERVICE_CANCEL.get() {
                cancel.cancel();
            }
            0
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            if let Some(notify) = SESSION_CHANGE_NOTIFY.get() {
                notify.notify_one();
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
        name: None,
        no_mdns: false,
    });
    let cancel = SERVICE_CANCEL
        .get()
        .cloned()
        .unwrap_or_else(CancellationToken::new);
    let session_notify = SESSION_CHANGE_NOTIFY
        .get()
        .cloned()
        .unwrap_or_else(|| Arc::new(Notify::new()));

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            warn!(?err, "failed to create tokio runtime in Windows service supervisor");
            report_service_status(SERVICE_STOPPED.0, 1, 0);
            return;
        }
    };

    report_service_status(SERVICE_RUNNING.0, 0, 0);
    info!(
        service = SERVICE_NAME,
        bind = %cfg.bind,
        udp_port = cfg.udp_port,
        "ZeroCast Session-0 Service supervising interactive Session-1 SYSTEM worker"
    );

    rt.block_on(run_session_worker_supervisor(cfg, cancel, session_notify));
    report_service_status(SERVICE_STOPPED.0, 0, 0);
}

async fn stop_worker_process(h_raw: isize) {
    let _ = tokio::time::timeout(
        Duration::from_millis(1000),
        send_ipc_request(IPC_PIPE_NAME, &IpcRequest::ShutdownDaemon),
    )
    .await;

    let _ = tokio::task::spawn_blocking(move || unsafe {
        let h = HANDLE(h_raw as *mut c_void);
        if WaitForSingleObject(h, 1500) != WAIT_OBJECT_0 {
            let _ = TerminateProcess(h, 0);
            let _ = WaitForSingleObject(h, 1000);
        }
        let _ = CloseHandle(h);
    })
    .await;
}

/// Supervises the interactive Session-1 SYSTEM server worker (`--service-worker server`) from Session-0.
/// Running with a cloned SYSTEM token pinned to the active console `TokenSessionId` enables both
/// DXGI/GDI screen capture and UIPI/UAC/lock-screen input injection.
async fn run_session_worker_supervisor(
    cfg: ServiceLaunchConfig,
    cancel: CancellationToken,
    session_notify: Arc<Notify>,
) {
    let mut child_process: Option<isize> = None;
    let mut active_session: u32 = u32::MAX;

    while !cancel.is_cancelled() {
        let session_id = unsafe { WTSGetActiveConsoleSessionId() };

        let needs_restart = if let Some(h_raw) = child_process {
            let h = HANDLE(h_raw as *mut c_void);
            let mut exit_code = 0u32;
            let exited = unsafe {
                WaitForSingleObject(h, 0) == WAIT_OBJECT_0
                    || (GetExitCodeProcess(h, &mut exit_code).is_ok() && exit_code != STILL_ACTIVE)
            };
            let session_changed = session_id != u32::MAX && session_id != active_session;
            if exited || session_changed {
                if exited {
                    warn!(active_session, "Session-1 SYSTEM worker exited; restarting");
                    unsafe {
                        let _ = CloseHandle(h);
                    }
                } else {
                    info!(
                        old_session = active_session,
                        new_session = session_id,
                        "active console session changed; migrating SYSTEM worker"
                    );
                    stop_worker_process(h_raw).await;
                }
                child_process = None;
                active_session = u32::MAX;
                true
            } else {
                false
            }
        } else {
            true
        };

        if needs_restart && session_id != u32::MAX {
            match spawn_system_worker_in_session(session_id, &cfg) {
                Ok(proc_handle) => {
                    active_session = session_id;
                    child_process = Some(proc_handle.0 as isize);
                    info!(
                        session_id,
                        "spawned ZeroCast SYSTEM worker in active console session"
                    );
                }
                Err(err) => {
                    warn!(
                        ?err,
                        session_id, "failed to spawn SYSTEM worker in active session; retrying"
                    );
                }
            }
        }

        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = session_notify.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }

    if let Some(h_raw) = child_process.take() {
        stop_worker_process(h_raw).await;
    }
}

/// Duplicates the Session-0 Service's SYSTEM primary token, reassigns `TokenSessionId` to
/// `session_id`, and spawns `zerocast-daemon --service-worker server ...` on `winsta0\default`.
fn spawn_system_worker_in_session(session_id: u32, cfg: &ServiceLaunchConfig) -> Result<HANDLE> {
    let exe = std::env::current_exe().context("current_exe")?;
    let mut cmd_wide = to_wide_null(&format_service_worker_args(&exe, cfg));
    let mut desktop_wide = to_wide_null("winsta0\\default");

    unsafe {
        let mut self_token = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE
                | TOKEN_ASSIGN_PRIMARY
                | TOKEN_QUERY
                | TOKEN_ADJUST_DEFAULT
                | TOKEN_ADJUST_SESSIONID,
            &mut self_token,
        )
        .context("OpenProcessToken(GetCurrentProcess)")?;

        let mut dup_token = HANDLE::default();
        let dup_res = DuplicateTokenEx(
            self_token,
            windows::Win32::Security::TOKEN_ACCESS_MASK(MAXIMUM_ALLOWED),
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut dup_token,
        );
        let _ = CloseHandle(self_token);
        dup_res.context("DuplicateTokenEx")?;

        if let Err(err) = SetTokenInformation(
            dup_token,
            TokenSessionId,
            (&session_id as *const u32).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        ) {
            let _ = CloseHandle(dup_token);
            return Err(anyhow::anyhow!("SetTokenInformation(TokenSessionId={session_id}) failed: {err}"));
        }

        let mut env_block: *mut c_void = std::ptr::null_mut();
        let has_env = CreateEnvironmentBlock(&mut env_block, dup_token, false).is_ok();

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
            dup_token,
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
        let _ = CloseHandle(dup_token);

        create_res.context("CreateProcessAsUserW")?;
        let _ = CloseHandle(pi.hThread);
        Ok(pi.hProcess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn service_bin_path_contains_no_passwords_and_quotes_exe() {
        let p = PathBuf::from(r"C:\Program Files\ZeroCast\zerocast-daemon.exe");
        let cmd = format_service_bin_path(&p, 27800, 27801);
        assert_eq!(
            cmd,
            r#""C:\Program Files\ZeroCast\zerocast-daemon.exe" --service server --bind 0.0.0.0:27800 --udp-port 27801"#
        );
        assert!(!cmd.contains("--password"));
        assert!(!cmd.contains("--sync-password"));
    }

    #[test]
    fn service_worker_args_contain_no_passwords_and_escape_quotes_and_backslashes() {
        let p = PathBuf::from(r"C:\Program Files\ZeroCast\zerocast-daemon.exe");
        let cfg = ServiceLaunchConfig {
            bind: "0.0.0.0:27800".parse().unwrap(),
            udp_port: 27801,
            name: Some(r#"PC\"1\"#.to_string()),
            no_mdns: true,
        };
        let cmd = format_service_worker_args(&p, &cfg);
        assert_eq!(
            cmd,
            r#""C:\Program Files\ZeroCast\zerocast-daemon.exe" --service-worker server --bind 0.0.0.0:27800 --udp-port 27801 --name "PC\\\"1\\" --no-mdns"#
        );
        assert!(!cmd.contains("--password"));
        assert!(!cmd.contains("--sync-password"));
    }
}
