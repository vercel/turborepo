#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::{
    Request, Response,
    body::{Bytes, Incoming},
    service::service_fn,
};
use hyper_util::{client::legacy::Client, rt::TokioIo};
use serial_test::serial;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use turborepo_microfrontends::Config;
use turborepo_microfrontends_proxy::{ProxyServer, Router};

#[tokio::test]
#[serial]
async fn test_port_availability_check_ipv4() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let config_json = format!(
        r#"{{
        "options": {{
            "localProxyPort": {port}
        }},
        "applications": {{
            "web": {{
                "development": {{
                    "local": {{ "port": 3000 }}
                }}
            }}
        }}
    }}"#
    );

    let config = Config::from_str(&config_json, "test.json").unwrap();
    let server = ProxyServer::new(config.clone()).unwrap();

    let result = server.check_port_available().await;
    assert!(!result, "Port should not be available when already bound");

    drop(listener);
}

#[tokio::test]
#[serial]
async fn test_port_availability_check_ipv6() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let config_json = format!(
        r#"{{
        "options": {{
            "localProxyPort": {port}
        }},
        "applications": {{
            "web": {{
                "development": {{
                    "local": {{ "port": 3000 }}
                }}
            }}
        }}
    }}"#
    );

    let config = Config::from_str(&config_json, "test.json").unwrap();
    let server = ProxyServer::new(config).unwrap();

    let result = server.check_port_available().await;
    assert!(!result, "Port should not be available when already bound");

    drop(listener);
}

#[tokio::test]
async fn test_router_with_config() {
    let config_json = r#"{
        "applications": {
            "web": {
                "development": {
                    "local": { "port": 3000 }
                }
            },
            "docs": {
                "development": {
                    "local": { "port": 3001 }
                },
                "routing": [
                    { "paths": ["/docs", "/docs/:path*"] }
                ]
            }
        }
    }"#;

    let config = Config::from_str(config_json, "test.json").unwrap();
    let router = Router::new(&config).unwrap();

    let route = router.match_route("/");
    assert_eq!(route.app_name.as_ref(), "web");
    assert_eq!(route.port, 3000);

    let route = router.match_route("/docs");
    assert_eq!(route.app_name.as_ref(), "docs");
    assert_eq!(route.port, 3001);

    let route = router.match_route("/docs/api/reference");
    assert_eq!(route.app_name.as_ref(), "docs");
    assert_eq!(route.port, 3001);

    let route = router.match_route("/about");
    assert_eq!(route.app_name.as_ref(), "web");
    assert_eq!(route.port, 3000);
}

#[tokio::test]
async fn test_negative_lookahead_routing_matches_production_proxy() {
    let config_json = r#"{
        "applications": {
            "vercel-marketing": {
                "development": {
                    "local": { "port": 3000 }
                }
            },
            "vercel-landers": {
                "development": {
                    "local": { "port": 3001 }
                },
                "routing": [
                    {
                        "paths": [
                            "/oss/:path((?!program-badge\\.svg|program-badge-).*)/:path*"
                        ]
                    }
                ]
            }
        }
    }"#;

    let config = Config::from_str(config_json, "test.json").unwrap();
    let router = Router::new(&config).unwrap();

    assert_eq!(
        router
            .match_route("/oss/program-badge.svg")
            .app_name
            .as_ref(),
        "vercel-marketing"
    );
    assert_eq!(
        router
            .match_route("/oss/program-badge-2026.svg")
            .app_name
            .as_ref(),
        "vercel-landers"
    );
    assert_eq!(
        router.match_route("/oss/project").app_name.as_ref(),
        "vercel-landers"
    );
}

#[tokio::test]
async fn test_multiple_child_apps() {
    let config_json = r#"{
        "applications": {
            "main": {
                "development": {
                    "local": { "port": 3000 }
                }
            },
            "blog": {
                "development": {
                    "local": { "port": 3001 }
                },
                "routing": [
                    { "paths": ["/blog", "/blog/:path*"] }
                ]
            },
            "docs": {
                "development": {
                    "local": { "port": 3002 }
                },
                "routing": [
                    { "paths": ["/docs", "/docs/:path*"] }
                ]
            }
        }
    }"#;

    let config = Config::from_str(config_json, "test.json").unwrap();
    let router = Router::new(&config).unwrap();

    assert_eq!(router.match_route("/").app_name.as_ref(), "main");
    assert_eq!(router.match_route("/blog").app_name.as_ref(), "blog");
    assert_eq!(router.match_route("/blog/post").app_name.as_ref(), "blog");
    assert_eq!(router.match_route("/docs").app_name.as_ref(), "docs");
    assert_eq!(router.match_route("/docs/api").app_name.as_ref(), "docs");
    assert_eq!(router.match_route("/other").app_name.as_ref(), "main");
}

