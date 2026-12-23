use std::{ffi::c_void, future::Future, os::windows::ffi::OsStrExt, sync::Arc, time::Duration};

use zerocast_protocol::{
    IpcRequest, IpcResponse, MAX_CONTROL_FRAME_SIZE, ProtocolError, decode_ipc_request,
    decode_ipc_response, encode_ipc_request, encode_ipc_response,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use windows::Win32::{
    Foundation::{HLOCAL, LocalFree},
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    },
};
use windows_core::PCWSTR;

use crate::{
    NetError,
    secrets::current_user_sid_string,
};

const IPC_IO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONCURRENT_IPC_CLIENTS: usize = 32;

/// Builds a fail-closed Named Pipe DACL SDDL.
/// Never grants `AU` (Authenticated Users) access.
pub fn build_ipc_sddl(admin_only: bool) -> std::io::Result<String> {
    if admin_only {
        Ok("D:(A;;GA;;;SY)(A;;GA;;;BA)".to_string())
    } else {
        Ok(format!(
            "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{})",
            current_user_sid_string()?
        ))
    }
}

/// Creates a Named Pipe server instance with a fail-closed DACL rejecting remote network clients
/// and restricting access to SYSTEM/Administrators (plus the current user SID when not admin_only).
fn create_ipc_pipe_server(
    pipe_name: &str,
    first_instance: bool,
    admin_only: bool,
) -> std::io::Result<NamedPipeServer> {
    let mut opts = ServerOptions::new();
    if first_instance {
        opts.first_pipe_instance(true);
    }
    opts.reject_remote_clients(true);

    let sddl = build_ipc_sddl(admin_only)?;
    let sddl_wide: Vec<u16> = std::ffi::OsStr::new(&sddl)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let sd_ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    };
    if let Err(err) = sd_ok {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("failed to convert IPC pipe SDDL '{sddl}': {err}"),
        ));
    }
    if sd.0.is_null() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "IPC pipe security descriptor conversion returned null",
        ));
    }

    let mut sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    let res = unsafe {
        opts.create_with_security_attributes_raw(
            pipe_name,
            (&mut sa as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
        )
    };
    unsafe {
        let _ = LocalFree(HLOCAL(sd.0));
    }
    res
}

/// Sends a single [`IpcRequest`] over a Windows Named Pipe and awaits the [`IpcResponse`].
pub async fn send_ipc_request(pipe_name: &str, req: &IpcRequest) -> Result<IpcResponse, NetError> {
    send_ipc_request_with_timeout(pipe_name, req, IPC_IO_TIMEOUT).await
}

async fn send_ipc_request_with_timeout(
    pipe_name: &str,
    req: &IpcRequest,
    io_timeout: Duration,
) -> Result<IpcResponse, NetError> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5).min(io_timeout);
    let mut client = loop {
        match ClientOptions::new().open(pipe_name) {
            Ok(c) => break c,
            Err(err) if err.raw_os_error() == Some(231) => {
                if std::time::Instant::now() >= deadline {
                    return Err(NetError::Io(err));
                }
                // ERROR_PIPE_BUSY: wait briefly for next pipe instance.
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(err) => return Err(NetError::Io(err)),
        }
    };

    tokio::time::timeout(io_timeout, async {
        let payload = encode_ipc_request(req)?;
        let len = u32::try_from(payload.len())
            .map_err(|_| ProtocolError::FrameTooLarge(payload.len()))?;
        client.write_all(&len.to_be_bytes()).await?;
        client.write_all(&payload).await?;
        client.flush().await?;

        let mut len_buf = [0u8; 4];
        client.read_exact(&mut len_buf).await?;
        let resp_len = u32::from_be_bytes(len_buf) as usize;
        if resp_len > MAX_CONTROL_FRAME_SIZE {
            return Err(ProtocolError::FrameTooLarge(resp_len).into());
        }
        let mut buf = vec![0u8; resp_len];
        client.read_exact(&mut buf).await?;
        Ok::<_, NetError>(decode_ipc_response(&buf)?)
    })
    .await
    .map_err(|_| {
        NetError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "IPC request timed out",
        ))
    })?
}

/// Async Windows Named Pipe IPC server accepting concurrent request/response clients.
pub struct IpcPipeServer;

