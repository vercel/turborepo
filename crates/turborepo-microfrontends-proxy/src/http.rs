use std::net::SocketAddr;

use http_body_util::{BodyExt, Empty, Full, combinators::BoxBody};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
};
use hyper_util::client::legacy::Client;
use tracing::{debug, error, warn};

use crate::{
    ProxyError, error::ErrorPage, headers::prepare_forwarded_request, http_router::RouteMatch,
    ports::validate_port,
};

pub(crate) type BoxedBody = BoxBody<Bytes, Box<dyn std::error::Error + Send + Sync>>;
pub(crate) type HttpClient = Client<hyper_util::client::legacy::connect::HttpConnector, Incoming>;

pub(crate) async fn handle_http_request(
    req: Request<Incoming>,
    route_match: RouteMatch,
    path: String,
    remote_addr: SocketAddr,
    http_client: HttpClient,
) -> Result<Response<BoxedBody>, ProxyError> {
    let result = forward_request(
        req,
        &route_match.app_name,
        route_match.port,
        remote_addr,
        http_client.clone(),
    )
    .await;

    handle_forward_result(result, path, route_match, remote_addr, http_client, "HTTP").await
}

pub(crate) async fn forward_request(
    mut req: Request<Incoming>,
    app_name: &str,
    port: u16,
    remote_addr: SocketAddr,
    http_client: HttpClient,
) -> Result<Response<Incoming>, Box<dyn std::error::Error + Send + Sync>> {
    validate_port(port).map_err(|e| {
        warn!(
            "Port validation failed for {} (port {}): {}",
            app_name, port, e
        );
        Box::new(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("Port validation failed: {e}"),
        )) as Box<dyn std::error::Error + Send + Sync>
    })?;

    prepare_forwarded_request(&mut req, port, remote_addr)?;

    let response = http_client.request(req).await?;

    debug!("Response from {}: {}", app_name, response.status());

    Ok(response)
}

pub(crate) async fn handle_forward_result(
    result: Result<Response<Incoming>, Box<dyn std::error::Error + Send + Sync>>,
    path: String,
    route_match: RouteMatch,
    remote_addr: SocketAddr,
    http_client: HttpClient,
    request_type: &str,
) -> Result<Response<BoxedBody>, ProxyError> {
    match result {
        Ok(response) => {
            debug!(
                "Forwarding {} response from {} with status {} to client {}",
                request_type,
                route_match.app_name,
                response.status(),
                remote_addr.ip()
            );
            convert_response_to_boxed_body(response, &route_match.app_name)
        }
        Err(e) => {
            debug!(
                "Failed to {} forward request to {}: {}",
                request_type.to_lowercase(),
                route_match.app_name,
                e
            );

            if let Some(fallback_url) = &route_match.fallback {
                match try_fallback(
                    &path,
                    fallback_url,
                    remote_addr,
                    http_client,
                    &route_match.app_name,
                )
                .await
                {
                    Ok(response) => return Ok(response),
                    Err(fallback_error) => {
                        warn!(
                            "Fallback URL {} also failed for {}: {}",
                            fallback_url, route_match.app_name, fallback_error
                        );
                    }
                }
            }

            build_error_response(path, &route_match.app_name, route_match.port)
        }
    }
}

pub(crate) fn convert_response_to_boxed_body(
    response: Response<Incoming>,
    app_name: &str,
) -> Result<Response<BoxedBody>, ProxyError> {
    let app_name = app_name.to_string();
    let (parts, body) = response.into_parts();
    let boxed_body = body
        .map_err(move |e| {
            error!("Error reading body from upstream {}: {}", app_name, e);
            Box::new(e) as Box<dyn std::error::Error + Send + Sync>
        })
        .boxed();
    Ok(Response::from_parts(parts, boxed_body))
}

pub(crate) fn build_error_response(
    path: String,
    app_name: &str,
    port: u16,
) -> Result<Response<BoxedBody>, ProxyError> {
    let error_page = ErrorPage::new(path, app_name.to_string(), port);

    let html = error_page.to_html();
    let response = Response::builder()
        .status(StatusCode::BAD_GATEWAY)
        .header("Content-Type", "text/html; charset=utf-8")
        .body(
            Full::new(Bytes::from(html))
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)
                .boxed(),
        )
        .map_err(ProxyError::Http)?;

    Ok(response)
}