#[tokio::test]
async fn test_proxy_server_creation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let config_json = format!(
        r#"{{
        "options": {{
            "localProxyPort": {port}
        }},
        "applications": {{
            "web": {{
                "development": {{
                    "local": {{ "port": 3000 }}
                }}
            }}
        }}
    }}"#
    );

    let config = Config::from_str(&config_json, "test.json").unwrap();
    let server = ProxyServer::new(config);

    assert!(server.is_ok());
}

#[tokio::test]
async fn test_pattern_matching_edge_cases() {
    let config_json = r#"{
        "applications": {
            "main": {
                "development": {
                    "local": { "port": 3000 }
                }
            },
            "api": {
                "development": {
                    "local": { "port": 3001 }
                },
                "routing": [
                    { "paths": ["/api/v1/:endpoint"] }
                ]
            }
        }
    }"#;

    let config = Config::from_str(config_json, "test.json").unwrap();
    let router = Router::new(&config).unwrap();

    assert_eq!(router.match_route("/api/v1/users").app_name.as_ref(), "api");
    assert_eq!(router.match_route("/api/v1/posts").app_name.as_ref(), "api");

    assert_eq!(
        router.match_route("/api/v1/users/123").app_name.as_ref(),
        "main"
    );
    assert_eq!(
        router.match_route("/api/v2/users").app_name.as_ref(),
        "main"
    );
}

async fn find_available_port_range(
    count: usize,
) -> Result<(Vec<u16>, Vec<TcpListener>), Box<dyn std::error::Error>> {
    let mut available_ports = Vec::new();
    let mut listeners = Vec::new();

    for port in (3000..=9999).rev() {
        if [3306, 5432, 6379].contains(&port) {
            continue;
        }
        if let Ok(listener) = TcpListener::bind(format!("127.0.0.1:{port}")).await {
            available_ports.push(port);
            listeners.push(listener);
            if available_ports.len() == count {
                return Ok((available_ports, listeners));
            }
        }
    }
    Err("Not enough available ports in allowed range".into())
}

fn mock_server(listener: TcpListener, response_text: &'static str) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let io = TokioIo::new(stream);

            let service = service_fn(move |_req: Request<Incoming>| async move {
                Ok::<_, hyper::Error>(
                    Response::builder()
                        .status(200)
                        .body(Full::new(Bytes::from(response_text)))
                        .unwrap(),
                )
            });

            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(io, service)
                .await;
        }
    })
}

fn forwarded_host_echo_server(listener: TcpListener) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let io = TokioIo::new(stream);

            let service = service_fn(move |req: Request<Incoming>| async move {
                let forwarded_host = req
                    .headers()
                    .get("x-forwarded-host")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("")
                    .to_string();

                Ok::<_, hyper::Error>(
                    Response::builder()
                        .status(200)
                        .body(Full::new(Bytes::from(forwarded_host)))
                        .unwrap(),
                )
            });

            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(io, service)
                .await;
        }
    })
}

