use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use dashmap::DashMap;
use hyper::{Request, Response, StatusCode, body::Incoming, upgrade::Upgraded};
use hyper_util::rt::TokioIo;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::broadcast,
    time::{Instant, timeout_at},
};
use tracing::{debug, error, info, warn};

use crate::{
    ProxyError,
    headers::prepare_forwarded_request,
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
    prepare_forwarded_request(&mut req, port, remote_addr)?;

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

    use proptest::prelude::*;
    use tokio::sync::broadcast;

    use super::*;

    #[derive(Debug, Clone)]
    struct SyntheticFrame {
        first_byte: u8,
        masked: bool,
        length_encoding: u8,
        payload_len: usize,
    }

    impl SyntheticFrame {
        fn encode(&self) -> Vec<u8> {
            let mut out = Vec::new();
            out.push(self.first_byte);
            let mask_bit = if self.masked { 0x80 } else { 0x00 };
            match self.length_encoding {
                126 => {
                    out.push(mask_bit | 126);
                    out.extend_from_slice(&(self.payload_len as u16).to_be_bytes());
                }
                127 => {
                    out.push(mask_bit | 127);
                    out.extend_from_slice(&(self.payload_len as u64).to_be_bytes());
                }
                _ => {
                    out.push(mask_bit | (self.payload_len as u8));
                }
            }
            if self.masked {
                out.extend_from_slice(&[0x12, 0x34, 0x56, 0x78]);
            }
            out.extend(std::iter::repeat_n(0x5a, self.payload_len));
            out
        }
    }

    fn arb_synthetic_frame() -> impl Strategy<Value = SyntheticFrame> {
        let valid_opcodes = [0x0u8, 0x1, 0x2, 0x8, 0x9, 0xa];
        let first_byte = (
            any::<bool>(),
            any::<bool>(),
            proptest::sample::select(valid_opcodes.to_vec()),
        )
            .prop_map(|(fin, rsv1, opcode)| {
                (if fin { 0x80 } else { 0x00 }) | (if rsv1 { 0x40 } else { 0x00 }) | opcode
            });

        let length_spec = prop_oneof![
            5 => (0usize..=125).prop_map(|len| (0u8, len)),
            2 => (0usize..=260).prop_map(|len| (126u8, len)),
            1 => (0usize..=260).prop_map(|len| (127u8, len)),
        ];

        (first_byte, any::<bool>(), length_spec).prop_map(
            |(first_byte, masked, (length_encoding, payload_len))| SyntheticFrame {
                first_byte,
                masked,
                length_encoding,
                payload_len,
            },
        )
    }

    #[tokio::test]
    async fn test_websocket_connection_limit_and_upgrade_failure_cleanup() {
        let ws_handles: Arc<DashMap<usize, WebSocketHandle>> = Arc::new(DashMap::new());
        let ws_id_counter = Arc::new(AtomicUsize::new(0));
        let connection_count = Arc::new(AtomicUsize::new(MAX_WEBSOCKET_CONNECTIONS));
        let remote_addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        let mut req_a = Request::new(());
        let mut req_b = Request::new(());
        let err = spawn_websocket_proxy(
            Arc::from("web"),
            remote_addr,
            hyper::upgrade::on(&mut req_a),
            hyper::upgrade::on(&mut req_b),
            ws_handles.clone(),
            ws_id_counter.clone(),
            connection_count.clone(),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("WebSocket connection limit reached")
        );
        assert_eq!(
            connection_count.load(Ordering::SeqCst),
            MAX_WEBSOCKET_CONNECTIONS
        );
        assert!(ws_handles.is_empty());

        // One slot free: spawn reserves the slot, then upgrade failure cleans up both
        // handle and count.
        connection_count.store(MAX_WEBSOCKET_CONNECTIONS - 1, Ordering::SeqCst);
        let mut req_c = Request::new(());
        let mut req_d = Request::new(());
        spawn_websocket_proxy(
            Arc::from("web"),
            remote_addr,
            hyper::upgrade::on(&mut req_c),
            hyper::upgrade::on(&mut req_d),
            ws_handles.clone(),
            ws_id_counter.clone(),
            connection_count.clone(),
        )
        .expect("slot below limit should be accepted");

        // Wait briefly for the spawned upgrade-failure cleanup task to run.
        tokio::time::timeout(Duration::from_secs(2), async {
            while connection_count.load(Ordering::SeqCst) != MAX_WEBSOCKET_CONNECTIONS - 1
                || !ws_handles.is_empty()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("failed upgrade should release connection slot and handle");

        // Direct cleanup helper decrements count and removes the registered id.
        let (tx, _rx) = broadcast::channel(1);
        ws_handles.insert(7, WebSocketHandle { shutdown_tx: tx });
        connection_count.store(3, Ordering::SeqCst);
        cleanup_websocket_connection(&ws_handles, 7, "web", connection_count.clone());
        assert!(!ws_handles.contains_key(&7));
        assert_eq!(connection_count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn test_frame_tracker_header_encodings_and_raw_fallback() {
        // 0-byte unmasked & masked control frames return to boundary immediately after
        // header.
        for frame in [vec![0x89, 0x00], vec![0x88, 0x80, 0x01, 0x02, 0x03, 0x04]] {
            let mut tracker = FrameTracker::default();
            for (idx, &byte) in frame.iter().enumerate() {
                tracker.advance(&[byte]);
                let is_end = idx + 1 == frame.len();
                assert_eq!(
                    tracker.is_boundary(),
                    is_end,
                    "frame={frame:?} offset={idx}"
                );
            }
        }

        // 14-byte masked 64-bit length header split one byte at a time.
        let frame14 = SyntheticFrame {
            first_byte: 0xC2, // FIN + RSV1 + Binary
            masked: true,
            length_encoding: 127,
            payload_len: 5,
        }
        .encode();
        assert_eq!(frame14.len(), 14 + 5);
        let mut tracker = FrameTracker::default();
        for (idx, &byte) in frame14.iter().enumerate() {
            tracker.advance(&[byte]);
            assert_eq!(tracker.is_boundary(), idx + 1 == frame14.len());
        }

        // Invalid opcodes and RSV2/RSV3 transition permanently to raw mode.
        let mut raw_triggers = Vec::new();
        for opcode in [0x3u8, 0x4, 0x5, 0x6, 0x7, 0xb, 0xc, 0xd, 0xe, 0xf] {
            raw_triggers.push(0x80 | opcode);
        }
        raw_triggers.push(0x81 | 0x20); // RSV2
        raw_triggers.push(0x81 | 0x10); // RSV3
        raw_triggers.push(0x81 | 0x30); // RSV2 + RSV3

        for first in raw_triggers {
            let mut tracker = FrameTracker::default();
            tracker.advance(&[first]);
            assert!(!tracker.is_boundary(), "1 byte cannot determine raw mode");
            let consumed = tracker.advance_to_boundary(&[0x05, b'h', b'e', b'l', b'l', b'o']);
            assert_eq!(consumed, 6, "first={first:#04x}");
            assert!(tracker.is_boundary(), "first={first:#04x}");
            assert_eq!(tracker.advance_to_boundary(b"more-raw"), 8);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn proptest_frame_tracker_boundary_and_drain_transitions(
            frames in prop::collection::vec(arb_synthetic_frame(), 1..=5),
            chunk_sizes in prop::collection::vec(1usize..=19, 1..=32),
            cut_seed in any::<usize>(),
        ) {
            let mut stream = Vec::new();
            let mut boundaries = Vec::with_capacity(frames.len());
            for frame in &frames {
                stream.extend_from_slice(&frame.encode());
                boundaries.push(stream.len());
            }

            // 1. Streaming via advance() across arbitrary chunk splits tracks exact boundaries.
            let mut tracker = FrameTracker::default();
            prop_assert!(tracker.is_boundary());
            let mut pos = 0;
            let mut chunk_iter = chunk_sizes.iter().copied().cycle();
            while pos < stream.len() {
                let step = chunk_iter.next().unwrap().min(stream.len() - pos);
                tracker.advance(&stream[pos..pos + step]);
                pos += step;
                let expected_boundary = boundaries.contains(&pos);
                prop_assert_eq!(tracker.is_boundary(), expected_boundary);
            }

            // 2. Cutting at any interior byte of frame k and draining via advance_to_boundary()
            // writes exactly through boundaries[k] and never leaks frame k+1.
            let cut = cut_seed % stream.len();
            let mut drain_tracker = FrameTracker::default();
            drain_tracker.advance(&stream[..cut]);
            if boundaries.contains(&cut) || cut == 0 {
                prop_assert!(drain_tracker.is_boundary());
                prop_assert_eq!(drain_tracker.advance_to_boundary(&stream[cut..]), 0);
            } else {
                prop_assert!(!drain_tracker.is_boundary());
                let frame_end = *boundaries.iter().find(|&&b| b > cut).unwrap();
                let mut written = 0usize;
                let mut cursor = cut;
                let mut drain_chunks = chunk_sizes.iter().copied().cycle();
                while !drain_tracker.is_boundary() {
                    let step = drain_chunks.next().unwrap().min(stream.len() - cursor);
                    let take = drain_tracker.advance_to_boundary(&stream[cursor..cursor + step]);
                    written += take;
                    cursor += step;
                }
                prop_assert_eq!(cut + written, frame_end);
                prop_assert!(drain_tracker.is_boundary());
            }
        }
    }

    async fn read_to_eof_with_timeout(reader: &mut tokio::io::DuplexStream) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buffer = [0u8; 64];
        loop {
            match tokio::time::timeout(Duration::from_secs(2), reader.read(&mut buffer))
                .await
                .expect("timed out reading relayed bytes")
            {
                Ok(0) => return out,
                Ok(read) => out.extend_from_slice(&buffer[..read]),
                Err(error) => panic!("read forwarded bytes: {error}"),
            }
        }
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

        let rest = read_to_eof_with_timeout(&mut dest_reader).await;
        assert_eq!(rest, b"efgh\x88\x02\x03\xe8");
        tokio::time::timeout(Duration::from_secs(2), relay)
            .await
            .expect("relay finishes")
            .expect("relay task join");
    }

    #[tokio::test]
    async fn test_relay_direction_shutdown_close_transitions() {
        let idle_unmasked = async {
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
            let close = read_to_eof_with_timeout(&mut dest_reader).await;
            assert_eq!(close, [0x88, 0x02, 0x03, 0xe8]);
            relay.await.expect("relay task join");
        };

        let idle_masked = async {
            let (_source_writer, source_reader) = tokio::io::duplex(64);
            let (dest_writer, mut dest_reader) = tokio::io::duplex(64);
            let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
            let relay = tokio::spawn(relay_direction(
                source_reader,
                dest_writer,
                shutdown_rx,
                true,
            ));

            let _ = shutdown_tx.send(());
            let close = read_to_eof_with_timeout(&mut dest_reader).await;
            assert_eq!(close.len(), 8);
            assert_eq!(&close[..2], &[0x88, 0x82]);
            assert_eq!(close[6], 0x03 ^ close[2]);
            assert_eq!(close[7], 0xe8 ^ close[3]);
            relay.await.expect("relay task join");
        };

        let unfinished_header = async {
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

            let rest = read_to_eof_with_timeout(&mut dest_reader).await;
            assert_eq!(rest, b"\x02hi\x88\x02\x03\xe8");
            relay.await.expect("relay task join");
        };

        let drain_stops_at_boundary = async {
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

            let rest = read_to_eof_with_timeout(&mut dest_reader).await;
            assert_eq!(rest, b"efgh\x88\x02\x03\xe8");
            relay.await.expect("relay task join");
        };

        let raw_fallback = async {
            let (mut source_writer, source_reader) = tokio::io::duplex(64);
            let (dest_writer, mut dest_reader) = tokio::io::duplex(64);
            let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
            let relay = tokio::spawn(relay_direction(
                source_reader,
                dest_writer,
                shutdown_rx,
                false,
            ));

            source_writer.write_all(b"opaque").await.unwrap();
            source_writer.flush().await.unwrap();
            let mut forwarded = [0u8; 6];
            dest_reader.read_exact(&mut forwarded).await.unwrap();
            assert_eq!(&forwarded, b"opaque");

            let _ = shutdown_tx.send(());
            let rest = read_to_eof_with_timeout(&mut dest_reader).await;
            assert_eq!(rest, b"\x88\x02\x03\xe8");
            relay.await.expect("relay task join");
        };

        let peer_eof_without_shutdown = async {
            let (mut source_writer, source_reader) = tokio::io::duplex(64);
            let (dest_writer, mut dest_reader) = tokio::io::duplex(64);
            let (_shutdown_tx, shutdown_rx) = broadcast::channel(1);
            let relay = tokio::spawn(relay_direction(
                source_reader,
                dest_writer,
                shutdown_rx,
                false,
            ));

            source_writer
                .write_all(&[0x81, 0x02, b'o', b'k'])
                .await
                .unwrap();
            source_writer.shutdown().await.unwrap();
            drop(source_writer);

            let out = read_to_eof_with_timeout(&mut dest_reader).await;
            assert_eq!(out, [0x81, 0x02, b'o', b'k']);
            relay.await.expect("relay task join");
        };

        tokio::join!(
            idle_unmasked,
            idle_masked,
            assert_shutdown_waits_for_unfinished_frame(0x81),
            assert_shutdown_waits_for_unfinished_frame(0xC1),
            assert_shutdown_waits_for_unfinished_frame(0x89),
            unfinished_header,
            drain_stops_at_boundary,
            raw_fallback,
            peer_eof_without_shutdown,
        );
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
}