impl IpcPipeServer {
    pub async fn run<F, Fut>(
        pipe_name: String,
        handler: Arc<F>,
        cancel: CancellationToken,
    ) -> Result<(), NetError>
    where
        F: Fn(IpcRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = IpcResponse> + Send,
    {
        Self::run_restricted(pipe_name, false, handler, cancel).await
    }

    pub async fn run_restricted<F, Fut>(
        pipe_name: String,
        admin_only: bool,
        handler: Arc<F>,
        cancel: CancellationToken,
    ) -> Result<(), NetError>
    where
        F: Fn(IpcRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = IpcResponse> + Send,
    {
        let mut server = create_ipc_pipe_server(&pipe_name, true, admin_only)?;
        let conn_sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_IPC_CLIENTS));

        debug!(%pipe_name, admin_only, "Windows Named Pipe IPC server listening");

        let mut backoff_ms = 50u64;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    debug!("Named Pipe IPC server shutting down");
                    break;
                }
                res = server.connect() => {
                    if let Err(err) = res {
                        warn!(?err, backoff_ms, "IPC pipe connect error; recreating pipe");
                        // Create replacement instance before dropping the failed handle so no
                        // unowned gap opens for another local process to squat the pipe name.
                        if let Ok(next) = create_ipc_pipe_server(&pipe_name, false, admin_only) {
                            server = next;
                            backoff_ms = 50;
                            continue;
                        }
                        drop(server);
                        tokio::select! {
                            _ = cancel.cancelled() => {
                                debug!("Named Pipe IPC server shutting down");
                                break;
                            }
                            _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                        }
                        backoff_ms = (backoff_ms * 2).min(1000);
                        server = loop {
                            let no_live_handles =
                                conn_sem.available_permits() == MAX_CONCURRENT_IPC_CLIENTS;
                            match create_ipc_pipe_server(&pipe_name, no_live_handles, admin_only) {
                                Ok(next) => break next,
                                Err(create_err) => {
                                    warn!(?create_err, backoff_ms, "failed to recreate IPC pipe instance");
                                    tokio::select! {
                                        _ = cancel.cancelled() => {
                                            debug!("Named Pipe IPC server shutting down");
                                            return Ok(());
                                        }
                                        _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                                    }
                                    backoff_ms = (backoff_ms * 2).min(1000);
                                }
                            }
                        };
                        continue;
                    }
                    backoff_ms = 50;
                    let conn = server;
                    server = loop {
                        match create_ipc_pipe_server(&pipe_name, false, admin_only) {
                            Ok(next) => {
                                backoff_ms = 50;
                                break next;
                            }
                            Err(err) => {
                                warn!(?err, backoff_ms, "failed to create next pipe instance; retrying");
                                tokio::select! {
                                    _ = cancel.cancelled() => {
                                        debug!("Named Pipe IPC server shutting down");
                                        return Ok(());
                                    }
                                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                                }
                                backoff_ms = (backoff_ms * 2).min(1000);
                            }
                        }
                    };

                    let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
                        warn!(%pipe_name, "IPC client limit reached; dropping connection");
                        drop(conn);
                        continue;
                    };

                    let handler_c = handler.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let mut pipe = conn;
                        let read_res = tokio::time::timeout(IPC_IO_TIMEOUT, async {
                            let mut len_buf = [0u8; 4];
                            pipe.read_exact(&mut len_buf).await?;
                            let req_len = u32::from_be_bytes(len_buf) as usize;
                            if req_len > MAX_CONTROL_FRAME_SIZE {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::InvalidData,
                                    "IPC frame too large",
                                ));
                            }
                            let mut buf = vec![0u8; req_len];
                            pipe.read_exact(&mut buf).await?;
                            Ok(buf)
                        })
                        .await;
                        let Ok(Ok(buf)) = read_res else {
                            return;
                        };
                        let resp = match decode_ipc_request(&buf) {
                            Ok(req) => handler_c(req).await,
                            Err(err) => IpcResponse::Error {
                                message: err.to_string(),
                            },
                        };
                        if let Ok(encoded) = encode_ipc_response(&resp)
                            && let Ok(len) = u32::try_from(encoded.len())
                        {
                            let _ = tokio::time::timeout(IPC_IO_TIMEOUT, async {
                                let _ = pipe.write_all(&len.to_be_bytes()).await;
                                let _ = pipe.write_all(&encoded).await;
                                let _ = pipe.flush().await;
                            })
                            .await;
                        }
                    });
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_ipc_sddl_never_grants_authenticated_users() {
        let admin = build_ipc_sddl(true).unwrap();
        assert_eq!(admin, "D:(A;;GA;;;SY)(A;;GA;;;BA)");
        assert!(!admin.contains(";AU)"));

        let user = build_ipc_sddl(false).unwrap();
        let sid = current_user_sid_string().unwrap();
        assert!(user.starts_with("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;"));
        assert!(user.contains(&sid));
        assert!(!user.contains(";AU)"));
    }

    #[tokio::test]
    async fn send_ipc_request_times_out_on_silent_server() {
        let pipe_name = format!(r"\\.\pipe\zerocast-timeout-test-{}", rand::random::<u64>());
        let server = create_ipc_pipe_server(&pipe_name, true, false).unwrap();
        let hold = tokio::spawn(async move {
            let _ = server.connect().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        let err = send_ipc_request_with_timeout(
            &pipe_name,
            &IpcRequest::GetStatus,
            Duration::from_millis(150),
        )
        .await
        .unwrap_err();
        match err {
            NetError::Io(io_err) => assert_eq!(io_err.kind(), std::io::ErrorKind::TimedOut),
            other => panic!("expected timeout error, got {other:?}"),
        }
        hold.abort();
    }
}