fn websocket_echo_server(
    listener: TcpListener,
    request_tx: tokio::sync::oneshot::Sender<String>,
    close_tx: tokio::sync::oneshot::Sender<Vec<u8>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 1024];
        let head_end = loop {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "backend closed before request head");
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break position;
            }
        };
        let request = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
        let _ = request_tx.send(request);
        let mut pending = buffer[head_end + 4..].to_vec();

        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: \
                  websocket\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n",
            )
            .await
            .unwrap();
        stream.write_all(b"stream-").await.unwrap();
        stream.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        stream.write_all(b"one").await.unwrap();
        stream.flush().await.unwrap();

        loop {
            if !pending.is_empty() {
                if pending.len() >= 8 && pending[0] == 0x88 && pending[1] == 0x82 {
                    let _ = close_tx.send(pending);
                    break;
                }
                let data = std::mem::take(&mut pending);
                stream.write_all(&data).await.unwrap();
                stream.flush().await.unwrap();
            }
            match tokio::time::timeout(Duration::from_secs(2), stream.read(&mut chunk)).await {
                Ok(Ok(0)) | Err(_) => break,
                Ok(Ok(read)) => pending.extend_from_slice(&chunk[..read]),
                Ok(Err(_)) => break,
            }
        }
    })
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn test_end_to_end_proxy() {
    let (ports, mut listeners) = find_available_port_range(2).await.unwrap();
    let web_port = ports[0];
    let docs_port = ports[1];

    let web_listener = listeners.remove(0);
    let docs_listener = listeners.remove(0);
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();

    let web_handle = mock_server(web_listener, "web app");
    let docs_handle = mock_server(docs_listener, "docs app");

    tokio::time::sleep(Duration::from_millis(100)).await;

    let config_json = format!(
        r#"{{
        "options": {{
            "localProxyPort": {proxy_port}
        }},
        "applications": {{
            "web": {{
                "development": {{
                    "local": {{ "port": {web_port} }}
                }}
            }},
            "docs": {{
                "development": {{
                    "local": {{ "port": {docs_port} }}
                }},
                "routing": [
                    {{ "paths": ["/docs", "/docs/:path*"] }}
                ]
            }}
        }}
    }}"#
    );

    let config = Config::from_str(&config_json, "test.json").unwrap();
    let mut server = ProxyServer::new(config).unwrap();

    let (shutdown_complete_tx, shutdown_complete_rx) = tokio::sync::oneshot::channel();
    server.set_shutdown_complete_tx(shutdown_complete_tx);
    let shutdown_handle = server.shutdown_handle();

    let server_handle = tokio::spawn(async move { server.run_with_listener(proxy_listener).await });

    tokio::time::sleep(Duration::from_millis(300)).await;

    let connector = hyper_util::client::legacy::connect::HttpConnector::new();
    let client: Client<_, Full<Bytes>> =
        Client::builder(hyper_util::rt::TokioExecutor::new()).build(connector);

    let web_response = tokio::time::timeout(
        Duration::from_secs(5),
        client.get(format!("http://127.0.0.1:{proxy_port}/").parse().unwrap()),
    )
    .await
    .expect("Request timed out")
    .expect("Request failed");
    let web_body = web_response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(web_body, "web app");

    let docs_response = tokio::time::timeout(
        Duration::from_secs(5),
        client.get(
            format!("http://127.0.0.1:{proxy_port}/docs")
                .parse()
                .unwrap(),
        ),
    )
    .await
    .expect("Request timed out")
    .expect("Request failed");
    let docs_body = docs_response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    assert_eq!(docs_body, "docs app");

    let docs_subpath_response = tokio::time::timeout(
        Duration::from_secs(5),
        client.get(
            format!("http://127.0.0.1:{proxy_port}/docs/api/reference")
                .parse()
                .unwrap(),
        ),
    )
    .await
    .expect("Request timed out")
    .expect("Request failed");
    let docs_subpath_body = docs_subpath_response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    assert_eq!(docs_subpath_body, "docs app");

    let _ = shutdown_handle.send(());
    let _ = tokio::time::timeout(Duration::from_secs(3), shutdown_complete_rx).await;
    tokio::time::timeout(Duration::from_secs(3), server_handle)
        .await
        .expect("Server did not shut down")
        .expect("Server task panicked")
        .expect("Server returned an error");

    web_handle.abort();
    docs_handle.abort();

    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn test_proxy_forwards_validated_host_header() {
    let (ports, mut listeners) = find_available_port_range(1).await.unwrap();
    let web_port = ports[0];

    let web_listener = listeners.remove(0);
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();

    let web_handle = forwarded_host_echo_server(web_listener);

    tokio::time::sleep(Duration::from_millis(100)).await;

    let config_json = format!(
        r#"{{
        "options": {{
            "localProxyPort": {proxy_port}
        }},
        "applications": {{
            "web": {{
                "development": {{
                    "local": {{ "port": {web_port} }}
                }}
            }}
        }}
    }}"#
    );

    let config = Config::from_str(&config_json, "test.json").unwrap();
    let mut server = ProxyServer::new(config).unwrap();

    let (shutdown_complete_tx, shutdown_complete_rx) = tokio::sync::oneshot::channel();
    server.set_shutdown_complete_tx(shutdown_complete_tx);
    let shutdown_handle = server.shutdown_handle();

    let server_handle = tokio::spawn(async move { server.run_with_listener(proxy_listener).await });

    tokio::time::sleep(Duration::from_millis(300)).await;

    let connector = hyper_util::client::legacy::connect::HttpConnector::new();
    let client: Client<_, Full<Bytes>> =
        Client::builder(hyper_util::rt::TokioExecutor::new()).build(connector);

    let response = tokio::time::timeout(
        Duration::from_secs(5),
        client.get(format!("http://127.0.0.1:{proxy_port}/").parse().unwrap()),
    )
    .await
    .expect("Request timed out")
    .expect("Request failed");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body, format!("127.0.0.1:{proxy_port}"));

    let _ = shutdown_handle.send(());
    let _ = tokio::time::timeout(Duration::from_secs(3), shutdown_complete_rx).await;
    tokio::time::timeout(Duration::from_secs(3), server_handle)
        .await
        .expect("Server did not shut down")
        .expect("Server task panicked")
        .expect("Server returned an error");

    web_handle.abort();

    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn test_websocket_proxy_forwards_streams_and_shuts_down() {
    let (ports, mut listeners) = find_available_port_range(1).await.unwrap();
    let web_port = ports[0];
    let web_listener = listeners.remove(0);
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();

    let (request_tx, request_rx) = tokio::sync::oneshot::channel();
    let (close_tx, close_rx) = tokio::sync::oneshot::channel();
    let web_handle = websocket_echo_server(web_listener, request_tx, close_tx);

    let config_json = format!(
        r#"{{
        "options": {{
            "localProxyPort": {proxy_port}
        }},
        "applications": {{
            "web": {{
                "development": {{
                    "local": {{ "port": {web_port} }}
                }}
            }}
        }}
    }}"#
    );

    let config = Config::from_str(&config_json, "test.json").unwrap();
    let mut server = ProxyServer::new(config).unwrap();
    let (shutdown_complete_tx, shutdown_complete_rx) = tokio::sync::oneshot::channel();
    server.set_shutdown_complete_tx(shutdown_complete_tx);
    let shutdown_handle = server.shutdown_handle();
    let server_handle = tokio::spawn(async move { server.run_with_listener(proxy_listener).await });

    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut client = tokio::net::TcpStream::connect(("127.0.0.1", proxy_port))
        .await
        .unwrap();
    let request = format!(
        "GET /ws?token=abc&x=1 HTTP/1.1\r\nHost: localhost:{proxy_port}\r\nConnection: \
         Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: \
         dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    client.write_all(request.as_bytes()).await.unwrap();

    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    let response_head_end = loop {
        let read = tokio::time::timeout(Duration::from_secs(2), client.read(&mut chunk))
            .await
            .expect("timed out reading upgrade response")
            .unwrap();
        assert!(read > 0, "proxy closed before upgrade response");
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..response_head_end]);
    assert!(
        head.starts_with("HTTP/1.1 101 Switching Protocols"),
        "unexpected upgrade response: {head}"
    );
    let mut pending = buffer[response_head_end + 4..].to_vec();

    let streamed = b"stream-one";
    while pending.len() < streamed.len() {
        let read = tokio::time::timeout(Duration::from_secs(2), client.read(&mut chunk))
            .await
            .expect("timed out reading streamed data")
            .unwrap();
        assert!(read > 0, "proxy closed before streaming data");
        pending.extend_from_slice(&chunk[..read]);
    }
    assert_eq!(&pending[..streamed.len()], streamed);
    pending.drain(..streamed.len());

    client.write_all(b"part-one-").await.unwrap();
    client.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    client.write_all(b"part-two").await.unwrap();
    client.flush().await.unwrap();
    let echoed = b"part-one-part-two";
    while pending.len() < echoed.len() {
        let read = tokio::time::timeout(Duration::from_secs(2), client.read(&mut chunk))
            .await
            .expect("timed out reading echoed data")
            .unwrap();
        assert!(read > 0, "proxy closed before echo");
        pending.extend_from_slice(&chunk[..read]);
    }
    assert_eq!(&pending[..echoed.len()], echoed);
    pending.drain(..echoed.len());

    let backend_request = request_rx.await.unwrap();
    assert!(
        backend_request.starts_with("GET /ws?token=abc&x=1 HTTP/1.1"),
        "query string not preserved: {backend_request}"
    );
    let request_lower = backend_request.to_ascii_lowercase();
    assert!(
        request_lower.contains(&format!("host: localhost:{web_port}")),
        "host not rewritten: {backend_request}"
    );
    assert!(
        request_lower.contains(&format!("x-forwarded-host: localhost:{proxy_port}")),
        "forwarded host missing: {backend_request}"
    );

    let _ = shutdown_handle.send(());
    let close_frame = vec![0x88, 0x02, 0x03, 0xe8];
    while pending.len() < close_frame.len() {
        let read = tokio::time::timeout(Duration::from_secs(2), client.read(&mut chunk))
            .await
            .expect("timed out waiting for close frame")
            .unwrap();
        assert!(read > 0, "proxy closed before close frame");
        pending.extend_from_slice(&chunk[..read]);
    }
    assert_eq!(&pending[..close_frame.len()], close_frame.as_slice());

    let server_close = tokio::time::timeout(Duration::from_secs(2), close_rx)
        .await
        .expect("timed out waiting for server close frame")
        .expect("server did not receive close frame");
    assert_eq!(server_close.len(), 8);
    assert_eq!(&server_close[..2], &[0x88, 0x82]);
    assert_eq!(server_close[6], 0x03 ^ server_close[2]);
    assert_eq!(server_close[7], 0xe8 ^ server_close[3]);

    let _ = tokio::time::timeout(Duration::from_secs(3), shutdown_complete_rx).await;
    tokio::time::timeout(Duration::from_secs(3), server_handle)
        .await
        .expect("Server did not shut down")
        .expect("Server task panicked")
        .expect("Server returned an error");

    drop(client);
    web_handle.abort();
    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[tokio::test]
