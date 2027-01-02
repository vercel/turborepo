//! WebSocket server for devtools.
//!
//! Provides a WebSocket endpoint that clients can connect to receive
//! real-time graph updates as the repository changes.

#[cfg(test)]
use std::net::SocketAddr;
use std::{io::ErrorKind, sync::Arc, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rand::{
    distr::{Alphanumeric, SampleString},
    rng,
};
use sha1::{Digest, Sha1};
use thiserror::Error;
#[cfg(test)]
use tokio::sync::oneshot;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{RwLock, broadcast, mpsc},
};
use tracing::{debug, error, info, warn};
use turbopath::AbsoluteSystemPathBuf;

use crate::{
    types::{GraphState, RepositoryGraphBuilder, ServerMessage},
    watcher::{DevtoolsWatcher, WatchEvent},
};

const AUTH_TOKEN_LENGTH: usize = 32;
const WEBSOCKET_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_HEAD_SIZE: usize = 64 * 1024;
const MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(50);
const OPCODE_CLOSE: u8 = 0x8;
const OPCODE_PING: u8 = 0x9;
const OPCODE_PONG: u8 = 0xa;
const OPCODE_TEXT: u8 = 0x1;

/// Errors that can occur in the devtools server
#[derive(Debug, Error)]
pub enum ServerError {
    #[error("Failed to bind to port {port}: {source}")]
    Bind {
        port: u16,
        #[source]
        source: std::io::Error,
    },

    #[error("Server error: {source}")]
    Server {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },

    #[error("Failed to build package graph: {0}")]
    PackageGraph(String),

    #[error("Failed to load package.json: {0}")]
    PackageJson(String),

    #[error("File watcher error: {0}")]
    Watcher(#[from] crate::watcher::WatchError),

    #[error("Failed to build task graph: {0}")]
    TaskGraph(String),
}

/// Shared state for the WebSocket server
#[derive(Clone)]
struct AppState {
    /// Current graph state
    graph_state: Arc<RwLock<GraphState>>,
    /// Channel to notify clients of updates
    update_tx: broadcast::Sender<()>,
    /// Per-session token required for WebSocket upgrades
    auth_token: String,
    /// Browser origin allowed to connect to this local server
    allowed_origin: String,
}

/// The devtools WebSocket server
pub struct DevtoolsServer<T: RepositoryGraphBuilder> {
    repo_root: AbsoluteSystemPathBuf,
    port: u16,
    task_graph_builder: T,
    watcher_paths: Vec<AbsoluteSystemPathBuf>,
    auth_token: String,
    allowed_origin: String,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy)]
struct ServerReady {
    addr: SocketAddr,
    refresh_ready: bool,
}

impl<T: RepositoryGraphBuilder + 'static> DevtoolsServer<T> {
    /// Creates a server that watches additional exact configuration paths.
    pub fn new_with_paths(
        repo_root: AbsoluteSystemPathBuf,
        port: u16,
        task_graph_builder: T,
        allowed_origin: impl Into<String>,
        watcher_paths: Vec<AbsoluteSystemPathBuf>,
    ) -> Self {
        Self {
            repo_root,
            port,
            task_graph_builder,
            watcher_paths,
            auth_token: generate_auth_token(),
            allowed_origin: allowed_origin.into(),
        }
    }

    /// Returns the per-session token clients must present when connecting
    pub fn auth_token(&self) -> &str {
        &self.auth_token
    }

    /// Run the server until shutdown
    pub async fn run(mut self) -> Result<(), ServerError> {
        let watcher_paths = std::mem::take(&mut self.watcher_paths);
        let watcher = DevtoolsWatcher::new_with_paths(self.repo_root.clone(), watcher_paths)?;
        #[cfg(test)]
        {
            self.run_with_watcher(watcher, None).await
        }
        #[cfg(not(test))]
        {
            self.run_with_watcher(watcher).await
        }
    }

    #[cfg(test)]
    async fn run_until_shutdown(
        mut self,
        ready_tx: Option<oneshot::Sender<ServerReady>>,
    ) -> Result<(), ServerError> {
        let watcher_paths = std::mem::take(&mut self.watcher_paths);
        let watcher = DevtoolsWatcher::new_with_paths(self.repo_root.clone(), watcher_paths)?;
        self.run_with_watcher(watcher, ready_tx).await
    }

    async fn run_with_watcher(
        self,
        watcher: DevtoolsWatcher,
        #[cfg(test)] ready_tx: Option<oneshot::Sender<ServerReady>>,
    ) -> Result<(), ServerError> {
        let mut watch_rx = watcher.subscribe();
        let refresh_ready = match watcher.wait_ready().await {
            Ok(()) => true,
            Err(error) => {
                warn!("Devtools file watching unavailable, serving initial graph only: {error}");
                false
            }
        };

        let initial_state = build_graph_state(&self.repo_root, &self.task_graph_builder).await?;
        let graph_state = Arc::new(RwLock::new(initial_state));
        let (update_tx, _) = broadcast::channel::<()>(16);

        let app_state = AppState {
            graph_state: graph_state.clone(),
            update_tx: update_tx.clone(),
            auth_token: self.auth_token,
            allowed_origin: self.allowed_origin,
        };

        let addr = format!("127.0.0.1:{}", self.port);
        let listener = TcpListener::bind(&addr)
            .await
            .map_err(|e| ServerError::Bind {
                port: self.port,
                source: e,
            })?;
        let bound_addr = listener.local_addr().map_err(|e| ServerError::Server {
            operation: "local_addr",
            source: e,
        })?;

        let _watcher = if refresh_ready {
            let repo_root_clone = self.repo_root.clone();
            let task_graph_builder = self.task_graph_builder;
            tokio::spawn(async move {
                while let Ok(WatchEvent::FilesChanged)
                | Err(broadcast::error::RecvError::Lagged(_)) = watch_rx.recv().await
                {
                    info!("Files changed, rebuilding graph...");
                    match build_graph_state(&repo_root_clone, &task_graph_builder).await {
                        Ok(new_state) => {
                            *graph_state.write().await = new_state;
                            let _ = update_tx.send(());
                            info!("Graph rebuilt successfully");
                        }
                        Err(e) => {
                            warn!("Failed to rebuild graph: {}", e);
                        }
                    }
                }
                debug!("File watcher task ended");
            });
            Some(watcher)
        } else {
            drop(watch_rx);
            drop(update_tx);
            drop(self.task_graph_builder);
            drop(watcher);
            None
        };

        #[cfg(test)]
        if let Some(ready_tx) = ready_tx {
            let _ = ready_tx.send(ServerReady {
                addr: bound_addr,
                refresh_ready,
            });
        }

        info!("Devtools server listening on ws://{}", bound_addr);

        loop {
            let (stream, _) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    if let Some(delay) = accept_retry_delay(&error) {
                        warn!("Devtools server accept error, retrying: {}", error);
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        continue;
                    }
                    return Err(crate::server::ServerError::Server {
                        operation: "accept",
                        source: error,
                    });
                }
            };
            let state = app_state.clone();
            tokio::spawn(async move {
                if let Err(error) = handle_connection(stream, state).await {
                    debug!("Devtools connection error: {}", error);
                }
            });
        }
    }
}