async fn try_fallback(
    path: &str,
    fallback_base_url: &str,
    remote_addr: SocketAddr,
    _http_client: HttpClient,
    app_name: &str,
) -> Result<Response<BoxedBody>, Box<dyn std::error::Error + Send + Sync>> {
    let fallback_url = normalize_fallback_url(fallback_base_url, path)?;

    debug!(
        "Attempting fallback for {} to URL: {}",
        app_name, fallback_url
    );

    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_native_roots()?
        .https_or_http()
        .enable_http1()
        .build();

    let client: Client<_, Empty<Bytes>> =
        Client::builder(hyper_util::rt::TokioExecutor::new()).build(https);

    let req = Request::builder()
        .uri(&fallback_url)
        .header("X-Forwarded-For", remote_addr.ip().to_string())
        .header("X-Forwarded-Proto", "http")
        .body(Empty::<Bytes>::new())?;

    let response = client.request(req).await?;

    debug!(
        "Fallback response for {} status: {}",
        app_name,
        response.status()
    );

    convert_response_to_boxed_body(response, app_name).map_err(|e| Box::new(e) as Box<_>)
}

fn normalize_fallback_url(
    fallback_base: &str,
    path: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let base = if fallback_base.starts_with("http://") || fallback_base.starts_with("https://") {
        fallback_base.to_string()
    } else {
        format!("https://{fallback_base}")
    };

    let base_url = url::Url::parse(&base).map_err(|e| format!("Invalid fallback base URL: {e}"))?;

    let original_host = base_url
        .host()
        .ok_or("Fallback base URL must have a host")?;

    let normalized_path = if path.is_empty() { "/" } else { path };

    let final_url = base_url
        .join(normalized_path)
        .map_err(|e| format!("Invalid path for fallback URL: {e}"))?;

    let final_host = final_url.host().ok_or("Final URL must have a host")?;
    if final_host != original_host {
        return Err("Path must not change the fallback host".into());
    }
    if final_url.scheme() != base_url.scheme() {
        return Err("Path must not change the fallback scheme".into());
    }
    if final_url.port_or_known_default() != base_url.port_or_known_default() {
        return Err("Path must not change the fallback port".into());
    }

    Ok(final_url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_fallback_url_valid_and_normalized_paths() {
        let cases = [
            ("example.com", "/docs", "https://example.com/docs"),
            (
                "https://example.com",
                "/api/test",
                "https://example.com/api/test",
            ),
            ("http://localhost:8080", "/", "http://localhost:8080/"),
            ("example.com/", "/path", "https://example.com/path"),
            ("example.com", "", "https://example.com/"),
            (
                "example.com",
                "/docs/../etc/passwd",
                "https://example.com/etc/passwd",
            ),
            (
                "example.com/app/api",
                "/../../../etc/passwd",
                "https://example.com/etc/passwd",
            ),
            (
                "https://example.com/base",
                "/../../test",
                "https://example.com/test",
            ),
            (
                "example.com",
                "/docs/%2e%2e/etc/passwd",
                "https://example.com/etc/passwd",
            ),
            (
                "example.com",
                "/path/./with/./dots",
                "https://example.com/path/with/dots",
            ),
            (
                "https://example.com/base",
                "/new/path",
                "https://example.com/new/path",
            ),
            (
                "https://example.com/base/",
                "/new/path",
                "https://example.com/new/path",
            ),
            (
                "http://localhost",
                "//localhost:80/docs",
                "http://localhost/docs",
            ),
            (
                "https://example.com",
                "//example.com:443/docs",
                "https://example.com/docs",
            ),
        ];

        for (base, path, expected) in cases {
            let actual = normalize_fallback_url(base, path)
                .unwrap_or_else(|e| panic!("failed for base={base:?} path={path:?}: {e}"));
            assert_eq!(actual, expected, "base={base:?} path={path:?}");
        }
    }

    #[test]
    fn test_normalize_fallback_url_rejects_host_scheme_and_port_changes() {
        let cases = [
            (
                "example.com",
                "https://evil.com/attack",
                "Path must not change the fallback host",
            ),
            (
                "example.com",
                "//evil.com/attack",
                "Path must not change the fallback host",
            ),
            (
                "http://localhost:8080",
                "//localhost:3001/secret",
                "Path must not change the fallback port",
            ),
            (
                "https://example.com",
                "//example.com:8443/attack",
                "Path must not change the fallback port",
            ),
            (
                "https://example.com",
                "http://example.com/attack",
                "Path must not change the fallback scheme",
            ),
        ];

        for (base, path, expected_err) in cases {
            let err = normalize_fallback_url(base, path)
                .expect_err(&format!("expected error for base={base:?} path={path:?}"));
            assert!(
                err.to_string().contains(expected_err),
                "expected error containing {expected_err:?} for base={base:?} path={path:?}, got \
                 {err}"
            );
        }
    }
}