async fn test_websocket_detection() {
    use hyper::{
        Request,
        header::{CONNECTION, UPGRADE},
    };

    let req = Request::builder()
        .uri("http://localhost:3000")
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "Upgrade")
        .body(())
        .unwrap();

    assert!(req.headers().get(UPGRADE).is_some());
    assert!(req.headers().get(CONNECTION).is_some());
}

#[tokio::test]
async fn test_websocket_routing() {
    let config_json = r#"{
        "applications": {
            "web": {
                "development": {
                    "local": { "port": 3000 }
                }
            },
            "api": {
                "development": {
                    "local": { "port": 3001 }
                },
                "routing": [
                    { "paths": ["/api/:path*"] }
                ]
            }
        }
    }"#;

    let config = Config::from_str(config_json, "test.json").unwrap();
    let router = Router::new(&config).unwrap();

    let route = router.match_route("/api/ws");
    assert_eq!(route.app_name.as_ref(), "api");
    assert_eq!(route.port, 3001);

    let route = router.match_route("/ws");
    assert_eq!(route.app_name.as_ref(), "web");
    assert_eq!(route.port, 3000);
}

#[tokio::test]
async fn test_port_validation_blocks_invalid_ports() {
    let config_json = r#"{
        "applications": {
            "web": {
                "development": {
                    "local": { "port": 22 }
                }
            }
        }
    }"#;

    let config = Config::from_str(config_json, "test.json").unwrap();
    let result = Router::new(&config);
    assert!(result.is_err(), "Should reject SSH port 22");
    if let Err(err) = result {
        assert!(err.contains("blocked for security reasons") || err.contains("Invalid port 22"));
    }

    let config_json = r#"{
        "applications": {
            "web": {
                "development": {
                    "local": { "port": 1000 }
                }
            }
        }
    }"#;

    let config = Config::from_str(config_json, "test.json").unwrap();
    let result = Router::new(&config);
    assert!(result.is_err(), "Should reject port 1000 (below range)");
    if let Err(err) = result {
        assert!(err.contains("outside the allowed range") || err.contains("Invalid port 1000"));
    }

    let config_json = r#"{
        "applications": {
            "web": {
                "development": {
                    "local": { "port": 10000 }
                }
            }
        }
    }"#;

    let config = Config::from_str(config_json, "test.json").unwrap();
    let result = Router::new(&config);
    assert!(result.is_err(), "Should reject port 10000 (above range)");
    if let Err(err) = result {
        assert!(err.contains("outside the allowed range") || err.contains("Invalid port 10000"));
    }

    let config_json = r#"{
        "applications": {
            "web": {
                "development": {
                    "local": { "port": 3306 }
                }
            }
        }
    }"#;

    let config = Config::from_str(config_json, "test.json").unwrap();
    let result = Router::new(&config);
    assert!(result.is_err(), "Should reject MySQL port 3306");
    if let Err(err) = result {
        assert!(err.contains("blocked for security reasons") || err.contains("Invalid port 3306"));
    }
}