fn accept_retry_delay(error: &std::io::Error) -> Option<Duration> {
    let exhaustion = error
        .raw_os_error()
        .is_some_and(is_file_descriptor_exhaustion);
    if exhaustion
        || matches!(
            error.kind(),
            ErrorKind::WouldBlock
                | ErrorKind::ConnectionAborted
                | ErrorKind::ConnectionReset
                | ErrorKind::TimedOut
        )
    {
        Some(ACCEPT_RETRY_DELAY)
    } else if error.kind() == ErrorKind::Interrupted {
        Some(Duration::ZERO)
    } else {
        None
    }
}

fn is_file_descriptor_exhaustion(code: i32) -> bool {
    #[cfg(unix)]
    {
        // ENOMEM, ENFILE, EMFILE, ENOBUFS (macOS) and ENOBUFS (Linux).
        matches!(code, 12 | 23 | 24 | 55 | 105)
    }
    #[cfg(windows)]
    {
        // WSAEMFILE, WSAENOBUFS.
        matches!(code, 10024 | 10055)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = code;
        false
    }
}

fn generate_auth_token() -> String {
    let mut rng = rng();
    Alphanumeric.sample_string(&mut rng, AUTH_TOKEN_LENGTH)
}

fn validate_ws_request(
    headers: &[(String, String)],
    token: Option<&str>,
    auth_token: &str,
    allowed_origin: &str,
) -> Result<(), u16> {
    let Some(origin) = header_value(headers, "origin") else {
        return Err(403);
    };

    if origin != allowed_origin {
        return Err(403);
    }

    if token != Some(auth_token) {
        return Err(401);
    }

    Ok(())
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

struct RequestHead {
    method: String,
    target: String,
    version: String,
    headers: Vec<(String, String)>,
}

fn parse_request_head(head: &[u8]) -> Result<RequestHead, ()> {
    let head = std::str::from_utf8(head).map_err(|_| ())?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().ok_or(())?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or(())?.to_string();
    let target = parts.next().ok_or(())?.to_string();
    let version = parts.next().ok_or(())?.to_string();
    if parts.next().is_some() {
        return Err(());
    }

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').ok_or(())?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }

    Ok(RequestHead {
        method,
        target,
        version,
        headers,
    })
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn read_request_head(stream: &mut TcpStream) -> std::io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(position) = find_header_end(&buffer) {
            let head = buffer[..position].to_vec();
            let pending = buffer[position + 4..].to_vec();
            return Ok(Some((head, pending)));
        }
        if buffer.len() > MAX_HEAD_SIZE {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "HTTP request head too large",
            ));
        }
        match stream.read(&mut chunk).await {
            Ok(0) => return Ok(None),
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn upgrade_key(headers: &[(String, String)]) -> Result<String, u16> {
    let Some(connection) = header_value(headers, "connection") else {
        return Err(400);
    };
    if !connection
        .split(',')
        .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
    {
        return Err(400);
    }

    let Some(upgrade) = header_value(headers, "upgrade") else {
        return Err(400);
    };
    if !upgrade.eq_ignore_ascii_case("websocket") {
        return Err(400);
    }

    let Some(version) = header_value(headers, "sec-websocket-version") else {
        return Err(400);
    };
    if version != "13" {
        return Err(400);
    }

    let Some(key) = header_value(headers, "sec-websocket-key") else {
        return Err(400);
    };
    if key.trim().is_empty() {
        return Err(400);
    }

    Ok(key.trim().to_string())
}

fn accept_key(key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(WEBSOCKET_GUID.as_bytes());
    STANDARD.encode(hasher.finalize())
}

fn query_token(query: &str) -> Option<String> {
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(key) == "token" {
            return Some(percent_decode(value));
        }
    }
    None
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let Some(high) = hex_digit(bytes[index + 1]) else {
                    decoded.push(bytes[index]);
                    index += 1;
                    continue;
                };
                let Some(low) = hex_digit(bytes[index + 2]) else {
                    decoded.push(bytes[index]);
                    index += 1;
                    continue;
                };
                decoded.push((high << 4) | low);
                index += 3;
            }
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

async fn write_error_response(stream: &mut TcpStream, status: u16) -> std::io::Result<()> {
    let reason = match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        426 => "Upgrade Required",
        _ => "Error",
    };
    let response =
        format!("HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await
}

async fn handle_connection(mut stream: TcpStream, state: AppState) -> std::io::Result<()> {
    let Some((head, pending)) = read_request_head(&mut stream).await? else {
        return Ok(());
    };
    let Ok(request) = parse_request_head(&head) else {
        return write_error_response(&mut stream, 400).await;
    };

    let (path, query) = request
        .target
        .split_once('?')
        .unwrap_or((request.target.as_str(), ""));
    if path != "/" {
        return write_error_response(&mut stream, 404).await;
    }
    if request.method != "GET" {
        return write_error_response(&mut stream, 405).await;
    }
    if request.version != "HTTP/1.1" {
        return write_error_response(&mut stream, 426).await;
    }

    let key = match upgrade_key(&request.headers) {
        Ok(key) => key,
        Err(status) => return write_error_response(&mut stream, status).await,
    };
    let token = query_token(query);
    if let Err(status) = validate_ws_request(
        &request.headers,
        token.as_deref(),
        &state.auth_token,
        &state.allowed_origin,
    ) {
        return write_error_response(&mut stream, status).await;
    }

    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: \
         websocket\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        accept_key(&key)
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;

    let AppState {
        graph_state,
        update_tx,
        ..
    } = state;
    let update_rx = update_tx.subscribe();
    drop(update_tx);

    handle_socket(stream, pending, graph_state, update_rx).await;
    Ok(())
}

struct WsFrame {
    opcode: u8,
    payload: Vec<u8>,
}

enum WsEvent {
    Frame { opcode: u8, payload: Vec<u8> },
    Error(String),
}

