#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::HOST,
    service::service_fn,
};
use hyper_util::{client::legacy::Client, rt::TokioIo};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use turborepo_microfrontends::Config;
use turborepo_microfrontends_proxy::ProxyServer;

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

fn mock_echo_server(listener: TcpListener, app_name: &'static str) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let io = TokioIo::new(stream);

            let service = service_fn(move |req: Request<Incoming>| async move {
                let header = |name: &str| {
                    req.headers()
                        .get(name)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string()
                };
                let body = format!(
                    "app={app_name}|uri={}|host={}|xfh={}|xff={}|xfp={}",
                    req.uri(),
                    header("host"),
                    header("x-forwarded-host"),
                    header("x-forwarded-for"),
                    header("x-forwarded-proto"),
                );
                Ok::<_, hyper::Error>(
                    Response::builder()
                        .status(200)
                        .body(Full::new(Bytes::from(body)))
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
async fn test_end_to_end_http_proxy_routing_headers_and_validation() {
    let (ports, mut listeners) = find_available_port_range(2).await.unwrap();
    let web_port = ports[0];
    let docs_port = ports[1];

    let web_listener = listeners.remove(0);
    let docs_listener = listeners.remove(0);
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();

    let web_handle = mock_echo_server(web_listener, "web");
    let docs_handle = mock_echo_server(docs_listener, "docs");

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

    let connector = hyper_util::client::legacy::connect::HttpConnector::new();
    let client: Client<_, Full<Bytes>> =
        Client::builder(hyper_util::rt::TokioExecutor::new()).build(connector);

    let expected_cases = [
        (
            "/",
            format!(
                "app=web|uri=/|host=localhost:{web_port}|xfh=127.0.0.1:{proxy_port}|xff=127.0.0.\
                 1|xfp=http"
            ),
        ),
        (
            "/docs",
            format!(
                "app=docs|uri=/docs|host=localhost:{docs_port}|xfh=127.0.0.1:{proxy_port}|xff=127.\
                 0.0.1|xfp=http"
            ),
        ),
        (
            "/docs/api/reference?foo=bar",
            format!(
                "app=docs|uri=/docs/api/reference?foo=bar|host=localhost:{docs_port}|xfh=127.0.0.\
                 1:{proxy_port}|xff=127.0.0.1|xfp=http"
            ),
        ),
    ];

    for (path, expected_body) in expected_cases {
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            client.get(
                format!("http://127.0.0.1:{proxy_port}{path}")
                    .parse()
                    .unwrap(),
            ),
        )
        .await
        .expect("Request timed out")
        .expect("Request failed");
        assert_eq!(response.status(), StatusCode::OK, "path={path}");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), expected_body.as_bytes(), "path={path}");
    }

    // Protocol validation on the wire: non-localhost Host header returns 400 Bad
    // Request.
    let bad_req = Request::builder()
        .uri(format!("http://127.0.0.1:{proxy_port}/"))
        .header(HOST, "evil.com")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let bad_response = tokio::time::timeout(Duration::from_secs(5), client.request(bad_req))
        .await
        .expect("Invalid host request timed out")
        .expect("Invalid host request failed");
    assert_eq!(bad_response.status(), StatusCode::BAD_REQUEST);

    let _ = shutdown_handle.send(());
    tokio::time::timeout(Duration::from_secs(3), shutdown_complete_rx)
        .await
        .expect("Shutdown completion timed out")
        .expect("Shutdown completion channel closed");
    tokio::time::timeout(Duration::from_secs(3), server_handle)
        .await
        .expect("Server did not shut down")
        .expect("Server task panicked")
        .expect("Server returned an error");

    web_handle.abort();
    docs_handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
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

    tokio::time::timeout(Duration::from_secs(3), shutdown_complete_rx)
        .await
        .expect("Shutdown completion timed out")
        .expect("Shutdown completion channel closed");
    tokio::time::timeout(Duration::from_secs(3), server_handle)
        .await
        .expect("Server did not shut down")
        .expect("Server task panicked")
        .expect("Server returned an error");

    drop(client);
    web_handle.abort();
}
