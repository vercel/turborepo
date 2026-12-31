use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use dashmap::DashMap;
use hyper::{Request, Response, StatusCode, body::Incoming, header::HOST, upgrade::Upgraded};
use hyper_util::rt::TokioIo;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::broadcast,
    time::{Instant, timeout_at},
};
use tracing::{debug, error, info, warn};

use crate::{
    ProxyError,
    headers::validated_host_header,
    http::{BoxedBody, HttpClient, handle_forward_result},
    http_router::RouteMatch,
};

pub(crate) const MAX_WEBSOCKET_CONNECTIONS: usize = 1000;
pub(crate) const WEBSOCKET_CLOSE_DELAY: Duration = Duration::from_millis(100);
pub(crate) const WEBSOCKET_SHUTDOWN_CHANNEL_CAPACITY: usize = 1;
const WEBSOCKET_FRAME_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const WEBSOCKET_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_WEBSOCKET_HEADER_SIZE: usize = 14;

#[derive(Clone)]
pub(crate) struct WebSocketHandle {
    pub(crate) shutdown_tx: broadcast::Sender<()>,
}

pub(crate) struct WebSocketContext {
    pub(crate) handles: Arc<DashMap<usize, WebSocketHandle>>,
    pub(crate) id_counter: Arc<AtomicUsize>,
    pub(crate) connection_count: Arc<AtomicUsize>,
}

pub(crate) async fn handle_websocket_request(
    req: Request<Incoming>,
    route_match: RouteMatch,
    path: String,
    remote_addr: SocketAddr,
    req_upgrade: hyper::upgrade::OnUpgrade,
    ws_ctx: WebSocketContext,
    http_client: HttpClient,
) -> Result<Response<BoxedBody>, ProxyError> {
    let result = forward_websocket(
        req,
        route_match.app_name.clone(),
        route_match.port,
        remote_addr,
        req_upgrade,
        ws_ctx,
        http_client.clone(),
    )
    .await;

    handle_forward_result(
        result,
        path,
        route_match,
        remote_addr,
        http_client,
        "WebSocket",
    )
    .await
}

async fn forward_websocket(
    mut req: Request<Incoming>,
    app_name: Arc<str>,
    port: u16,
    remote_addr: SocketAddr,
    client_upgrade: hyper::upgrade::OnUpgrade,
    ws_ctx: WebSocketContext,
    http_client: HttpClient,
) -> Result<Response<Incoming>, Box<dyn std::error::Error + Send + Sync>> {
    prepare_websocket_request(&mut req, port, remote_addr)?;

    let mut response = http_client.request(req).await?;

    debug!(
        "WebSocket upgrade response from {}: {}",
        app_name,
        response.status()
    );

    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        let server_upgrade = hyper::upgrade::on(&mut response);
        spawn_websocket_proxy(
            app_name,
            remote_addr,
            client_upgrade,
            server_upgrade,
            ws_ctx.handles,
            ws_ctx.id_counter,
            ws_ctx.connection_count,
        )?;
    }

    Ok(response)
}

fn prepare_websocket_request<T>(
    req: &mut Request<T>,
    port: u16,
    remote_addr: SocketAddr,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let target_uri = format!(
        "http://localhost:{}{}",
        port,
        req.uri()
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or("/")
    );

    let original_host = validated_host_header(req)?.to_string();

    let headers = req.headers_mut();
    headers.insert(HOST, format!("localhost:{port}").parse()?);
    headers.insert("X-Forwarded-For", remote_addr.ip().to_string().parse()?);
    headers.insert("X-Forwarded-Proto", "http".parse()?);
    headers.insert("X-Forwarded-Host", original_host.parse()?);

    *req.uri_mut() = target_uri.parse()?;

    Ok(())
}