fn parse_frame(buffer: &[u8]) -> Result<Option<(WsFrame, usize)>, String> {
    if buffer.len() < 2 {
        return Ok(None);
    }
    let first = buffer[0];
    let second = buffer[1];
    if first & 0x70 != 0 {
        return Err("reserved WebSocket bits set".to_string());
    }
    let opcode = first & 0x0f;
    if second & 0x80 == 0 {
        return Err("client frame not masked".to_string());
    }
    let length_code = second & 0x7f;
    let mut cursor = 2;
    let payload_len = if length_code <= 125 {
        usize::from(length_code)
    } else if length_code == 126 {
        if buffer.len() < cursor + 2 {
            return Ok(None);
        }
        let length = u16::from_be_bytes([buffer[cursor], buffer[cursor + 1]]);
        cursor += 2;
        usize::from(length)
    } else {
        if buffer.len() < cursor + 8 {
            return Ok(None);
        }
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&buffer[cursor..cursor + 8]);
        cursor += 8;
        usize::try_from(u64::from_be_bytes(bytes))
            .map_err(|_| "frame length overflow".to_string())?
    };
    if payload_len > MAX_FRAME_SIZE {
        return Err(format!("frame too large: {payload_len}"));
    }
    let fin = first & 0x80 != 0;
    let mask_end = cursor + 4;
    if buffer.len() < mask_end {
        return Ok(None);
    }
    let mask = [
        buffer[cursor],
        buffer[cursor + 1],
        buffer[cursor + 2],
        buffer[cursor + 3],
    ];
    cursor = mask_end;
    let Some(frame_end) = cursor.checked_add(payload_len) else {
        return Err("frame length overflow".to_string());
    };
    if buffer.len() < frame_end {
        return Ok(None);
    }
    if opcode >= 0x8 && (payload_len > 125 || !fin) {
        return Err("invalid control frame".to_string());
    }
    let mut payload = buffer[cursor..frame_end].to_vec();
    for (index, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask[index % 4];
    }
    Ok(Some((WsFrame { opcode, payload }, frame_end)))
}

async fn read_ws_loop<R: AsyncRead + Unpin>(
    mut reader: R,
    mut pending: Vec<u8>,
    sender: mpsc::Sender<WsEvent>,
) {
    let mut chunk = [0u8; 4096];
    loop {
        match parse_frame(&pending) {
            Ok(Some((frame, consumed))) => {
                pending.drain(..consumed);
                let is_close = frame.opcode == OPCODE_CLOSE;
                if sender
                    .send(WsEvent::Frame {
                        opcode: frame.opcode,
                        payload: frame.payload,
                    })
                    .await
                    .is_err()
                    || is_close
                {
                    return;
                }
            }
            Ok(None) => match reader.read(&mut chunk).await {
                Ok(0) => return,
                Ok(read) => pending.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => {
                    let _ = sender.send(WsEvent::Error(error.to_string())).await;
                    return;
                }
            },
            Err(error) => {
                let _ = sender.send(WsEvent::Error(error)).await;
                return;
            }
        }
    }
}

async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    opcode: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut header = [0u8; 10];
    header[0] = 0x80 | (opcode & 0x0f);
    let header_len = match payload.len() {
        len @ 0..=125 => {
            header[1] = len as u8;
            2
        }
        len @ 126..=65535 => {
            header[1] = 126;
            header[2..4].copy_from_slice(&(len as u16).to_be_bytes());
            4
        }
        len => {
            header[1] = 127;
            header[2..10].copy_from_slice(&(len as u64).to_be_bytes());
            10
        }
    };
    writer.write_all(&header[..header_len]).await?;
    writer.write_all(payload).await?;
    writer.flush().await
}

async fn handle_socket(
    stream: TcpStream,
    pending: Vec<u8>,
    graph_state: Arc<RwLock<GraphState>>,
    update_rx: broadcast::Receiver<()>,
) {
    let (reader, writer) = stream.into_split();
    handle_socket_parts(reader, writer, pending, graph_state, update_rx).await;
}

async fn handle_socket_parts<R, W>(
    reader: R,
    mut writer: W,
    pending: Vec<u8>,
    graph_state: Arc<RwLock<GraphState>>,
    update_rx: broadcast::Receiver<()>,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    let (sender, mut receiver) = mpsc::channel(16);
    let reader_task = tokio::spawn(read_ws_loop(reader, pending, sender));
    handle_socket_loop(&mut writer, &mut receiver, graph_state, update_rx).await;
    reader_task.abort();
    let _ = reader_task.await;
}

async fn handle_socket_loop<W>(
    writer: &mut W,
    receiver: &mut mpsc::Receiver<WsEvent>,
    graph_state: Arc<RwLock<GraphState>>,
    mut update_rx: broadcast::Receiver<()>,
) where
    W: AsyncWrite + Unpin,
{
    let init_state = graph_state.read().await.clone();
    let init_msg = match serde_json::to_string(&ServerMessage::Init { data: init_state }) {
        Ok(message) => message,
        Err(e) => {
            error!("Failed to serialize initial state: {}", e);
            return;
        }
    };
    if let Err(e) = write_frame(writer, OPCODE_TEXT, init_msg.as_bytes()).await {
        error!("Failed to send initial state: {}", e);
        return;
    }
    debug!("Client connected, sent initial state");

    loop {
        tokio::select! {
            event = receiver.recv() => {
                match event {
                    Some(WsEvent::Frame {
                        opcode: OPCODE_CLOSE,
                        payload,
                    }) => {
                        let _ = write_frame(writer, OPCODE_CLOSE, &payload).await;
                        debug!("Client disconnected");
                        break;
                    }
                    Some(WsEvent::Frame {
                        opcode: OPCODE_PING,
                        payload,
                    }) => {
                        if write_frame(writer, OPCODE_PONG, &payload).await.is_err() {
                            break;
                        }
                    }
                    Some(WsEvent::Frame { .. }) => {}
                    Some(WsEvent::Error(error)) => {
                        debug!("WebSocket error: {}", error);
                        break;
                    }
                    None => {
                        debug!("Client connection closed");
                        break;
                    }
                }
            }
            result = update_rx.recv() => {
                if result.is_err() {
                    break;
                }

                let new_state = graph_state.read().await.clone();
                let update_msg = match serde_json::to_string(&ServerMessage::Update { data: new_state }) {
                    Ok(message) => message,
                    Err(e) => {
                        error!("Failed to serialize graph update: {}", e);
                        break;
                    }
                };
                if let Err(e) = write_frame(writer, OPCODE_TEXT, update_msg.as_bytes()).await {
                    warn!("Failed to send update: {}", e);
                    break;
                }
                debug!("Sent graph update to client");
            }
        }
    }
}

