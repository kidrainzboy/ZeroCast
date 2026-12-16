use std::{future::Future, sync::Arc, time::Duration};

use zerocast_protocol::{
    IpcRequest, IpcResponse, MAX_CONTROL_FRAME_SIZE, ProtocolError, decode_ipc_request,
    decode_ipc_response, encode_ipc_request, encode_ipc_response,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::NetError;

/// Sends a single [`IpcRequest`] over a Windows Named Pipe and awaits the [`IpcResponse`].
pub async fn send_ipc_request(pipe_name: &str, req: &IpcRequest) -> Result<IpcResponse, NetError> {
    let mut client = loop {
        match ClientOptions::new().open(pipe_name) {
            Ok(c) => break c,
            Err(err) if err.raw_os_error() == Some(231) => {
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
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name)?;

        debug!(%pipe_name, "Windows Named Pipe IPC server listening");

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    debug!("Named Pipe IPC server shutting down");
                    break;
                }
                res = server.connect() => {
                    if let Err(err) = res {
                        warn!(?err, "IPC pipe connect error");
                        continue;
                    }
                    let conn = server;
                    server = match ServerOptions::new().create(&pipe_name) {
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