fn spawn_websocket_proxy(
    app_name: Arc<str>,
    remote_addr: SocketAddr,
    client_upgrade: hyper::upgrade::OnUpgrade,
    server_upgrade: hyper::upgrade::OnUpgrade,
    ws_handles: Arc<DashMap<usize, WebSocketHandle>>,
    ws_id_counter: Arc<AtomicUsize>,
    connection_count: Arc<AtomicUsize>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut current_count = connection_count.load(Ordering::SeqCst);
    loop {
        if current_count >= MAX_WEBSOCKET_CONNECTIONS {
            warn!(
                "WebSocket connection limit reached ({} connections), rejecting new connection \
                 from {}",
                MAX_WEBSOCKET_CONNECTIONS, remote_addr
            );
            return Err("WebSocket connection limit reached".into());
        }

        match connection_count.compare_exchange(
            current_count,
            current_count + 1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => break,
            Err(actual_count) => {
                current_count = actual_count;
            }
        }
    }

    let (ws_shutdown_tx, _) = broadcast::channel(WEBSOCKET_SHUTDOWN_CHANNEL_CAPACITY);
    let ws_id = ws_id_counter.fetch_add(1, Ordering::SeqCst);
    ws_handles.insert(
        ws_id,
        WebSocketHandle {
            shutdown_tx: ws_shutdown_tx.clone(),
        },
    );

    tokio::spawn(async move {
        handle_websocket_upgrades(
            client_upgrade,
            server_upgrade,
            app_name,
            ws_shutdown_tx,
            ws_handles,
            ws_id,
            connection_count,
        )
        .await;
    });

    Ok(())
}

