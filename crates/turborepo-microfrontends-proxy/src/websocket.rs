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
use tokio::{io::AsyncWriteExt, sync::broadcast};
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
    // Atomically check and increment the connection count to prevent TOCTOU race
    // condition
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

        // Try to atomically increment from current_count to current_count + 1
        match connection_count.compare_exchange(
            current_count,
            current_count + 1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => break, // Successfully incremented
            Err(actual_count) => {
                // Another thread changed the count, retry with the actual count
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

    let (mut client_read, mut client_write) = tokio::io::split(TokioIo::new(client_upgraded));
    let (mut server_read, mut server_write) = tokio::io::split(TokioIo::new(server_upgraded));
    let mut shutdown_rx = ws_shutdown_tx.subscribe();

    let shutdown = tokio::select! {
        _ = shutdown_rx.recv() => true,
        result = tokio::io::copy(&mut client_read, &mut server_write) => {
            if let Err(error) = result {
                error!("Error forwarding client -> server: {}", error);
            } else {
                debug!("Client stream ended");
            }
            false
        }
        result = tokio::io::copy(&mut server_read, &mut client_write) => {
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

        let close_payload = [0x03u8, 0xe8];
        if let Err(error) = client_write
            .write_all(&[0x88, 0x02, close_payload[0], close_payload[1]])
            .await
        {
            warn!(
                "Failed to send close frame to client for {}: {}",
                app_name, error
            );
        }
        let mask: [u8; 4] = rand::random();
        let masked_close = [
            0x88,
            0x82,
            mask[0],
            mask[1],
            mask[2],
            mask[3],
            close_payload[0] ^ mask[0],
            close_payload[1] ^ mask[1],
        ];
        if let Err(error) = server_write.write_all(&masked_close).await {
            warn!(
                "Failed to send close frame to server for {}: {}",
                app_name, error
            );
        }
        let _ = client_write.flush().await;
        let _ = server_write.flush().await;
        debug!("Close frames sent and flushed for {}", app_name);

        tokio::time::sleep(WEBSOCKET_CLOSE_DELAY).await;

        let _ = client_write.shutdown().await;
        let _ = server_write.shutdown().await;
        info!("Websocket connection to {} closed gracefully", app_name);
    }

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
}
