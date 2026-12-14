use crate::{IpcError, IpcRequest, IpcResponse};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MAX_IPC_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Length-prefixed JSON frame helper for local IPC streams.
pub struct IpcStream<S> {
    stream: S,
}

impl<S> IpcStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    pub fn new(stream: S) -> Self {
        Self { stream }
    }

    pub async fn send<T: Serialize>(&mut self, msg: &T) -> Result<(), IpcError> {
        let payload = serde_json::to_vec(msg)?;
        if payload.len() > MAX_IPC_FRAME_BYTES {
            return Err(IpcError::FrameTooLarge(payload.len()));
        }
        let len = payload.len() as u32;
        self.stream.write_all(&len.to_be_bytes()).await?;
        self.stream.write_all(&payload).await?;
        self.stream.flush().await?;
        Ok(())
    }

    pub async fn recv<T: DeserializeOwned>(&mut self) -> Result<T, IpcError> {
        let mut len_buf = [0u8; 4];
        match self.stream.read_exact(&mut len_buf).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Err(IpcError::Closed);
            }
            Err(e) => return Err(IpcError::Io(e)),
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if len > MAX_IPC_FRAME_BYTES {
            return Err(IpcError::FrameTooLarge(len));
        }
        let mut buf = vec![0u8; len];
        self.stream.read_exact(&mut buf).await?;
        Ok(serde_json::from_slice(&buf)?)
    }
}

#[cfg(windows)]
type PlatformStream = tokio::net::windows::named_pipe::NamedPipeServer;

#[cfg(not(windows))]
type PlatformStream = tokio::net::UnixStream;

#[cfg(windows)]
type PlatformClientStream = tokio::net::windows::named_pipe::NamedPipeClient;

#[cfg(not(windows))]
type PlatformClientStream = tokio::net::UnixStream;

/// Local-only IPC server rejecting remote SMB pipe clients on Windows or listening via UDS on Unix.
pub struct IpcServer {
    endpoint: String,
    #[cfg(windows)]
    next_server: tokio::net::windows::named_pipe::NamedPipeServer,
    #[cfg(not(windows))]
    listener: tokio::net::UnixListener,
}

impl IpcServer {
    pub fn bind(endpoint: impl Into<String>) -> Result<Self, IpcError> {
        let endpoint = endpoint.into();
        #[cfg(windows)]
        {
            let next_server = tokio::net::windows::named_pipe::ServerOptions::new()
                .first_pipe_instance(true)
                .reject_remote_clients(true)
                .create(&endpoint)?;
            Ok(Self {
                endpoint,
                next_server,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = std::fs::remove_file(&endpoint);
            let listener = tokio::net::UnixListener::bind(&endpoint)?;
            Ok(Self { endpoint, listener })
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub async fn accept(&mut self) -> Result<IpcStream<PlatformStream>, IpcError> {
        #[cfg(windows)]
        {
            self.next_server.connect().await?;
            let replacement = tokio::net::windows::named_pipe::ServerOptions::new()
                .reject_remote_clients(true)
                .create(&self.endpoint)?;
            let connected = std::mem::replace(&mut self.next_server, replacement);
            Ok(IpcStream::new(connected))
        }
        #[cfg(not(windows))]
        {
            let (stream, _) = self.listener.accept().await?;
            Ok(IpcStream::new(stream))
        }
    }
}

#[cfg(not(windows))]
impl Drop for IpcServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.endpoint);
    }
}

/// Local IPC client connecting to `yestkvm-daemon`.
pub struct IpcClient {
    inner: IpcStream<PlatformClientStream>,
}

impl IpcClient {
    pub async fn connect(endpoint: &str) -> Result<Self, IpcError> {
        #[cfg(windows)]
        {
            use std::time::Duration;
            const ERROR_PIPE_BUSY: i32 = 231;
            for _ in 0..20 {
                match tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint) {
                    Ok(client) => {
                        return Ok(Self {
                            inner: IpcStream::new(client),
                        });
                    }
                    Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Err(e) => return Err(IpcError::Io(e)),
                }
            }
            let client = tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint)?;
            Ok(Self {
                inner: IpcStream::new(client),
            })
        }
        #[cfg(not(windows))]
        {
            let stream = tokio::net::UnixStream::connect(endpoint).await?;
            Ok(Self {
                inner: IpcStream::new(stream),
            })
        }
    }

    pub async fn request(&mut self, req: &IpcRequest) -> Result<IpcResponse, IpcError> {
        self.inner.send(req).await?;
        self.inner.recv().await
    }

    pub async fn send_only(&mut self, req: &IpcRequest) -> Result<(), IpcError> {
        self.inner.send(req).await
    }

    pub async fn recv_response(&mut self) -> Result<IpcResponse, IpcError> {
        self.inner.recv().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OverlayIpcEvent;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn test_endpoint() -> String {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        #[cfg(windows)]
        {
            format!(r"\\.\pipe\yestkvm-test-{pid}-{id}")
        }
        #[cfg(not(windows))]
        {
            format!("/tmp/yestkvm-test-{pid}-{id}.sock")
        }
    }

    #[tokio::test]
    async fn ipc_server_and_client_roundtrip_requests_and_overlay_events() {
        let endpoint = test_endpoint();
        let mut server = IpcServer::bind(&endpoint).unwrap();

        let srv_task = tokio::spawn(async move {
            let mut conn = server.accept().await.unwrap();
            let req: IpcRequest = conn.recv().await.unwrap();
            assert_eq!(req, IpcRequest::Ping);
            conn.send(&IpcResponse::Pong {
                version: "0.1.0".into(),
            })
            .await
            .unwrap();

            let sub: IpcRequest = conn.recv().await.unwrap();
            assert_eq!(sub, IpcRequest::SubscribeOverlay);
            conn.send(&IpcResponse::OverlayEvent(OverlayIpcEvent::Hide))
                .await
                .unwrap();
        });

        let mut client = IpcClient::connect(&endpoint).await.unwrap();
        let pong = client.request(&IpcRequest::Ping).await.unwrap();
        assert_eq!(
            pong,
            IpcResponse::Pong {
                version: "0.1.0".into()
            }
        );

        client
            .send_only(&IpcRequest::SubscribeOverlay)
            .await
            .unwrap();
        let ev = client.recv_response().await.unwrap();
        assert_eq!(ev, IpcResponse::OverlayEvent(OverlayIpcEvent::Hide));

        srv_task.await.unwrap();
    }
}