async fn handle_websocket_upgrades(
    client_upgrade: hyper::upgrade::OnUpgrade,
    server_upgrade: hyper::upgrade::OnUpgrade,
    app_name: Arc<str>,
    ws_shutdown_tx: broadcast::Sender<()>,
    ws_handles: Arc<DashMap<usize, WebSocketHandle>>,
    ws_id: usize,
    connection_count: Arc<AtomicUsize>,
) {
    let client_result = client_upgrade.await;
    let server_result = server_upgrade.await;

    match (client_result, server_result) {
        (Ok(client_upgraded), Ok(server_upgraded)) => {
            debug!("Both WebSocket upgrades successful for {}", app_name);
            if let Err(e) = proxy_websocket_connection(
                client_upgraded,
                server_upgraded,
                app_name,
                ws_shutdown_tx,
                ws_handles.clone(),
                ws_id,
                connection_count.clone(),
            )
            .await
            {
                error!("WebSocket proxy error: {}", e);
            }
        }
        (Err(e), _) => {
            error!("Failed to upgrade client WebSocket connection: {}", e);
            ws_handles.remove(&ws_id);
            connection_count.fetch_sub(1, Ordering::SeqCst);
        }
        (_, Err(e)) => {
            error!("Failed to upgrade server WebSocket connection: {}", e);
            ws_handles.remove(&ws_id);
            connection_count.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

#[derive(Default)]
struct FrameTracker {
    header: [u8; MAX_WEBSOCKET_HEADER_SIZE],
    header_len: usize,
    header_needed: usize,
    payload_remaining: u64,
    raw: bool,
}

impl FrameTracker {
    fn is_boundary(&self) -> bool {
        self.raw || (self.header_len == 0 && self.payload_remaining == 0)
    }

    fn advance(&mut self, bytes: &[u8]) {
        self.advance_until(bytes, false);
    }

    /// Advances through `bytes` but stops at the first frame boundary.
    /// Returns how many leading bytes belong to the current frame.
    fn advance_to_boundary(&mut self, bytes: &[u8]) -> usize {
        self.advance_until(bytes, true)
    }

    fn advance_until(&mut self, mut bytes: &[u8], stop_at_boundary: bool) -> usize {
        let total = bytes.len();
        if self.raw {
            return total;
        }
        while !bytes.is_empty() {
            if stop_at_boundary && self.is_boundary() {
                break;
            }
            if self.payload_remaining > 0 {
                let take = usize::try_from(self.payload_remaining.min(bytes.len() as u64))
                    .unwrap_or(bytes.len());
                self.payload_remaining -= take as u64;
                bytes = &bytes[take..];
                continue;
            }
            self.header[self.header_len] = bytes[0];
            self.header_len += 1;
            bytes = &bytes[1..];
            if self.header_len == 2 {
                let first = self.header[0];
                let second = self.header[1];
                let opcode = first & 0x0f;
                let valid_opcode = matches!(opcode, 0x0 | 0x1 | 0x2 | 0x8 | 0x9 | 0xa);
                // RSV bits do not change framing; negotiated extensions such
                // as permessage-deflate use RSV1 on ordinary data frames and
                // their payloads still have to be drained to a frame boundary.
                // RSV2/RSV3 remain opaque so non-WebSocket bytes stay raw.
                if first & 0x30 != 0 || !valid_opcode {
                    // Non-WebSocket bytes (or an opaque stream): preserve the
                    // previous byte relay behavior and treat every position as
                    // a safe place to append a shutdown close frame.
                    self.raw = true;
                    self.header_len = 0;
                    self.header_needed = 0;
                    return total;
                }
                let length_code = second & 0x7f;
                let mut needed = 2;
                if length_code == 126 {
                    needed += 2;
                } else if length_code == 127 {
                    needed += 8;
                }
                if second & 0x80 != 0 {
                    needed += 4;
                }
                self.header_needed = needed;
            }
            if self.header_needed > 0 && self.header_len == self.header_needed {
                let length_code = self.header[1] & 0x7f;
                let payload_len = match length_code {
                    0..=125 => u64::from(length_code),
                    126 => u64::from(u16::from_be_bytes([self.header[2], self.header[3]])),
                    _ => {
                        let mut length = [0u8; 8];
                        length.copy_from_slice(&self.header[2..10]);
                        u64::from_be_bytes(length)
                    }
                };
                self.header_len = 0;
                self.header_needed = 0;
                self.payload_remaining = payload_len;
            }
        }
        total - bytes.len()
    }
}

async fn send_close_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    masked: bool,
) -> std::io::Result<()> {
    let close_payload = [0x03u8, 0xe8];
    if masked {
        let mask: [u8; 4] = rand::random();
        writer
            .write_all(&[
                0x88,
                0x82,
                mask[0],
                mask[1],
                mask[2],
                mask[3],
                close_payload[0] ^ mask[0],
                close_payload[1] ^ mask[1],
            ])
            .await?;
    } else {
        writer
            .write_all(&[0x88, 0x02, close_payload[0], close_payload[1]])
            .await?;
    }
    writer.flush().await
}

async fn relay_direction<R, W>(
    mut reader: R,
    mut writer: W,
    mut shutdown_rx: broadcast::Receiver<()>,
    masked_close: bool,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut tracker = FrameTracker::default();
    let mut chunk = [0u8; 8192];
    let mut shutting_down = false;
    let mut drain_deadline = None;
    let mut write_failed = false;

    loop {
        if shutting_down && tracker.is_boundary() {
            break;
        }
        let read = if shutting_down {
            let deadline = *drain_deadline
                .get_or_insert_with(|| Instant::now() + WEBSOCKET_FRAME_DRAIN_TIMEOUT);
            match timeout_at(deadline, reader.read(&mut chunk)).await {
                Ok(result) => result,
                Err(_) => break,
            }
        } else {
            tokio::select! {
                _ = shutdown_rx.recv() => {
                    shutting_down = true;
                    continue;
                }
                result = reader.read(&mut chunk) => result,
            }
        };
        match read {
            Ok(0) => break,
            Ok(read) => {
                let to_write = if shutting_down {
                    tracker.advance_to_boundary(&chunk[..read])
                } else {
                    read
                };
                if to_write > 0 && writer.write_all(&chunk[..to_write]).await.is_err() {
                    write_failed = true;
                    break;
                }
                if shutting_down {
                    if tracker.is_boundary() {
                        break;
                    }
                } else {
                    tracker.advance(&chunk[..read]);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }

    if shutting_down
        && !write_failed
        && tracker.is_boundary()
        && send_close_frame(&mut writer, masked_close).await.is_ok()
    {
        tokio::time::sleep(WEBSOCKET_CLOSE_DELAY).await;
    }
    let _ = writer.shutdown().await;
}

async fn proxy_websocket_connection(
    client_upgraded: Upgraded,
    server_upgraded: Upgraded,
    app_name: Arc<str>,
    ws_shutdown_tx: broadcast::Sender<()>,
    ws_handles: Arc<DashMap<usize, WebSocketHandle>>,
    ws_id: usize,
    connection_count: Arc<AtomicUsize>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    debug!("WebSocket bidirectional proxy established for {}", app_name);

    let (client_read, client_write) = tokio::io::split(TokioIo::new(client_upgraded));
    let (server_read, server_write) = tokio::io::split(TokioIo::new(server_upgraded));
    let mut shutdown_rx = ws_shutdown_tx.subscribe();
    let client_shutdown_rx = ws_shutdown_tx.subscribe();
    let server_shutdown_rx = ws_shutdown_tx.subscribe();

    let mut client_task = tokio::spawn(relay_direction(
        client_read,
        server_write,
        client_shutdown_rx,
        true,
    ));
    let mut server_task = tokio::spawn(relay_direction(
        server_read,
        client_write,
        server_shutdown_rx,
        false,
    ));

    let shutdown = tokio::select! {
        _ = shutdown_rx.recv() => true,
        result = &mut client_task => {
            if let Err(error) = result {
                error!("Error forwarding client -> server: {}", error);
            } else {
                debug!("Client stream ended");
            }
            false
        }
        result = &mut server_task => {
            if let Err(error) = result {
                error!("Error forwarding server -> client: {}", error);
            } else {
                debug!("Server stream ended");
            }
            false
        }
    };

    if shutdown {
        info!(
            "Received shutdown signal for websocket connection to {}",
            app_name
        );
        debug!("Sending close frames to client and server for {}", app_name);
        let _ = tokio::time::timeout(WEBSOCKET_SHUTDOWN_TIMEOUT, async {
            let _ = tokio::join!(&mut client_task, &mut server_task);
        })
        .await;
        info!("Websocket connection to {} closed gracefully", app_name);
    }

    client_task.abort();
    server_task.abort();
    cleanup_websocket_connection(&ws_handles, ws_id, &app_name, connection_count);

    Ok(())
}

fn cleanup_websocket_connection(
    ws_handles: &Arc<DashMap<usize, WebSocketHandle>>,
    ws_id: usize,
    app_name: &str,
    connection_count: Arc<AtomicUsize>,
) {
    ws_handles.remove(&ws_id);
    connection_count.fetch_sub(1, Ordering::SeqCst);
    debug!(
        "WebSocket connection closed for {} (id: {})",
        app_name, ws_id
    );
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use hyper::header::HOST;
    use tokio::sync::broadcast;

    use super::*;

    #[test]
    fn test_websocket_handle_creation() {
        let (tx, _rx) = broadcast::channel(1);
        let _handle = WebSocketHandle { shutdown_tx: tx };
    }

    #[test]
    fn test_websocket_handle_clone() {
        let (tx, _rx) = broadcast::channel(1);
        let handle = WebSocketHandle { shutdown_tx: tx };

        let _cloned = handle.clone();
    }

    #[tokio::test]
    async fn test_websocket_counter_increment() {
        let counter = Arc::new(AtomicUsize::new(0));

        let id1 = counter.fetch_add(1, Ordering::SeqCst);
        let id2 = counter.fetch_add(1, Ordering::SeqCst);
        let id3 = counter.fetch_add(1, Ordering::SeqCst);

        assert_eq!(id1, 0);
        assert_eq!(id2, 1);
        assert_eq!(id3, 2);
    }

    #[tokio::test]
    async fn test_websocket_handles_management() {
        let ws_handles: Arc<DashMap<usize, WebSocketHandle>> = Arc::new(DashMap::new());
        let (tx, _rx) = broadcast::channel(1);

        ws_handles.insert(
            1,
            WebSocketHandle {
                shutdown_tx: tx.clone(),
            },
        );
        ws_handles.insert(
            2,
            WebSocketHandle {
                shutdown_tx: tx.clone(),
            },
        );

        assert_eq!(ws_handles.len(), 2);

        ws_handles.remove(&1);

        assert_eq!(ws_handles.len(), 1);
        assert!(ws_handles.contains_key(&2));
    }

    #[tokio::test]
    async fn test_max_websocket_connections() {
        assert_eq!(MAX_WEBSOCKET_CONNECTIONS, 1000);

        let ws_handles: Arc<DashMap<usize, WebSocketHandle>> = Arc::new(DashMap::new());
        let (tx, _rx) = broadcast::channel(1);

        for i in 0..MAX_WEBSOCKET_CONNECTIONS {
            ws_handles.insert(
                i,
                WebSocketHandle {
                    shutdown_tx: tx.clone(),
                },
            );
        }

        assert_eq!(ws_handles.len(), MAX_WEBSOCKET_CONNECTIONS);
    }

    #[tokio::test]
    async fn test_websocket_handle_shutdown_signal() {
        let (tx, mut rx) = broadcast::channel(1);
        let _handle = WebSocketHandle {
            shutdown_tx: tx.clone(),
        };

        tokio::spawn(async move {
            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            let _ = tx.send(());
        });

        let result = tokio::time::timeout(WEBSOCKET_CLOSE_DELAY, rx.recv()).await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_ws_id_counter_concurrent_access() {
        let counter = Arc::new(AtomicUsize::new(0));
        let mut handles = vec![];

        for _ in 0..10 {
            let counter_clone = counter.clone();
            let handle = tokio::spawn(async move { counter_clone.fetch_add(1, Ordering::SeqCst) });
            handles.push(handle);
        }

        let mut ids = vec![];
        for handle in handles {
            ids.push(handle.await.unwrap());
        }

        ids.sort();
        assert_eq!(ids.len(), 10);
        assert_eq!(*ids.first().unwrap(), 0);
        assert_eq!(*ids.last().unwrap(), 9);
    }

    #[test]
    fn test_prepare_websocket_request_uses_validated_host_header() {
        let remote_addr = "127.0.0.1:12345".parse().unwrap();
        let mut req = Request::builder()
            .uri("/ws?token=1")
            .header(HOST, "localhost:3024")
            .body(())
            .unwrap();

        prepare_websocket_request(&mut req, 3000, remote_addr).unwrap();

        assert_eq!(req.uri().to_string(), "http://localhost:3000/ws?token=1");
        assert_eq!(
            req.headers().get(HOST).and_then(|host| host.to_str().ok()),
            Some("localhost:3000")
        );
        assert_eq!(
            req.headers()
                .get("X-Forwarded-Host")
                .and_then(|host| host.to_str().ok()),
            Some("localhost:3024")
        );
    }

    #[test]
    fn test_prepare_websocket_request_rejects_invalid_host_header() {
        let remote_addr = "127.0.0.1:12345".parse().unwrap();
        let mut req = Request::builder()
            .uri("http://localhost:3024/ws")
            .header(HOST, "example.com:3024")
            .body(())
            .unwrap();

        let err = prepare_websocket_request(&mut req, 3000, remote_addr).unwrap_err();

        assert!(err.to_string().contains("Invalid host header"));
    }

    #[test]
    fn test_prepare_websocket_request_requires_host_header() {
        let remote_addr = "127.0.0.1:12345".parse().unwrap();
        let mut req = Request::builder()
            .uri("http://localhost:3024/ws")
            .body(())
            .unwrap();

        let err = prepare_websocket_request(&mut req, 3000, remote_addr).unwrap_err();

        assert!(err.to_string().contains("Missing Host header"));
    }

    async fn assert_shutdown_waits_for_unfinished_frame(first_byte: u8) {
        let (mut source_writer, source_reader) = tokio::io::duplex(64);
        let (dest_writer, mut dest_reader) = tokio::io::duplex(64);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
        let relay = tokio::spawn(relay_direction(
            source_reader,
            dest_writer,
            shutdown_rx,
            false,
        ));

        // An eight-byte payload sent as two TCP-like writes.
        source_writer.write_all(&[first_byte, 0x08]).await.unwrap();
        source_writer.write_all(b"abcd").await.unwrap();
        source_writer.flush().await.unwrap();
        let mut forwarded = [0u8; 6];
        dest_reader.read_exact(&mut forwarded).await.unwrap();
        assert_eq!(&forwarded[..2], &[first_byte, 0x08]);
        assert_eq!(&forwarded[2..], b"abcd");

        let _ = shutdown_tx.send(());
        tokio::time::sleep(Duration::from_millis(20)).await;
        source_writer.write_all(b"efgh").await.unwrap();
        source_writer.flush().await.unwrap();

        let mut rest = Vec::new();
        let mut buffer = [0u8; 64];
        loop {
            match tokio::time::timeout(Duration::from_secs(2), dest_reader.read(&mut buffer))
                .await
                .expect("timed out waiting for forwarded frame and close")
            {
                Ok(0) => break,
                Ok(read) => rest.extend_from_slice(&buffer[..read]),
                Err(error) => panic!("read forwarded bytes: {error}"),
            }
        }
        assert_eq!(rest, b"efgh\x88\x02\x03\xe8");
        tokio::time::timeout(Duration::from_secs(2), relay)
            .await
            .expect("relay finishes")
            .expect("relay task join");
    }

    #[tokio::test]
    async fn shutdown_close_frame_waits_for_unfinished_frame() {
        assert_shutdown_waits_for_unfinished_frame(0x81).await;
    }

    #[tokio::test]
    async fn shutdown_close_frame_waits_for_unfinished_compressed_frame() {
        assert_shutdown_waits_for_unfinished_frame(0xC1).await;
    }

    #[tokio::test]
    async fn shutdown_close_frame_waits_for_unfinished_control_frame() {
        assert_shutdown_waits_for_unfinished_frame(0x89).await;
    }

    #[tokio::test]
    async fn shutdown_close_frame_waits_for_unfinished_header() {
        let (mut source_writer, source_reader) = tokio::io::duplex(64);
        let (dest_writer, mut dest_reader) = tokio::io::duplex(64);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
        let relay = tokio::spawn(relay_direction(
            source_reader,
            dest_writer,
            shutdown_rx,
            false,
        ));

        source_writer.write_all(&[0xC1]).await.unwrap();
        source_writer.flush().await.unwrap();
        let mut first = [0u8; 1];
        dest_reader.read_exact(&mut first).await.unwrap();
        assert_eq!(first, [0xC1]);

        let _ = shutdown_tx.send(());
        tokio::time::sleep(Duration::from_millis(20)).await;
        source_writer.write_all(&[0x02, b'h', b'i']).await.unwrap();
        source_writer.flush().await.unwrap();

        let mut rest = Vec::new();
        let mut buffer = [0u8; 64];
        loop {
            match tokio::time::timeout(Duration::from_secs(2), dest_reader.read(&mut buffer))
                .await
                .expect("timed out waiting for forwarded frame and close")
            {
                Ok(0) => break,
                Ok(read) => rest.extend_from_slice(&buffer[..read]),
                Err(error) => panic!("read forwarded bytes: {error}"),
            }
        }
        assert_eq!(rest, b"\x02hi\x88\x02\x03\xe8");
        tokio::time::timeout(Duration::from_secs(2), relay)
            .await
            .expect("relay finishes")
            .expect("relay task join");
    }

    #[tokio::test]
    async fn shutdown_close_frame_sent_when_idle() {
        let (_source_writer, source_reader) = tokio::io::duplex(64);
        let (dest_writer, mut dest_reader) = tokio::io::duplex(64);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
        let relay = tokio::spawn(relay_direction(
            source_reader,
            dest_writer,
            shutdown_rx,
            false,
        ));

        let _ = shutdown_tx.send(());
        let mut close = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(2), dest_reader.read_exact(&mut close))
            .await
            .expect("timed out waiting for close")
            .unwrap();
        assert_eq!(close, [0x88, 0x02, 0x03, 0xe8]);
        tokio::time::timeout(Duration::from_secs(2), relay)
            .await
            .expect("relay finishes")
            .expect("relay task join");
    }

    #[tokio::test]
    async fn shutdown_does_not_append_close_inside_unfinished_frame() {
        let (mut source_writer, source_reader) = tokio::io::duplex(64);
        let (dest_writer, mut dest_reader) = tokio::io::duplex(64);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
        let relay = tokio::spawn(relay_direction(
            source_reader,
            dest_writer,
            shutdown_rx,
            false,
        ));

        source_writer
            .write_all(&[0xC1, 0x08, b'a', b'b'])
            .await
            .unwrap();
        source_writer.flush().await.unwrap();
        let mut forwarded = [0u8; 4];
        dest_reader.read_exact(&mut forwarded).await.unwrap();
        assert_eq!(forwarded, [0xC1, 0x08, b'a', b'b']);

        let _ = shutdown_tx.send(());
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), dest_reader.read_to_end(&mut rest))
            .await
            .expect("bounded drain")
            .unwrap();
        assert!(
            rest.is_empty(),
            "close frame injected into unfinished frame: {rest:?}"
        );
        tokio::time::timeout(Duration::from_secs(2), relay)
            .await
            .expect("relay finishes")
            .expect("relay task join");
    }

    #[tokio::test]
    async fn shutdown_drain_stops_at_next_frame_boundary() {
        let (mut source_writer, source_reader) = tokio::io::duplex(64);
        let (dest_writer, mut dest_reader) = tokio::io::duplex(64);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
        let relay = tokio::spawn(relay_direction(
            source_reader,
            dest_writer,
            shutdown_rx,
            false,
        ));

        source_writer
            .write_all(&[0xC1, 0x08, b'a', b'b', b'c', b'd'])
            .await
            .unwrap();
        source_writer.flush().await.unwrap();
        let mut forwarded = [0u8; 6];
        dest_reader.read_exact(&mut forwarded).await.unwrap();
        assert_eq!(&forwarded[2..], b"abcd");

        let _ = shutdown_tx.send(());
        tokio::time::sleep(Duration::from_millis(20)).await;
        source_writer
            .write_all(b"efgh\x81\x02xy\x81\x02zz")
            .await
            .unwrap();
        source_writer.flush().await.unwrap();

        let mut rest = Vec::new();
        let mut buffer = [0u8; 64];
        loop {
            match tokio::time::timeout(Duration::from_secs(2), dest_reader.read(&mut buffer))
                .await
                .expect("timed out waiting for forwarded frame and close")
            {
                Ok(0) => break,
                Ok(read) => rest.extend_from_slice(&buffer[..read]),
                Err(error) => panic!("read forwarded bytes: {error}"),
            }
        }
        assert_eq!(rest, b"efgh\x88\x02\x03\xe8");
        tokio::time::timeout(Duration::from_secs(2), relay)
            .await
            .expect("relay finishes")
            .expect("relay task join");
    }
}
