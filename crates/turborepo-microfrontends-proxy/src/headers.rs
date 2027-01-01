use std::net::SocketAddr;

use hyper::{
    Request,
    header::{CONNECTION, CONTENT_LENGTH, HOST, TRANSFER_ENCODING, UPGRADE},
};

use crate::error::ProxyError;

/// Validates request headers to prevent HTTP request smuggling attacks.
///
/// While this proxy is intended for local development only, we check for
/// conflicting Content-Length and Transfer-Encoding headers, which could be
/// exploited if different servers in the chain interpret them differently. We
/// also require a single localhost Host header so browser-driven requests
/// cannot use this proxy as a forwarding primitive for arbitrary hostnames.
pub(crate) fn validate_request_headers<T>(req: &Request<T>) -> Result<(), ProxyError> {
    let has_content_length = req.headers().contains_key(CONTENT_LENGTH);
    let has_transfer_encoding = req.headers().contains_key(TRANSFER_ENCODING);

    if has_content_length && has_transfer_encoding {
        return Err(ProxyError::InvalidRequest(
            "Conflicting Content-Length and Transfer-Encoding headers".to_string(),
        ));
    }

    let host = validated_host_header(req)?;
    validate_request_uri_host(req, host)?;

    Ok(())
}

pub(crate) fn validated_host_header<T>(req: &Request<T>) -> Result<&str, ProxyError> {
    let mut host_headers = req.headers().get_all(HOST).iter();
    let host_header = host_headers
        .next()
        .ok_or_else(|| ProxyError::InvalidRequest("Missing Host header".to_string()))?;

    if host_headers.next().is_some() {
        return Err(ProxyError::InvalidRequest(
            "Duplicate Host headers are not allowed".to_string(),
        ));
    }

    let host = host_header
        .to_str()
        .map_err(|_| ProxyError::InvalidRequest("Malformed Host header".to_string()))?;

    validate_host_header(host)?;

    Ok(host)
}

fn validate_request_uri_host<T>(req: &Request<T>, host: &str) -> Result<(), ProxyError> {
    if let Some(authority) = req.uri().authority()
        && authority.as_str() != host
    {
        return Err(ProxyError::InvalidRequest(
            "Request URI host does not match Host header".to_string(),
        ));
    }

    Ok(())
}

/// Validates the Host header to prevent host header injection attacks.
///
/// This proxy is intended for local development only, so we restrict
/// Host headers to localhost or 127.0.0.1 addresses only.
pub(crate) fn validate_host_header(host: &str) -> Result<(), ProxyError> {
    if host == "localhost"
        || host == "127.0.0.1"
        || valid_localhost_with_port(host, "localhost")
        || valid_localhost_with_port(host, "127.0.0.1")
    {
        return Ok(());
    }

    Err(ProxyError::InvalidRequest(
        "Invalid host header: only localhost and 127.0.0.1 are allowed".to_string(),
    ))
}

fn valid_localhost_with_port(host: &str, allowed_host: &str) -> bool {
    host.strip_prefix(allowed_host)
        .and_then(|remaining| remaining.strip_prefix(':'))
        .is_some_and(|port| !port.is_empty() && port.parse::<u16>().is_ok())
}

pub(crate) fn is_websocket_upgrade<T>(req: &Request<T>) -> bool {
    req.headers()
        .get(UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false)
        && req
            .headers()
            .get(CONNECTION)
            .and_then(|v| v.to_str().ok())
            .map(|v| {
                v.split(',')
                    .any(|s| s.trim().eq_ignore_ascii_case("upgrade"))
            })
            .unwrap_or(false)
}

