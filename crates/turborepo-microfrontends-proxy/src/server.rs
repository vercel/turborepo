use std::{
    error::Error,
    net::SocketAddr,
    sync::{Arc, atomic::AtomicUsize},
    time::Duration,
};

use dashmap::DashMap;
use hyper::server::conn::http1;
use hyper_util::{client::legacy::Client, rt::TokioIo};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, broadcast, oneshot},
};
use tracing::{debug, error, info};
use turborepo_microfrontends::Config;

use crate::{
    ProxyError,
    http::HttpClient,
    http_router::Router,
    websocket::{WebSocketContext, WebSocketHandle},
};

pub(crate) const DEFAULT_PROXY_PORT: u16 = 3024;
pub(crate) const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(1);
pub(crate) const HTTP_CLIENT_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
pub(crate) const HTTP_CLIENT_MAX_IDLE_PER_HOST: usize = 32;
pub(crate) const MAX_CONCURRENT_CONNECTIONS: usize = 512;

fn is_connection_closed_error(err: &hyper::Error) -> bool {
    if err.is_closed() {
        return true;
    }

    if let Some(io_err) = err
        .source()
        .and_then(|e| e.downcast_ref::<std::io::Error>())
    {
        matches!(
            io_err.kind(),
            std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
        )
    } else {
        false
    }
}

pub struct ProxyServer {
    config: Arc<Config>,
    router: Arc<Router>,
    port: u16,
    shutdown_tx: broadcast::Sender<()>,
    ws_handles: Arc<DashMap<usize, WebSocketHandle>>,
    ws_id_counter: Arc<AtomicUsize>,
    ws_connection_count: Arc<AtomicUsize>,
    http_client: HttpClient,
    shutdown_complete_tx: Option<oneshot::Sender<()>>,
    connection_semaphore: Arc<Semaphore>,
}