async fn build_graph_state(
    repo_root: &AbsoluteSystemPathBuf,
    task_graph_builder: &dyn RepositoryGraphBuilder,
) -> Result<GraphState, ServerError> {
    let graphs = task_graph_builder
        .build_graphs()
        .await
        .map_err(|e| ServerError::TaskGraph(e.to_string()))?;

    Ok(GraphState {
        package_graph: graphs.package_graph,
        task_graph: graphs.task_graph,
        repo_root: repo_root.to_string(),
        turbo_version: env!("CARGO_PKG_VERSION").to_string(),
    })
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        fs,
        future::Future,
        pin::Pin,
        sync::{Mutex, atomic::AtomicBool},
        time::Duration,
    };

    use super::*;
    use crate::types::{
        GraphData, GraphEdge, GraphState, PackageGraphData, PackageNode, TaskGraphData,
        TaskGraphError, TaskNode,
    };

    const AUTH_TOKEN: &str = "session-token";
    const ALLOWED_ORIGIN: &str = "https://turborepo.dev";
    const SAMPLE_WS_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

    fn test_app_state(auth_token: &str) -> (AppState, broadcast::Sender<()>) {
        let state = GraphState {
            package_graph: PackageGraphData {
                nodes: Vec::new(),
                edges: Vec::new(),
            },
            task_graph: TaskGraphData {
                nodes: Vec::new(),
                edges: Vec::new(),
            },
            repo_root: "/tmp".to_string(),
            turbo_version: "test".to_string(),
        };
        let (update_tx, _) = broadcast::channel(16);
        let app_state = AppState {
            graph_state: Arc::new(RwLock::new(state)),
            update_tx: update_tx.clone(),
            auth_token: auth_token.to_string(),
            allowed_origin: ALLOWED_ORIGIN.to_string(),
        };
        (app_state, update_tx)
    }

    fn handshake_request_with_target(target: &str, origin: Option<&str>) -> String {
        let origin = origin
            .map(|origin| format!("Origin: {origin}\r\n"))
            .unwrap_or_default();
        format!(
            "GET {target} HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: \
             websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: \
             13\r\n{origin}\r\n"
        )
    }

    fn handshake_request(token: Option<&str>, origin: Option<&str>) -> String {
        let target = token
            .map(|token| format!("/?token={token}"))
            .unwrap_or_else(|| "/".to_string());
        handshake_request_with_target(&target, origin)
    }

    struct ScriptedGraphBuilder {
        next: Arc<Mutex<Result<GraphData, String>>>,
        builds: mpsc::UnboundedSender<Result<(), ()>>,
        first_build_gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
        dropped: Option<oneshot::Sender<()>>,
    }

    impl ScriptedGraphBuilder {
        fn new(
            next: Arc<Mutex<Result<GraphData, String>>>,
            builds: mpsc::UnboundedSender<Result<(), ()>>,
            dropped: Option<oneshot::Sender<()>>,
        ) -> Self {
            Self {
                next,
                builds,
                first_build_gate: Mutex::new(None),
                dropped,
            }
        }

        fn with_first_build_gate(
            mut self,
            started_tx: oneshot::Sender<()>,
            release_rx: oneshot::Receiver<()>,
        ) -> Self {
            self.first_build_gate = Mutex::new(Some((started_tx, release_rx)));
            self
        }
    }

    impl Drop for ScriptedGraphBuilder {
        fn drop(&mut self) {
            if let Some(dropped) = self.dropped.take() {
                let _ = dropped.send(());
            }
        }
    }

    impl RepositoryGraphBuilder for ScriptedGraphBuilder {
        fn build_graphs(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<GraphData, TaskGraphError>> + Send + '_>> {
            let result = self
                .next
                .lock()
                .expect("lock scripted graph state")
                .clone()
                .map_err(TaskGraphError::BuildError);
            let gate = self
                .first_build_gate
                .lock()
                .expect("lock first build gate")
                .take();
            let builds = self.builds.clone();
            Box::pin(async move {
                if let Some((started_tx, release_rx)) = gate {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                }
                let _ = builds.send(result.as_ref().map(|_| ()).map_err(|_| ()));
                result
            })
        }
    }

    fn make_graph(
        packages: &[(&str, &str, &[&str])],
        pkg_edges: &[(&str, &str)],
        tasks: &[(&str, &str, &str)],
    ) -> GraphData {
        let mut nodes = vec![PackageNode {
            id: crate::graph::ROOT_PACKAGE_ID.to_string(),
            name: "(root)".to_string(),
            path: String::new(),
            scripts: vec!["build".to_string()],
            is_root: true,
        }];
        for (name, path, scripts) in packages {
            nodes.push(PackageNode {
                id: (*name).to_string(),
                name: (*name).to_string(),
                path: (*path).to_string(),
                scripts: scripts.iter().map(|s| (*s).to_string()).collect(),
                is_root: false,
            });
        }
        let edges = pkg_edges
            .iter()
            .map(|(source, target)| GraphEdge {
                source: (*source).to_string(),
                target: (*target).to_string(),
            })
            .collect();
        let task_nodes = tasks
            .iter()
            .map(|(package, task, script)| TaskNode {
                id: format!("{package}#{task}"),
                package: (*package).to_string(),
                task: (*task).to_string(),
                script: (*script).to_string(),
            })
            .collect();
        GraphData {
            package_graph: PackageGraphData { nodes, edges },
            task_graph: TaskGraphData {
                nodes: task_nodes,
                edges: Vec::new(),
            },
        }
    }

    fn package_ids(state: &GraphState) -> BTreeSet<&str> {
        state
            .package_graph
            .nodes
            .iter()
            .map(|node| node.id.as_str())
            .collect()
    }

    fn task_ids(state: &GraphState) -> BTreeSet<&str> {
        state
            .task_graph
            .nodes
            .iter()
            .map(|node| node.id.as_str())
            .collect()
    }

    fn masked_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mask = [0x37, 0xfa, 0x21, 0x3d];
        assert!(payload.len() <= 125);
        let mut frame = vec![0x80 | opcode, 0x80 | payload.len() as u8];
        frame.extend_from_slice(&mask);
        for (index, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[index % 4]);
        }
        frame
    }

    async fn connect_ws(address: SocketAddr, request: &str) -> (TcpStream, String, Vec<u8>) {
        let mut stream = TcpStream::connect(address).await.expect("connect");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write handshake");
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let read = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut chunk))
                .await
                .expect("handshake timeout")
                .expect("read handshake");
            assert!(read > 0, "connection closed before response head");
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(position) = find_header_end(&buffer) {
                let head = String::from_utf8_lossy(&buffer[..position]).into_owned();
                buffer.drain(..position + 4);
                return (stream, head, buffer);
            }
        }
    }

    async fn read_server_frame(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> (u8, Vec<u8>) {
        loop {
            if buffer.len() >= 2 {
                assert_eq!(buffer[1] & 0x80, 0, "server frame must not be masked");
                let opcode = buffer[0] & 0x0f;
                let length_code = buffer[1] & 0x7f;
                let (header_len, payload_len) = if length_code <= 125 {
                    (2, usize::from(length_code))
                } else if length_code == 126 {
                    if buffer.len() < 4 {
                        (0, 0)
                    } else {
                        (4, usize::from(u16::from_be_bytes([buffer[2], buffer[3]])))
                    }
                } else if buffer.len() < 10 {
                    (0, 0)
                } else {
                    let mut bytes = [0u8; 8];
                    bytes.copy_from_slice(&buffer[2..10]);
                    (
                        10,
                        usize::try_from(u64::from_be_bytes(bytes)).expect("frame length"),
                    )
                };
                if header_len > 0 && buffer.len() >= header_len + payload_len {
                    let payload = buffer[header_len..header_len + payload_len].to_vec();
                    buffer.drain(..header_len + payload_len);
                    return (opcode, payload);
                }
            }
            let mut chunk = [0u8; 4096];
            let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
                .await
                .expect("read frame timeout")
                .expect("read frame");
            assert!(read > 0, "connection closed before frame");
            buffer.extend_from_slice(&chunk[..read]);
        }
    }

    async fn read_server_message(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> ServerMessage {
        let (opcode, payload) = read_server_frame(stream, buffer).await;
        assert_eq!(opcode, OPCODE_TEXT);
        serde_json::from_slice(&payload).expect("valid server JSON message")
    }

    async fn read_until_update(
        stream: &mut TcpStream,
        buffer: &mut Vec<u8>,
        allowed_previous_packages: &BTreeSet<&str>,
        target_packages: &BTreeSet<&str>,
    ) -> GraphState {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let ServerMessage::Update { data } = read_server_message(stream, buffer).await
                else {
                    panic!("expected Update message");
                };
                let packages = package_ids(&data);
                if &packages == target_packages {
                    return data;
                }
                assert_eq!(
                    &packages, allowed_previous_packages,
                    "observed unexpected intermediate package set before converging to \
                     {target_packages:?}"
                );
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timeout waiting for graph update {target_packages:?}"))
    }

    async fn read_until_eof(stream: &mut TcpStream) {
        let mut chunk = [0u8; 256];
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match stream.read(&mut chunk).await {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error) if error.kind() == ErrorKind::ConnectionReset => break,
                    Err(error) => panic!("read EOF failed: {error}"),
                }
            }
        })
        .await
        .expect("EOF timeout");
    }

    async fn send_raw_request(app_state: AppState, request: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let address = listener.local_addr().expect("listener address");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept connection");
            handle_connection(stream, app_state).await
        });

        let mut stream = TcpStream::connect(address).await.expect("connect");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write request");
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let read = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut chunk))
                .await
                .expect("read timeout")
                .expect("read response");
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }

        let result = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("server finishes")
            .expect("server join");
        result.expect("connection handled");
        String::from_utf8_lossy(&buffer).into_owned()
    }

    #[test]
    fn auth_token_is_unguessable_url_safe_value() {
        let tempdir = tempfile::tempdir().expect("create temporary repository");
        let root =
            AbsoluteSystemPathBuf::try_from(tempdir.path()).expect("absolute repository root");
        let (builds_tx, _) = mpsc::unbounded_channel();
        let next = Arc::new(Mutex::new(Ok(make_graph(&[], &[], &[]))));
        let first = DevtoolsServer::new_with_paths(
            root.clone(),
            0,
            ScriptedGraphBuilder::new(next.clone(), builds_tx.clone(), None),
            ALLOWED_ORIGIN,
            Vec::new(),
        );
        let second = DevtoolsServer::new_with_paths(
            root,
            0,
            ScriptedGraphBuilder::new(next, builds_tx, None),
            ALLOWED_ORIGIN,
            Vec::new(),
        );

        assert_eq!(first.auth_token().len(), AUTH_TOKEN_LENGTH);
        assert!(
            first
                .auth_token()
                .chars()
                .all(|c| c.is_ascii_alphanumeric())
        );
        assert_ne!(first.auth_token(), second.auth_token());
    }

    #[test]
    fn retries_recoverable_accept_errors() {
        assert_eq!(
            accept_retry_delay(&std::io::Error::from(ErrorKind::Interrupted)),
            Some(Duration::ZERO)
        );
        for kind in [
            ErrorKind::WouldBlock,
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionReset,
            ErrorKind::TimedOut,
        ] {
            assert!(
                accept_retry_delay(&std::io::Error::from(kind)).is_some(),
                "{kind:?}"
            );
        }
        #[cfg(unix)]
        for code in [12, 23, 24, 55, 105] {
            assert!(
                accept_retry_delay(&std::io::Error::from_raw_os_error(code)).is_some(),
                "{code}"
            );
        }
        #[cfg(windows)]
        for code in [10024, 10055] {
            assert!(
                accept_retry_delay(&std::io::Error::from_raw_os_error(code)).is_some(),
                "{code}"
            );
        }
        assert_eq!(
            accept_retry_delay(&std::io::Error::from(ErrorKind::PermissionDenied)),
            None
        );
    }

    struct DropFlagReader {
        dropped: Arc<AtomicBool>,
    }

    impl AsyncRead for DropFlagReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    impl Drop for DropFlagReader {
        fn drop(&mut self) {
            self.dropped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    struct FailingWriter;

    impl AsyncWrite for FailingWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::Error::new(ErrorKind::BrokenPipe, "closed")))
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn cancels_detached_reader_when_connection_handler_exits() {
        let (app_state, _update_tx) = test_app_state(AUTH_TOKEN);
        let update_rx = app_state.update_tx.subscribe();
        let dropped = Arc::new(AtomicBool::new(false));
        let reader = DropFlagReader {
            dropped: dropped.clone(),
        };

        handle_socket_parts(
            reader,
            FailingWriter,
            Vec::new(),
            app_state.graph_state,
            update_rx,
        )
        .await;

        assert!(
            dropped.load(std::sync::atomic::Ordering::SeqCst),
            "reader task must be cancelled when the connection handler exits"
        );
    }

    #[tokio::test]
    async fn routes_devtools_requests_and_rejects_invalid_handshakes() {
        let rejection_cases = [
            (
                "GET /other HTTP/1.1\r\nHost: localhost\r\n\r\n".to_string(),
                "HTTP/1.1 404 Not Found",
            ),
            (
                "POST / HTTP/1.1\r\nHost: localhost\r\n\r\n".to_string(),
                "HTTP/1.1 405 Method Not Allowed",
            ),
            (
                "GET / HTTP/1.0\r\nHost: localhost\r\n\r\n".to_string(),
                "HTTP/1.1 426 Upgrade Required",
            ),
            (
                "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n".to_string(),
                "HTTP/1.1 400 Bad Request",
            ),
            (
                handshake_request(Some(AUTH_TOKEN), None),
                "HTTP/1.1 403 Forbidden",
            ),
            (
                handshake_request(Some(AUTH_TOKEN), Some("https://example.com")),
                "HTTP/1.1 403 Forbidden",
            ),
            (
                handshake_request(Some("wrong-token"), Some("https://example.com")),
                "HTTP/1.1 403 Forbidden",
            ),
            (
                handshake_request(None, Some(ALLOWED_ORIGIN)),
                "HTTP/1.1 401 Unauthorized",
            ),
            (
                handshake_request_with_target("/?port=9876", Some(ALLOWED_ORIGIN)),
                "HTTP/1.1 401 Unauthorized",
            ),
            (
                handshake_request_with_target("/?token=&x=1", Some(ALLOWED_ORIGIN)),
                "HTTP/1.1 401 Unauthorized",
            ),
            (
                handshake_request(Some("wrong-token"), Some(ALLOWED_ORIGIN)),
                "HTTP/1.1 401 Unauthorized",
            ),
        ];
        for (request, expected) in rejection_cases {
            let (app_state, _update_tx) = test_app_state(AUTH_TOKEN);
            let response = send_raw_request(app_state, &request).await;
            assert!(
                response.starts_with(expected),
                "expected {expected}, got {response}"
            );
        }

        let upgrade_cases = [
            (AUTH_TOKEN, format!("/?token={AUTH_TOKEN}")),
            ("abc-123", "/?port=9876&token=abc%2D123&x=1".to_string()),
            ("abc+123 456", "/?token=abc%2B123+456&x=1".to_string()),
        ];
        for (expected_token, target) in upgrade_cases {
            let (app_state, _update_tx) = test_app_state(expected_token);
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind test listener");
            let address = listener.local_addr().expect("listener address");
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.expect("accept connection");
                handle_connection(stream, app_state).await
            });

            let request = handshake_request_with_target(&target, Some(ALLOWED_ORIGIN));
            let (stream, head, _) = connect_ws(address, &request).await;
            assert!(
                head.starts_with("HTTP/1.1 101 Switching Protocols"),
                "expected 101 for {target}, got {head}"
            );
            assert!(head.contains(&format!("Sec-WebSocket-Accept: {SAMPLE_WS_ACCEPT}")));

            drop(stream);
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .expect("server finishes")
                .expect("server join")
                .expect("connection handled");
        }
    }

    #[tokio::test]
    async fn handles_websocket_control_frames_and_client_disconnect() {
        let (app_state, _update_tx) = test_app_state(AUTH_TOKEN);
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let address = listener.local_addr().expect("listener address");
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (stream, _) = listener.accept().await.expect("accept connection");
                handle_connection(stream, app_state.clone())
                    .await
                    .expect("connection handled");
            }
        });

        let valid_handshake = handshake_request(Some(AUTH_TOKEN), Some(ALLOWED_ORIGIN));

        let (mut stream, head, mut buffer) = connect_ws(address, &valid_handshake).await;
        assert!(head.starts_with("HTTP/1.1 101 Switching Protocols"));
        assert!(head.contains(&format!("Sec-WebSocket-Accept: {SAMPLE_WS_ACCEPT}")));
        assert!(matches!(
            read_server_message(&mut stream, &mut buffer).await,
            ServerMessage::Init { .. }
        ));

        stream
            .write_all(&masked_frame(OPCODE_TEXT, b"hello"))
            .await
            .expect("write masked text frame");
        stream
            .write_all(&masked_frame(OPCODE_PING, b"ping"))
            .await
            .expect("write ping");
        let (opcode, payload) = read_server_frame(&mut stream, &mut buffer).await;
        assert_eq!(opcode, OPCODE_PONG);
        assert_eq!(payload, b"ping");

        stream
            .write_all(&masked_frame(OPCODE_CLOSE, &[0x03, 0xe8]))
            .await
            .expect("write close");
        let (opcode, payload) = read_server_frame(&mut stream, &mut buffer).await;
        assert_eq!(opcode, OPCODE_CLOSE);
        assert_eq!(payload, vec![0x03, 0xe8]);
        drop(stream);

        let (mut abrupt_stream, _, mut abrupt_buffer) = connect_ws(address, &valid_handshake).await;
        assert!(matches!(
            read_server_message(&mut abrupt_stream, &mut abrupt_buffer).await,
            ServerMessage::Init { .. }
        ));
        drop(abrupt_stream);

        let (mut unmasked_stream, _, mut unmasked_buffer) =
            connect_ws(address, &valid_handshake).await;
        assert!(matches!(
            read_server_message(&mut unmasked_stream, &mut unmasked_buffer).await,
            ServerMessage::Init { .. }
        ));
        unmasked_stream
            .write_all(&[0x80 | OPCODE_TEXT, 0x02, b'h', b'i'])
            .await
            .expect("write unmasked frame");
        read_until_eof(&mut unmasked_stream).await;
        drop(unmasked_stream);

        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("server finishes all connections")
            .expect("server join");
    }

    #[tokio::test]
    async fn refreshes_graph_across_successive_changes_and_releases_resources_on_shutdown() {
        let tempdir = tempfile::tempdir().expect("create temporary repository");
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path())
            .expect("absolute repository root")
            .to_realpath()
            .expect("canonical repository root");
        let pkg_json = repo_root.join_component("package.json");
        fs::write(pkg_json.as_std_path(), r#"{"name":"root","version":"1"}"#)
            .expect("write initial package.json");

        let gen1 = make_graph(
            &[
                ("web", "packages/web", &["build"]),
                ("api", "packages/api", &["build"]),
            ],
            &[("web", "api")],
            &[
                ("web", "build", "next build"),
                ("api", "build", "tsc --build"),
            ],
        );
        let gen2 = make_graph(
            &[
                ("web", "packages/web", &["build"]),
                ("docs", "packages/docs", &["build"]),
            ],
            &[("web", "docs")],
            &[
                ("web", "build", "next build"),
                ("docs", "build", "next build"),
            ],
        );
        let gen3 = make_graph(
            &[
                ("docs", "packages/docs", &["test"]),
                ("ui", "packages/ui", &["build"]),
            ],
            &[("docs", "ui")],
            &[("docs", "test", "vitest"), ("ui", "build", "tsc")],
        );

        let scripted = Arc::new(Mutex::new(Ok(gen1)));
        let (builds_tx, mut builds_rx) = mpsc::unbounded_channel();
        let (dropped_tx, dropped_rx) = oneshot::channel();
        let server = DevtoolsServer::new_with_paths(
            repo_root.clone(),
            0,
            ScriptedGraphBuilder::new(scripted.clone(), builds_tx, Some(dropped_tx)),
            ALLOWED_ORIGIN,
            Vec::new(),
        );
        let token = server.auth_token().to_string();
        let (ready_tx, ready_rx) = oneshot::channel();
        let server_task = tokio::spawn(server.run_until_shutdown(Some(ready_tx)));

        let ready = tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("server readiness timeout")
            .expect("server bound address");
        assert!(
            ready.refresh_ready,
            "watcher should report refresh readiness"
        );
        let bound_addr = ready.addr;
        assert!(matches!(builds_rx.recv().await, Some(Ok(()))));

        let valid_handshake = handshake_request(Some(&token), Some(ALLOWED_ORIGIN));
        let (mut client1, head1, mut buf1) = connect_ws(bound_addr, &valid_handshake).await;
        assert!(head1.starts_with("HTTP/1.1 101 Switching Protocols"));
        let ServerMessage::Init { data: init1 } =
            read_server_message(&mut client1, &mut buf1).await
        else {
            panic!("expected Init message on connect");
        };
        assert_eq!(
            package_ids(&init1),
            BTreeSet::from(["__ROOT__", "web", "api"])
        );
        assert_eq!(task_ids(&init1), BTreeSet::from(["web#build", "api#build"]));
        assert!(
            init1
                .package_graph
                .nodes
                .iter()
                .any(|node| node.id == "__ROOT__" && node.is_root && node.name == "(root)")
        );

        let gen1_packages = BTreeSet::from(["__ROOT__", "web", "api"]);
        let gen2_packages = BTreeSet::from(["__ROOT__", "web", "docs"]);
        let gen3_packages = BTreeSet::from(["__ROOT__", "docs", "ui"]);

        *scripted.lock().expect("lock scripted state") = Ok(gen2);
        fs::write(pkg_json.as_std_path(), r#"{"name":"root","version":"2"}"#)
            .expect("trigger first workspace change");
        let update1 =
            read_until_update(&mut client1, &mut buf1, &gen1_packages, &gen2_packages).await;
        assert_eq!(
            task_ids(&update1),
            BTreeSet::from(["web#build", "docs#build"])
        );
        assert_eq!(update1.package_graph.edges.len(), 1);
        assert_eq!(update1.package_graph.edges[0].source, "web");
        assert_eq!(update1.package_graph.edges[0].target, "docs");

        *scripted.lock().expect("lock scripted state") = Err("malformed workspace".to_string());
        fs::write(pkg_json.as_std_path(), r#"{"name":"root","version":"bad"}"#)
            .expect("trigger failing rebuild");
        loop {
            let outcome = tokio::time::timeout(Duration::from_secs(5), builds_rx.recv())
                .await
                .expect("failing rebuild timeout")
                .expect("build channel open");
            if outcome.is_err() {
                break;
            }
        }

        let (mut client2, head2, mut buf2) = connect_ws(bound_addr, &valid_handshake).await;
        assert!(head2.starts_with("HTTP/1.1 101 Switching Protocols"));
        let ServerMessage::Init { data: init2 } =
            read_server_message(&mut client2, &mut buf2).await
        else {
            panic!("expected Init for second client");
        };
        assert_eq!(package_ids(&init2), gen2_packages);

        *scripted.lock().expect("lock scripted state") = Ok(gen3);
        fs::write(pkg_json.as_std_path(), r#"{"name":"root","version":"3"}"#)
            .expect("trigger second workspace change");
        for (client, buf) in [(&mut client1, &mut buf1), (&mut client2, &mut buf2)] {
            let data = read_until_update(client, buf, &gen2_packages, &gen3_packages).await;
            assert_eq!(task_ids(&data), BTreeSet::from(["docs#test", "ui#build"]));
            assert_eq!(data.package_graph.edges.len(), 1);
            assert_eq!(data.package_graph.edges[0].source, "docs");
            assert_eq!(data.package_graph.edges[0].target, "ui");
        }

        server_task.abort();
        let _ = server_task.await;

        read_until_eof(&mut client1).await;
        read_until_eof(&mut client2).await;
        drop(client1);
        drop(client2);

        tokio::time::timeout(Duration::from_secs(2), dropped_rx)
            .await
            .expect("builder drop timeout")
            .expect("rebuild task must exit and release builder on shutdown");

        let rebound = TcpListener::bind(bound_addr)
            .await
            .expect("server port must be released on shutdown");
        drop(rebound);
    }

    #[tokio::test]
    async fn bind_failure_releases_watcher_and_builder() {
        let tempdir = tempfile::tempdir().expect("create temporary repository");
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path())
            .expect("absolute repository root")
            .to_realpath()
            .expect("canonical repository root");
        let occupied = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind occupied listener");
        let port = occupied.local_addr().expect("occupied addr").port();

        let (builds_tx, _) = mpsc::unbounded_channel();
        let (dropped_tx, dropped_rx) = oneshot::channel();
        let server = DevtoolsServer::new_with_paths(
            repo_root,
            port,
            ScriptedGraphBuilder::new(
                Arc::new(Mutex::new(Ok(make_graph(&[], &[], &[])))),
                builds_tx,
                Some(dropped_tx),
            ),
            ALLOWED_ORIGIN,
            Vec::new(),
        );

        let err = server
            .run()
            .await
            .expect_err("binding an occupied port must fail");
        assert!(
            matches!(err, ServerError::Bind { port: failed_port, .. } if failed_port == port),
            "unexpected error: {err:?}"
        );

        tokio::time::timeout(Duration::from_secs(2), dropped_rx)
            .await
            .expect("builder drop timeout after bind failure")
            .expect("watcher and rebuild task must exit after bind failure");
        drop(occupied);
    }

    #[tokio::test]
    async fn refreshes_graph_when_workspace_changes_during_initial_build() {
        let tempdir = tempfile::tempdir().expect("create temporary repository");
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path())
            .expect("absolute repository root")
            .to_realpath()
            .expect("canonical repository root");
        let pkg_json = repo_root.join_component("package.json");
        fs::write(pkg_json.as_std_path(), r#"{"name":"root","version":"1"}"#)
            .expect("write initial package.json");

        let gen1 = make_graph(
            &[("web", "packages/web", &["build"])],
            &[],
            &[("web", "build", "next build")],
        );
        let gen2 = make_graph(
            &[("docs", "packages/docs", &["test"])],
            &[],
            &[("docs", "test", "vitest")],
        );
        let gen1_packages = BTreeSet::from(["__ROOT__", "web"]);
        let gen2_packages = BTreeSet::from(["__ROOT__", "docs"]);

        let scripted = Arc::new(Mutex::new(Ok(gen1)));
        let (builds_tx, _builds_rx) = mpsc::unbounded_channel();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let (dropped_tx, dropped_rx) = oneshot::channel();
        let watcher = DevtoolsWatcher::new_with_paths(repo_root.clone(), Vec::new())
            .expect("create devtools watcher");
        let mut watcher_probe = watcher.subscribe();
        let builder = ScriptedGraphBuilder::new(scripted.clone(), builds_tx, Some(dropped_tx))
            .with_first_build_gate(started_tx, release_rx);
        let server =
            DevtoolsServer::new_with_paths(repo_root, 0, builder, ALLOWED_ORIGIN, Vec::new());
        let token = server.auth_token().to_string();
        let (ready_tx, ready_rx) = oneshot::channel();
        let server_task = tokio::spawn(server.run_with_watcher(watcher, Some(ready_tx)));

        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .expect("initial build start timeout")
            .expect("initial build should start after watcher readiness");

        *scripted.lock().expect("lock scripted state") = Ok(gen2);
        fs::write(pkg_json.as_std_path(), r#"{"name":"root","version":"2"}"#)
            .expect("modify workspace during initial build");
        let observed_event = tokio::time::timeout(Duration::from_secs(5), watcher_probe.recv())
            .await
            .expect("watcher should emit event while initial build is in flight")
            .expect("watcher probe should stay open");
        assert!(matches!(observed_event, WatchEvent::FilesChanged));
        release_tx.send(()).expect("release initial graph build");

        let ready = tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("server readiness timeout")
            .expect("server ready");
        assert!(ready.refresh_ready);

        let valid_handshake = handshake_request(Some(&token), Some(ALLOWED_ORIGIN));
        let (mut client, head, mut buf) = connect_ws(ready.addr, &valid_handshake).await;
        assert!(head.starts_with("HTTP/1.1 101 Switching Protocols"));
        let ServerMessage::Init { data: init } = read_server_message(&mut client, &mut buf).await
        else {
            panic!("expected Init message on connect");
        };
        let observed = if package_ids(&init) == gen2_packages {
            init
        } else {
            assert_eq!(package_ids(&init), gen1_packages);
            read_until_update(&mut client, &mut buf, &gen1_packages, &gen2_packages).await
        };
        assert_eq!(package_ids(&observed), gen2_packages);
        assert_eq!(task_ids(&observed), BTreeSet::from(["docs#test"]));

        server_task.abort();
        let _ = server_task.await;
        read_until_eof(&mut client).await;
        drop(client);

        tokio::time::timeout(Duration::from_secs(2), dropped_rx)
            .await
            .expect("builder drop timeout")
            .expect("builder should be released on shutdown");
    }

    #[tokio::test]
    async fn serves_initial_graph_without_refresh_readiness_when_watcher_subscription_fails() {
        let tempdir = tempfile::tempdir().expect("create temporary repository");
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path())
            .expect("absolute repository root")
            .to_realpath()
            .expect("canonical repository root");
        let repository_ignore = Arc::new(turborepo_repository_watcher::RepositoryIgnore::new(
            repo_root.as_std_path(),
        ));
        let file_watcher = turborepo_filewatch::FileSystemWatcher::new_with_default_cookie_dir(
            &repo_root,
            repository_ignore,
        )
        .expect("create underlying file watcher");
        let closed_source = file_watcher.source();
        drop(file_watcher);

        let watcher =
            DevtoolsWatcher::from_watch_source(repo_root.clone(), closed_source, Vec::new(), None);
        let gen1 = make_graph(
            &[("web", "packages/web", &["build"])],
            &[],
            &[("web", "build", "next build")],
        );
        let (builds_tx, _) = mpsc::unbounded_channel();
        let (dropped_tx, dropped_rx) = oneshot::channel();
        let server = DevtoolsServer::new_with_paths(
            repo_root,
            0,
            ScriptedGraphBuilder::new(Arc::new(Mutex::new(Ok(gen1))), builds_tx, Some(dropped_tx)),
            ALLOWED_ORIGIN,
            Vec::new(),
        );
        let token = server.auth_token().to_string();
        let (ready_tx, ready_rx) = oneshot::channel();
        let server_task = tokio::spawn(server.run_with_watcher(watcher, Some(ready_tx)));

        let ready = tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("server readiness timeout")
            .expect("server ready");
        assert!(
            !ready.refresh_ready,
            "server must not claim refresh readiness when watcher subscription failed"
        );

        tokio::time::timeout(Duration::from_secs(2), dropped_rx)
            .await
            .expect("builder drop timeout")
            .expect("builder should be dropped once fallback mode skips the rebuild loop");

        let valid_handshake = handshake_request(Some(&token), Some(ALLOWED_ORIGIN));
        let (mut client, head, mut buf) = connect_ws(ready.addr, &valid_handshake).await;
        assert!(head.starts_with("HTTP/1.1 101 Switching Protocols"));
        let ServerMessage::Init { data: init } = read_server_message(&mut client, &mut buf).await
        else {
            panic!("expected Init message on connect");
        };
        assert_eq!(package_ids(&init), BTreeSet::from(["__ROOT__", "web"]));
        assert_eq!(task_ids(&init), BTreeSet::from(["web#build"]));

        server_task.abort();
        let _ = server_task.await;
        read_until_eof(&mut client).await;
        drop(client);

        let rebound = TcpListener::bind(ready.addr)
            .await
            .expect("server port must be released on shutdown");
        drop(rebound);
    }
}