pub(crate) fn prepare_forwarded_request<T>(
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

#[cfg(test)]
mod tests {
    use hyper::{
        Method,
        header::{HOST, HeaderValue},
    };

    use super::*;

    fn assert_invalid_request(result: Result<(), ProxyError>, expected_substring: &str) {
        match result {
            Err(ProxyError::InvalidRequest(msg)) => {
                assert!(
                    msg.contains(expected_substring),
                    "expected error containing {expected_substring:?}, got {msg:?}"
                );
            }
            other => panic!(
                "expected Err(ProxyError::InvalidRequest) containing {expected_substring:?}, got \
                 {other:?}"
            ),
        }
    }

    #[test]
    fn test_is_websocket_upgrade_matrix() {
        type UpgradeCase = (
            &'static str,
            Option<&'static [u8]>,
            Option<&'static [u8]>,
            bool,
        );

        let cases: &[UpgradeCase] = &[
            (
                "standard upgrade headers",
                Some(b"websocket"),
                Some(b"Upgrade"),
                true,
            ),
            (
                "case-insensitive header values",
                Some(b"WebSocket"),
                Some(b"upgrade"),
                true,
            ),
            (
                "multiple comma-separated connection tokens",
                Some(b"WEBSOCKET"),
                Some(b"keep-alive, Upgrade"),
                true,
            ),
            (
                "whitespace around connection tokens",
                Some(b"websocket"),
                Some(b"keep-alive,  upgrade , close"),
                true,
            ),
            ("missing upgrade header", None, Some(b"Upgrade"), false),
            ("missing connection header", Some(b"websocket"), None, false),
            ("neither header present", None, None, false),
            (
                "non-websocket upgrade protocol",
                Some(b"h2c"),
                Some(b"Upgrade"),
                false,
            ),
            (
                "connection without upgrade token",
                Some(b"websocket"),
                Some(b"close"),
                false,
            ),
            (
                "connection token substring is not upgrade",
                Some(b"websocket"),
                Some(b"upgraded"),
                false,
            ),
            (
                "non-utf8 upgrade value",
                Some(b"websocket\xff"),
                Some(b"Upgrade"),
                false,
            ),
            (
                "non-utf8 connection value",
                Some(b"websocket"),
                Some(b"Upgrade\xff"),
                false,
            ),
        ];

        for (label, upgrade, connection, expected) in cases {
            let mut req = Request::builder()
                .method(Method::GET)
                .uri("http://localhost:3000/ws")
                .body(())
                .unwrap();
            if let Some(val) = upgrade {
                req.headers_mut()
                    .insert(UPGRADE, HeaderValue::from_bytes(val).unwrap());
            }
            if let Some(val) = connection {
                req.headers_mut()
                    .insert(CONNECTION, HeaderValue::from_bytes(val).unwrap());
            }
            assert_eq!(is_websocket_upgrade(&req), *expected, "case: {label}");
        }
    }

    #[test]
    fn test_validate_host_header_matrix() {
        let valid_hosts = [
            "localhost",
            "127.0.0.1",
            "localhost:0",
            "localhost:3000",
            "localhost:8080",
            "localhost:65535",
            "127.0.0.1:3000",
            "127.0.0.1:8080",
            "127.0.0.1:65535",
        ];
        for host in valid_hosts {
            assert!(
                validate_host_header(host).is_ok(),
                "expected valid host {host:?}"
            );
        }

        let invalid_hosts = [
            "",
            "example.com",
            "example.com:3000",
            "192.168.1.1:3000",
            "localhost.evil.com",
            "127.0.0.1.evil.com",
            "localhost:3000\r\nX-Injected: evil",
            "localhost:",
            "127.0.0.1:",
            "localhost:abc",
            "localhost:99999",
            "localhost:-1",
            "[::1]:3000",
        ];
        for host in invalid_hosts {
            assert_invalid_request(validate_host_header(host), "Invalid host header");
        }
    }

    #[test]
    fn test_validate_request_headers_matrix() {
        let valid_cases = [
            (Method::GET, "/api", "localhost:3000", None, None),
            (
                Method::POST,
                "http://localhost:3000/api",
                "localhost:3000",
                Some("100"),
                None,
            ),
            (
                Method::POST,
                "http://localhost:3000/api",
                "localhost:3000",
                None,
                Some("chunked"),
            ),
            (
                Method::GET,
                "http://127.0.0.1:3024/ws",
                "127.0.0.1:3024",
                None,
                None,
            ),
        ];

        for (method, uri, host, content_length, transfer_encoding) in valid_cases {
            let mut builder = Request::builder()
                .method(method)
                .uri(uri)
                .header(HOST, host);
            if let Some(cl) = content_length {
                builder = builder.header(CONTENT_LENGTH, cl);
            }
            if let Some(te) = transfer_encoding {
                builder = builder.header(TRANSFER_ENCODING, te);
            }
            let req = builder.body(()).unwrap();
            assert!(
                validate_request_headers(&req).is_ok(),
                "expected valid request for uri={uri:?} host={host:?}"
            );
        }

        // Conflicting Content-Length and Transfer-Encoding
        let conflicting = Request::builder()
            .method(Method::POST)
            .uri("http://localhost:3000/api")
            .header(HOST, "localhost:3000")
            .header(CONTENT_LENGTH, "100")
            .header(TRANSFER_ENCODING, "chunked")
            .body(())
            .unwrap();
        assert_invalid_request(validate_request_headers(&conflicting), "Conflicting");

        // Missing Host header
        let missing_host = Request::builder()
            .method(Method::GET)
            .uri("/api")
            .body(())
            .unwrap();
        assert_invalid_request(
            validate_request_headers(&missing_host),
            "Missing Host header",
        );

        // Duplicate Host headers
        let mut duplicate_host = Request::builder()
            .method(Method::GET)
            .uri("/api")
            .header(HOST, "localhost:3000")
            .body(())
            .unwrap();
        duplicate_host
            .headers_mut()
            .append(HOST, HeaderValue::from_static("127.0.0.1:3000"));
        assert_invalid_request(
            validate_request_headers(&duplicate_host),
            "Duplicate Host headers",
        );

        // Malformed non-UTF-8 Host header
        let mut malformed_host = Request::builder()
            .method(Method::GET)
            .uri("/api")
            .body(())
            .unwrap();
        malformed_host.headers_mut().insert(
            HOST,
            HeaderValue::from_bytes(b"localhost:3000\xff").unwrap(),
        );
        assert_invalid_request(
            validate_request_headers(&malformed_host),
            "Malformed Host header",
        );

        // Non-localhost Host header
        let non_localhost = Request::builder()
            .method(Method::GET)
            .uri("/api")
            .header(HOST, "example.com")
            .body(())
            .unwrap();
        assert_invalid_request(
            validate_request_headers(&non_localhost),
            "Invalid host header",
        );

        // URI authority does not match Host header
        for (uri, host) in [
            ("http://evil.com/api", "localhost:3000"),
            ("http://localhost:3001/api", "localhost:3000"),
        ] {
            let mismatched = Request::builder()
                .method(Method::GET)
                .uri(uri)
                .header(HOST, host)
                .body(())
                .unwrap();
            assert_invalid_request(
                validate_request_headers(&mismatched),
                "Request URI host does not match Host header",
            );
        }
    }

    #[test]
    fn test_prepare_forwarded_request_rewrites_uri_and_headers() {
        let cases = [
            (
                "/ws?token=1&x=2",
                "localhost:3024",
                3000u16,
                "127.0.0.1:12345",
                "http://localhost:3000/ws?token=1&x=2",
                "127.0.0.1",
            ),
            (
                "/api/test",
                "127.0.0.1:3024",
                3001u16,
                "[::1]:54321",
                "http://localhost:3001/api/test",
                "::1",
            ),
            (
                "http://localhost:3024/docs?q=search",
                "localhost:3024",
                4000u16,
                "127.0.0.1:40000",
                "http://localhost:4000/docs?q=search",
                "127.0.0.1",
            ),
            (
                "/",
                "localhost",
                3002u16,
                "127.0.0.1:9000",
                "http://localhost:3002/",
                "127.0.0.1",
            ),
        ];

        for (uri, host, target_port, remote, expected_uri, expected_ip) in cases {
            let remote_addr: SocketAddr = remote.parse().unwrap();
            let mut req = Request::builder()
                .uri(uri)
                .header(HOST, host)
                .header("X-Forwarded-For", "10.0.0.1")
                .header("X-Forwarded-Proto", "https")
                .header("X-Forwarded-Host", "spoofed.example.com")
                .header(UPGRADE, "websocket")
                .header(CONNECTION, "Upgrade")
                .header("X-Custom", "keep-me")
                .body(())
                .unwrap();

            prepare_forwarded_request(&mut req, target_port, remote_addr).unwrap();

            assert_eq!(req.uri().to_string(), expected_uri);
            assert_eq!(
                req.headers().get(HOST).and_then(|v| v.to_str().ok()),
                Some(format!("localhost:{target_port}")).as_deref()
            );
            assert_eq!(
                req.headers()
                    .get("X-Forwarded-Host")
                    .and_then(|v| v.to_str().ok()),
                Some(host)
            );
            assert_eq!(
                req.headers()
                    .get("X-Forwarded-For")
                    .and_then(|v| v.to_str().ok()),
                Some(expected_ip)
            );
            assert_eq!(
                req.headers()
                    .get("X-Forwarded-Proto")
                    .and_then(|v| v.to_str().ok()),
                Some("http")
            );
            assert_eq!(
                req.headers().get("X-Custom").and_then(|v| v.to_str().ok()),
                Some("keep-me")
            );
            assert!(is_websocket_upgrade(&req));
        }

        let remote_addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        let mut missing_host = Request::builder()
            .uri("http://localhost:3024/ws")
            .body(())
            .unwrap();
        let err = prepare_forwarded_request(&mut missing_host, 3000, remote_addr).unwrap_err();
        assert!(err.to_string().contains("Missing Host header"));

        let mut invalid_host = Request::builder()
            .uri("http://localhost:3024/ws")
            .header(HOST, "example.com:3024")
            .body(())
            .unwrap();
        let err = prepare_forwarded_request(&mut invalid_host, 3000, remote_addr).unwrap_err();
        assert!(err.to_string().contains("Invalid host header"));

        let mut duplicate_host = Request::builder()
            .uri("/ws")
            .header(HOST, "localhost:3024")
            .body(())
            .unwrap();
        duplicate_host
            .headers_mut()
            .append(HOST, HeaderValue::from_static("127.0.0.1:3024"));
        let err = prepare_forwarded_request(&mut duplicate_host, 3000, remote_addr).unwrap_err();
        assert!(err.to_string().contains("Duplicate Host headers"));
    }
}
