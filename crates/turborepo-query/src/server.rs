use std::{convert::Infallible, sync::Arc};

use async_graphql::{EmptyMutation, EmptySubscription, ParseRequestError, Schema};
use http_body_util::{BodyExt, Full};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderValue},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

use crate::{QueryRun, RepositoryQuery};

type RepositorySchema = Schema<RepositoryQuery, EmptyMutation, EmptySubscription>;

fn is_allowed_host(host: &str) -> bool {
    let host = match host.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') && port.chars().all(|c| c.is_ascii_digit()) => {
            host
        }
        Some(_) => return false,
        None => host,
    };

    matches!(host, "127.0.0.1" | "localhost")
}

fn response(
    status: StatusCode,
    content_type: Option<&'static str>,
    body: impl Into<Bytes>,
) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(body.into()));
    *response.status_mut() = status;
    if let Some(content_type) = content_type {
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    }
    response
}

fn html_response(page: &'static str) -> Response<Full<Bytes>> {
    response(StatusCode::OK, Some("text/html; charset=utf-8"), page)
}

fn head_response(page: &'static str) -> Response<Full<Bytes>> {
    let mut response = response(
        StatusCode::OK,
        Some("text/html; charset=utf-8"),
        Bytes::new(),
    );
    if let Ok(length) = HeaderValue::from_str(&page.len().to_string()) {
        response.headers_mut().insert(CONTENT_LENGTH, length);
    }
    response
}

fn rejection_response(error: ParseRequestError) -> Response<Full<Bytes>> {
    match error {
        ParseRequestError::PayloadTooLarge => {
            response(StatusCode::PAYLOAD_TOO_LARGE, None, Bytes::new())
        }
        bad_request => {
            let body = format!("{bad_request:?}");
            response(StatusCode::BAD_REQUEST, None, body)
        }
    }
}

fn graphql_response(batch: async_graphql::BatchResponse) -> Response<Full<Bytes>> {
    let is_ok = batch.is_ok();
    let cache_control = batch.cache_control().value();
    let http_headers = batch.http_headers();
    let Ok(body) = serde_json::to_string(&batch) else {
        return response(StatusCode::INTERNAL_SERVER_ERROR, None, Bytes::new());
    };
    let mut http_response = response(StatusCode::OK, Some("application/json"), body);
    if is_ok
        && let Some(cache_control) = cache_control
        && let Ok(value) = HeaderValue::from_str(&cache_control)
    {
        http_response.headers_mut().insert(CACHE_CONTROL, value);
    }
    http_response.headers_mut().extend(http_headers);
    http_response
}

async fn handle_graphql(req: Request<Incoming>, schema: RepositorySchema) -> Response<Full<Bytes>> {
    let content_type = req
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(ToString::to_string);

    let body = match req.into_body().collect().await {
        Ok(body) => body.to_bytes(),
        Err(error) => {
            return rejection_response(ParseRequestError::Io(std::io::Error::other(
                error.to_string(),
            )));
        }
    };
    let reader = async_graphql::futures_util::io::Cursor::new(body);

    match async_graphql::http::receive_batch_body(
        content_type,
        reader,
        async_graphql::http::MultipartOptions::default(),
    )
    .await
    {
        Ok(request) => graphql_response(schema.execute_batch(request).await),
        Err(error) => rejection_response(error),
    }
}

async fn handle_request(req: Request<Incoming>, schema: RepositorySchema) -> Response<Full<Bytes>> {
    let allowed_host = req
        .headers()
        .get(HOST)
        .and_then(|host| host.to_str().ok())
        .is_some_and(is_allowed_host);
    if !allowed_host {
        return response(StatusCode::FORBIDDEN, None, Bytes::new());
    }

    if req.uri().path() != "/" {
        return response(StatusCode::NOT_FOUND, None, Bytes::new());
    }

    match req.method().clone() {
        Method::GET => html_response(crate::graphiql().await),
        Method::HEAD => head_response(crate::graphiql().await),
        Method::POST => handle_graphql(req, schema).await,
        _ => response(StatusCode::METHOD_NOT_ALLOWED, None, Bytes::new()),
    }
}

pub async fn run_server(run: Arc<dyn QueryRun>) -> std::io::Result<()> {
    let schema = Schema::new(RepositoryQuery::new(run), EmptyMutation, EmptySubscription);
    let listener = TcpListener::bind("127.0.0.1:8000").await?;

    loop {
        let (stream, _) = listener.accept().await?;
        let schema = schema.clone();
        tokio::task::spawn(async move {
            let service = service_fn(move |req| {
                let schema = schema.clone();
                async move { Ok::<_, Infallible>(handle_request(req, schema).await) }
            });
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;
    use hyper::header::{CONTENT_LENGTH, CONTENT_TYPE};

    use super::{head_response, html_response, is_allowed_host};

    #[tokio::test]
    async fn serves_pinned_graphiql_page() {
        let response = html_response(crate::graphiql().await);
        assert_eq!(response.headers()[CONTENT_TYPE], "text/html; charset=utf-8");
        let body = response
            .into_body()
            .collect()
            .await
            .expect("collect body")
            .to_bytes();
        let page = String::from_utf8_lossy(&body);
        assert!(page.contains("graphiql@5.0.0-rc.1/graphiql.min.js"));
        assert!(page.contains("graphiql@5.0.0-rc.1/graphiql.min.css"));
        assert!(page.contains("url: createUrl('/')"));
    }

    #[tokio::test]
    async fn head_response_advertises_page_length() {
        let page = crate::graphiql().await;
        let response = head_response(page);
        assert_eq!(response.headers()[CONTENT_TYPE], "text/html; charset=utf-8");
        assert_eq!(
            response.headers()[CONTENT_LENGTH]
                .to_str()
                .expect("length header"),
            page.len().to_string()
        );
    }

    #[test]
    fn allows_localhost_hosts() {
        assert!(is_allowed_host("127.0.0.1:8000"));
        assert!(is_allowed_host("localhost:8000"));
    }

    #[test]
    fn rejects_non_localhost_hosts() {
        assert!(!is_allowed_host("example.com:8000"));
        assert!(!is_allowed_host("localhost.example.com:8000"));
        assert!(!is_allowed_host("127.0.0.1:8000:extra"));
        assert!(!is_allowed_host("127.0.0.1:not-a-port"));
    }
}