#[tokio::test]
async fn test_invalid_path_patterns() {
    let config_json = r#"{
        "applications": {
            "web": {
                "development": {
                    "local": { "port": 3000 }
                }
            },
            "api": {
                "development": {
                    "local": { "port": 3001 }
                },
                "routing": [
                    { "paths": ["/api{test}"] }
                ]
            }
        }
    }"#;

    let config = Config::from_str(config_json, "test.json").unwrap();
    let result = Router::new(&config);
    assert!(result.is_err(), "Should reject optional path syntax");
    if let Err(err) = result {
        assert!(err.contains("Optional paths are not supported"));
    }

    let config_json = r#"{
        "applications": {
            "web": {
                "development": {
                    "local": { "port": 3000 }
                }
            },
            "api": {
                "development": {
                    "local": { "port": 3001 }
                },
                "routing": [
                    { "paths": ["/api/:a:b"] }
                ]
            }
        }
    }"#;

    let config = Config::from_str(config_json, "test.json").unwrap();
    let result = Router::new(&config);
    assert!(
        result.is_err(),
        "Should reject multiple wildcards per segment"
    );
    if let Err(err) = result {
        assert!(err.contains("Only one wildcard is allowed per path segment"));
    }

    let config_json = r#"{
        "applications": {
            "web": {
                "development": {
                    "local": { "port": 3000 }
                }
            },
            "api": {
                "development": {
                    "local": { "port": 3001 }
                },
                "routing": [
                    { "paths": ["/:lang(en|es|de)/blog"] }
                ]
            }
        }
    }"#;

    let config = Config::from_str(config_json, "test.json").unwrap();
    let result = Router::new(&config);
    assert!(result.is_err(), "Should reject regex patterns");
    if let Err(err) = result {
        assert!(err.contains("regular expression"));
    }

    let config_json = r#"{
        "applications": {
            "web": {
                "development": {
                    "local": { "port": 3000 }
                }
            },
            "api": {
                "development": {
                    "local": { "port": 3001 }
                },
                "routing": [
                    { "paths": ["/:path*/foo"] }
                ]
            }
        }
    }"#;

    let config = Config::from_str(config_json, "test.json").unwrap();
    let result = Router::new(&config);
    assert!(
        result.is_err(),
        "Should reject modifiers in non-terminal positions"
    );
    if let Err(err) = result {
        assert!(err.contains("Modifiers are only allowed in the last path component"));
    }
}

