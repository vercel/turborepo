use std::sync::Arc;

use async_graphql::{EmptyMutation, EmptySubscription, ParseRequestError, Schema};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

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

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
    headers: Vec<(String, String)>,
    content_length: Option<usize>,
}

impl HttpResponse {
    fn content_length(&self) -> usize {
        self.content_length.unwrap_or(self.body.len())
    }

    fn reason(&self) -> &'static str {
        match self.status {
            200 => "OK",
            400 => "Bad Request",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            413 => "Payload Too Large",
            500 => "Internal Server Error",
            _ => "Unknown",
        }
    }
}

fn response(
    status: u16,
    content_type: Option<&'static str>,
    body: impl Into<Vec<u8>>,
) -> HttpResponse {
    let mut headers = Vec::new();
    if let Some(content_type) = content_type {
        headers.push(("content-type".to_string(), content_type.to_string()));
    }
    HttpResponse {
        status,
        body: body.into(),
        headers,
        content_length: None,
    }
}

fn html_response(page: &'static str) -> HttpResponse {
    response(200, Some("text/html; charset=utf-8"), page)
}

fn head_response(page: &'static str) -> HttpResponse {
    let mut response = response(200, Some("text/html; charset=utf-8"), Vec::new());
    response.content_length = Some(page.len());
    response
}

fn rejection_response(error: ParseRequestError) -> HttpResponse {
    match error {
        ParseRequestError::PayloadTooLarge => response(413, None, Vec::new()),
        bad_request => {
            let body = format!("{bad_request:?}");
            response(400, None, body)
        }
    }
}

fn graphql_response(batch: async_graphql::BatchResponse) -> HttpResponse {
    let is_ok = batch.is_ok();
    let cache_control = batch.cache_control().value();
    let http_headers = batch.http_headers();
    let Ok(body) = serde_json::to_string(&batch) else {
        return response(500, None, Vec::new());
    };
    let mut http_response = response(200, Some("application/json"), body);
    if is_ok
        && let Some(cache_control) = cache_control
        && !cache_control.contains(['\r', '\n'])
    {
        http_response
            .headers
            .push(("cache-control".to_string(), cache_control));
    }
    for (name, value) in http_headers.iter() {
        if let Ok(value) = value.to_str()
            && !value.contains(['\r', '\n'])
        {
            http_response
                .headers
                .push((name.as_str().to_string(), value.to_string()));
        }
    }
    http_response
}

async fn handle_graphql(body: &[u8], schema: RepositorySchema) -> HttpResponse {
    match serde_json::from_slice::<async_graphql::BatchRequest>(body) {
        Ok(request) => graphql_response(schema.execute_batch(request).await),
        Err(error) => rejection_response(ParseRequestError::InvalidRequest(Box::new(error))),
    }
}

struct HttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

async fn handle_request(req: HttpRequest, schema: RepositorySchema) -> HttpResponse {
    let allowed_host = req.header("host").is_some_and(is_allowed_host);
    if !allowed_host {
        return response(403, None, Vec::new());
    }

    if req.path != "/" {
        return response(404, None, Vec::new());
    }

    match req.method.as_str() {
        "GET" => html_response(crate::graphiql().await),
        "HEAD" => head_response(crate::graphiql().await),
        "POST" => handle_graphql(&req.body, schema).await,
        _ => response(405, None, Vec::new()),
    }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn read_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    const MAX_HEADER_BYTES: usize = 64 * 1024;
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(end) = find_header_end(&buffer) {
            break end;
        }
        if buffer.len() > MAX_HEADER_BYTES {
            return None;
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    };

    let head = std::str::from_utf8(&buffer[..header_end]).ok()?;
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let method = request_line.next()?.to_string();
    let target = request_line.next()?;
    let path = target.split('?').next().unwrap_or(target).to_string();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }

    let content_length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buffer.split_off(header_end + 4);
    while body.len() < content_length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);

    Some(HttpRequest {
        method,
        path,
        headers,
        body,
    })
}

async fn write_response(stream: &mut TcpStream, response: HttpResponse) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", response.status, response.reason());
    for (name, value) in &response.headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str(&format!(
        "content-length: {}\r\n",
        response.content_length()
    ));
    head.push_str("connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !response.body.is_empty() {
        stream.write_all(&response.body).await?;
    }
    stream.flush().await
}

pub async fn run_server(run: Arc<dyn QueryRun>) -> std::io::Result<()> {
    let schema = Schema::new(RepositoryQuery::new(run), EmptyMutation, EmptySubscription);
    let listener = TcpListener::bind("127.0.0.1:8000").await?;

    loop {
        let (mut stream, _) = listener.accept().await?;
        let schema = schema.clone();
        tokio::task::spawn(async move {
            let Some(req) = read_request(&mut stream).await else {
                return;
            };
            let response = handle_request(req, schema).await;
            let _ = write_response(&mut stream, response).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{HttpResponse, head_response, html_response, is_allowed_host};

    fn header<'a>(response: &'a HttpResponse, name: &str) -> Option<&'a str> {
        response
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    #[tokio::test]
    async fn serves_pinned_graphiql_page() {
        let response = html_response(crate::graphiql().await);
        assert_eq!(
            header(&response, "content-type"),
            Some("text/html; charset=utf-8")
        );
        let page = String::from_utf8_lossy(&response.body);
        assert!(page.contains("graphiql@5.0.0-rc.1/graphiql.min.js"));
        assert!(page.contains("graphiql@5.0.0-rc.1/graphiql.min.css"));
        assert!(page.contains("url: createUrl('/')"));
    }

    #[tokio::test]
    async fn head_response_advertises_page_length() {
        let page = crate::graphiql().await;
        let response = head_response(page);
        assert_eq!(
            header(&response, "content-type"),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(response.content_length(), page.len());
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
