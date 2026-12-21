use std::{ffi::c_void, future::Future, sync::Arc, time::Duration};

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
use windows_core::w;

use crate::NetError;

/// Creates a Named Pipe server instance with a DACL granting SYSTEM and Built-in Administrators full
/// access and Authenticated Users read/write access (so a Medium-integrity GUI can control a SYSTEM
/// or elevated daemon), while still rejecting remote network clients.
fn create_ipc_pipe_server(pipe_name: &str, first_instance: bool) -> std::io::Result<NamedPipeServer> {
    let mut opts = ServerOptions::new();
    if first_instance {
        opts.first_pipe_instance(true);
    }
    opts.reject_remote_clients(true);

    let sddl = w!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;AU)");
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let sd_ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl,
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    };
    if sd_ok.is_ok() && !sd.0.is_null() {
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let res = unsafe {
            opts.create_with_security_attributes_raw(pipe_name, (&mut sa as *mut SECURITY_ATTRIBUTES).cast::<c_void>())
        };
        unsafe {
            let _ = LocalFree(HLOCAL(sd.0));
        }
        return res;
    }

    opts.create(pipe_name)
}

/// Sends a single [`IpcRequest`] over a Windows Named Pipe and awaits the [`IpcResponse`].
pub async fn send_ipc_request(pipe_name: &str, req: &IpcRequest) -> Result<IpcResponse, NetError> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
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
    Ok(decode_ipc_response(&buf)?)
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
        let mut server = create_ipc_pipe_server(&pipe_name, true)?;

        debug!(%pipe_name, "Windows Named Pipe IPC server listening");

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
                            match create_ipc_pipe_server(&pipe_name, false) {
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
                    server = match create_ipc_pipe_server(&pipe_name, false) {
                        Ok(next) => next,
                        Err(err) => {
                            warn!(?err, "failed to create next pipe instance");
                            break;
                        }
                    };

                    let handler_c = handler.clone();
                    tokio::spawn(async move {
                        let mut pipe = conn;
                        let mut len_buf = [0u8; 4];
                        if pipe.read_exact(&mut len_buf).await.is_err() {
                            return;
                        }
                        let req_len = u32::from_be_bytes(len_buf) as usize;
                        if req_len > MAX_CONTROL_FRAME_SIZE {
                            return;
                        }
                        let mut buf = vec![0u8; req_len];
                        if pipe.read_exact(&mut buf).await.is_err() {
                            return;
                        }
                        let resp = match decode_ipc_request(&buf) {
                            Ok(req) => handler_c(req).await,
                            Err(err) => IpcResponse::Error {
                                message: err.to_string(),
                            },
                        };
                        if let Ok(encoded) = encode_ipc_response(&resp)
                            && let Ok(len) = u32::try_from(encoded.len())
                        {
                            let _ = pipe.write_all(&len.to_be_bytes()).await;
                            let _ = pipe.write_all(&encoded).await;
                            let _ = pipe.flush().await;
                        }
                    });
                }
            }
        }
        Ok(())
    }
}