impl ProxyServer {
    pub fn new(config: Config) -> Result<Self, ProxyError> {
        let router = Router::new(&config)
            .map_err(|e| ProxyError::Config(format!("Failed to build router: {e}")))?;

        let port = config.local_proxy_port().unwrap_or(DEFAULT_PROXY_PORT);
        let (shutdown_tx, _) = broadcast::channel(1);

        let http_client = Client::builder(hyper_util::rt::TokioExecutor::new())
            .pool_idle_timeout(HTTP_CLIENT_POOL_IDLE_TIMEOUT)
            .pool_max_idle_per_host(HTTP_CLIENT_MAX_IDLE_PER_HOST)
            .http2_adaptive_window(true)
            .build_http();

        Ok(Self {
            config: Arc::new(config),
            router: Arc::new(router),
            port,
            shutdown_tx,
            ws_handles: Arc::new(DashMap::new()),
            ws_id_counter: Arc::new(AtomicUsize::new(0)),
            ws_connection_count: Arc::new(AtomicUsize::new(0)),
            http_client,
            shutdown_complete_tx: None,
            connection_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS)),
        })
    }

    pub fn shutdown_handle(&self) -> broadcast::Sender<()> {
        self.shutdown_tx.clone()
    }

    pub fn set_shutdown_complete_tx(&mut self, tx: oneshot::Sender<()>) {
        self.shutdown_complete_tx = Some(tx);
    }

    pub async fn check_port_available(&self) -> bool {
        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        TcpListener::bind(addr).await.is_ok()
    }

    pub async fn run(self) -> Result<(), ProxyError> {
        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|e| ProxyError::BindError {
                port: self.port,
                source: e,
            })?;

        self.run_with_listener(listener).await
    }

    #[doc(hidden)]
    pub async fn run_with_listener(self, listener: TcpListener) -> Result<(), ProxyError> {
        let addr = listener.local_addr().map_err(|source| ProxyError::Io {
            operation: "run_with_listener",
            source,
        })?;

        info!(
            "Turborepo microfrontends proxy listening on http://{}",
            addr
        );
        self.print_routes();

        let mut shutdown_rx = self.shutdown_tx.subscribe();
        let ws_handles = self.ws_handles.clone();
        let shutdown_complete_tx = self.shutdown_complete_tx;
        let connection_semaphore = self.connection_semaphore.clone();

        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => {
                    info!("Received shutdown signal, closing websocket connections...");

                    info!("Closing {} active websocket connection(s)", ws_handles.len());

                    for entry in ws_handles.iter() {
                        let _ = entry.value().shutdown_tx.send(());
                    }

                    tokio::time::sleep(SHUTDOWN_GRACE_PERIOD).await;

                    info!("Turborepo microfrontends proxy shut down");

                    if let Some(tx) = shutdown_complete_tx {
                        let _ = tx.send(());
                    }

                    return Ok(());
                }
                result = listener.accept() => {
                    let (stream, remote_addr) = match result {
                        Ok(conn) => conn,
                        Err(err) => {
                            error!("Failed to accept connection: {}", err);
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            continue;
                        }
                    };

                    let Ok(permit) = connection_semaphore.clone().try_acquire_owned() else {
                        debug!(
                            "Connection limit ({MAX_CONCURRENT_CONNECTIONS}) reached, rejecting connection from {}",
                            remote_addr
                        );
                        drop(stream);
                        continue;
                    };
                    let io = TokioIo::new(stream);

                    let router = self.router.clone();
                    let ws_handles_clone = ws_handles.clone();
                    let ws_id_counter_clone = self.ws_id_counter.clone();
                    let ws_connection_count_clone = self.ws_connection_count.clone();
                    let http_client = self.http_client.clone();

                    tokio::task::spawn(async move {
                        let _permit = permit;

                        debug!("New connection from {}", remote_addr);

                        let service = hyper::service::service_fn(move |req| {
                            let router = router.clone();
                            let ws_ctx = WebSocketContext {
                                handles: ws_handles_clone.clone(),
                                id_counter: ws_id_counter_clone.clone(),
                                connection_count: ws_connection_count_clone.clone(),
                            };
                            let http_client = http_client.clone();
                            async move {
                                crate::proxy::handle_request(req, router, remote_addr, ws_ctx, http_client).await
                            }
                        });

                        let conn = http1::Builder::new()
                            .serve_connection(io, service)
                            .with_upgrades();

                        match conn.await {
                            Ok(()) => {
                                debug!("Connection from {} closed successfully", remote_addr);
                            }
                            Err(err) => {
                                if err.is_incomplete_message() {
                                    debug!(
                                        "IncompleteMessage error on connection from {}: {:?}. \
                                        This may indicate the client closed the connection before receiving the full response.",
                                        remote_addr, err
                                    );
                                } else if is_connection_closed_error(&err) {
                                    debug!("Connection from {} closed by client: {:?}", remote_addr, err);
                                } else {
                                    error!("Error serving connection from {}: {:?}", remote_addr, err);
                                }
                            }
                        }
                    });
                }
            }
        }
    }

    fn print_routes(&self) {
        info!("Route configuration:");

        for app in self.config.applications() {
            let app_name = app.application_name;
            if let Some(port) = self.config.port(app_name) {
                if let Some(routing) = self.config.routing(app_name) {
                    for path_group in routing {
                        for path in &path_group.paths {
                            info!("  {} → http://localhost:{}", path, port);
                        }
                    }
                } else {
                    info!("  * (default) → http://localhost:{}", port);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::oneshot,
    };
    use turborepo_microfrontends::Config;

    use super::*;

    fn create_test_config(proxy_port: Option<u16>) -> Config {
        let options = proxy_port
            .map(|p| format!(r#""options": {{ "localProxyPort": {p} }},"#))
            .unwrap_or_default();
        let config_json = format!(
            r#"{{
            {options}
            "applications": {{
                "web": {{
                    "development": {{
                        "local": {{ "port": 3000 }}
                    }}
                }},
                "docs": {{
                    "development": {{
                        "local": {{ "port": 3001 }}
                    }},
                    "routing": [
                        {{ "paths": ["/docs", "/docs/:path*"] }}
                    ]
                }}
            }}
        }}"#
        );
        Config::from_str(&config_json, "test.json").unwrap()
    }

    #[test]
    fn test_proxy_server_new_port_selection_and_invalid_config() {
        let default_server = ProxyServer::new(create_test_config(None)).unwrap();
        assert_eq!(default_server.port, DEFAULT_PROXY_PORT);

        let custom_server = ProxyServer::new(create_test_config(Some(4001))).unwrap();
        assert_eq!(custom_server.port, 4001);

        let invalid_json = r#"{
            "applications": {
                "web": {
                    "development": {
                        "local": { "port": 3000 }
                    },
                    "routing": [
                        { "paths": ["/web/:path*"] }
                    ]
                }
            }
        }"#;
        let invalid_config = Config::from_str(invalid_json, "test.json").unwrap();
        let err = ProxyServer::new(invalid_config)
            .err()
            .expect("config without default app must fail");
        assert!(matches!(err, ProxyError::Config(_)));
    }

    #[tokio::test]
    async fn test_proxy_server_shutdown_hooks() {
        let mut server = ProxyServer::new(create_test_config(None)).unwrap();

        let (tx, _rx) = oneshot::channel();
        server.set_shutdown_complete_tx(tx);
        assert!(server.shutdown_complete_tx.is_some());

        let shutdown_tx = server.shutdown_handle();
        let mut rx1 = shutdown_tx.subscribe();
        let mut rx2 = shutdown_tx.subscribe();
        assert_eq!(shutdown_tx.receiver_count(), 2);

        shutdown_tx.send(()).unwrap();
        rx1.recv().await.unwrap();
        rx2.recv().await.unwrap();
    }

    #[tokio::test]
    async fn test_check_port_available_free_and_taken() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = ProxyServer::new(create_test_config(Some(port))).unwrap();

        assert!(
            !server.check_port_available().await,
            "bound port should report unavailable"
        );

        drop(listener);
        assert!(
            server.check_port_available().await,
            "released port should report available"
        );
    }

    #[tokio::test]
    async fn test_connection_limit_rejects_excess_and_recovers() {
        let upstream = (3000..=9999)
            .find_map(|port| std::net::TcpListener::bind(("127.0.0.1", port)).ok())
            .unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        std::thread::spawn(move || {
            use std::io::Write as _;
            for mut stream in upstream.incoming().flatten() {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        });
        let config_json = format!(
            r#"{{
            "options": {{ "localProxyPort": {DEFAULT_PROXY_PORT} }},
            "applications": {{
                "web": {{
                    "development": {{
                        "local": {{ "port": {upstream_port} }}
                    }}
                }}
            }}
        }}"#
        );
        let config = Config::from_str(&config_json, "test.json").unwrap();

        let mut server = ProxyServer::new(config).unwrap();
        server.connection_semaphore = Arc::new(Semaphore::new(1));
        let shutdown_handle = server.shutdown_handle();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let permit = server
            .connection_semaphore
            .clone()
            .try_acquire_owned()
            .unwrap();
        let server_handle = tokio::spawn(async move { server.run_with_listener(listener).await });

        let mut rejected = TcpStream::connect(addr).await.unwrap();
        let mut byte = [0u8; 1];
        let read = tokio::time::timeout(
            tokio::time::Duration::from_secs(2),
            rejected.read(&mut byte),
        )
        .await
        .expect("excess connection should be closed, not queued");
        match read {
            Ok(0) => {}
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {}
            other => panic!("expected excess connection to be closed, got {other:?}"),
        }

        drop(permit);

        let mut accepted = TcpStream::connect(addr).await.unwrap();
        accepted
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut status = [0u8; 9];
        tokio::time::timeout(
            tokio::time::Duration::from_secs(2),
            accepted.read_exact(&mut status),
        )
        .await
        .expect("proxy should still serve connections after rejecting excess")
        .unwrap();
        assert_eq!(&status, b"HTTP/1.1 ");

        let _ = shutdown_handle.send(());
        assert!(server_handle.await.unwrap().is_ok());
    }
}
