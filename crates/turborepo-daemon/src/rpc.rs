//! Length-prefixed JSON RPC framing for the daemon socket.

use std::io;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::proto;

const MAX_FRAME_SIZE: usize = 64 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub(crate) enum RpcRequest {
    Hello(proto::HelloRequest),
    Shutdown,
    Status,
    DiscoverPackagesBlocking,
    /// An RPC this daemon does not implement. Preserves forward compatibility.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub(crate) enum RpcResponse {
    Hello(proto::HelloResponse),
    Shutdown(proto::ShutdownResponse),
    Status(proto::StatusResponse),
    DiscoverPackagesBlocking(proto::DiscoverPackagesResponse),
    Error(RpcError),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RpcError {
    pub(crate) code: RpcErrorCode,
    pub(crate) message: String,
}

impl RpcError {
    pub(crate) fn new(code: RpcErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn failed_precondition(message: impl Into<String>) -> Self {
        Self::new(RpcErrorCode::FailedPrecondition, message)
    }

    pub(crate) fn unavailable(message: impl Into<String>) -> Self {
        Self::new(RpcErrorCode::Unavailable, message)
    }

    pub(crate) fn unimplemented() -> Self {
        Self::new(RpcErrorCode::Unimplemented, "rpc not implemented on daemon")
    }

    pub(crate) fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(RpcErrorCode::InvalidRequest, message)
    }

    pub(crate) fn timeout() -> Self {
        Self::new(RpcErrorCode::Timeout, "request timed out")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RpcErrorCode {
    FailedPrecondition,
    Unavailable,
    Unimplemented,
    InvalidRequest,
    Timeout,
    Internal,
}

pub(crate) async fn read_frame<R>(reader: &mut R) -> io::Result<Option<Vec<u8>>>
where
    R: AsyncRead + Unpin,
{
    let len = match reader.read_u32().await {
        Ok(len) => len as usize,
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    };
    if len > MAX_FRAME_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "daemon rpc frame too large",
        ));
    }
    let mut buf = vec![0; len];
    reader.read_exact(&mut buf).await?;
    Ok(Some(buf))
}

pub(crate) async fn write_frame<W, T>(writer: &mut W, value: &T) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload =
        serde_json::to_vec(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "daemon rpc frame too large"))?;
    writer.write_u32(len).await?;
    writer.write_all(&payload).await?;
    writer.flush().await
}