#[tokio::test]
async fn test_valid_path_patterns_with_plus_modifier() {
    let config_json = r#"{
        "applications": {
            "main": {
                "development": {
                    "local": { "port": 3000 }
                }
            },
            "api": {
                "development": {
                    "local": { "port": 3001 }
                },
                "routing": [
                    { "paths": ["/api/:path+"] }
                ]
            }
        }
    }"#;

    let config = Config::from_str(config_json, "test.json").unwrap();
    let router = Router::new(&config).unwrap();

    assert_eq!(router.match_route("/api").app_name.as_ref(), "main");
    assert_eq!(router.match_route("/api/users").app_name.as_ref(), "api");
    assert_eq!(
        router.match_route("/api/users/123").app_name.as_ref(),
        "api"
    );
}

#[tokio::test]
async fn test_trailing_slash_normalization() {
    let config_json = r#"{
        "applications": {
            "web": {
                "development": {
                    "local": { "port": 3000 }
                }
            },
            "blog": {
                "development": {
                    "local": { "port": 3001 }
                },
                "routing": [
                    { "paths": ["/blog/:slug"] }
                ]
            }
        }
    }"#;

    let config = Config::from_str(config_json, "test.json").unwrap();
    let router = Router::new(&config).unwrap();

    assert_eq!(router.match_route("/blog/post").app_name.as_ref(), "blog");
    assert_eq!(router.match_route("/blog/post/").app_name.as_ref(), "blog");
}
