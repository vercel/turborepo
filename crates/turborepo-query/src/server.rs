use std::{collections::HashMap, sync::Arc};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

use crate::{QueryRun, graphql};

const MAX_HEADER_LINE: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

struct Response {
    status: u16,
    content_type: Option<&'static str>,
    body: Vec<u8>,
    content_length: Option<usize>,
}

impl Response {
    fn content_length(&self) -> usize {
        self.content_length.unwrap_or(self.body.len())
    }
}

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

fn response(status: u16, content_type: Option<&'static str>, body: Vec<u8>) -> Response {
    Response {
        status,
        content_type,
        body,
        content_length: None,
    }
}

fn html_response(page: &str) -> Response {
    response(
        200,
        Some("text/html; charset=utf-8"),
        page.as_bytes().to_vec(),
    )
}

fn head_response(page: &str) -> Response {
    Response {
        status: 200,
        content_type: Some("text/html; charset=utf-8"),
        body: Vec::new(),
        content_length: Some(page.len()),
    }
}

fn json_response(body: Vec<u8>) -> Response {
    response(200, Some("application/json"), body)
}

fn parse_request(
    value: &serde_json::Value,
) -> Option<(String, Option<serde_json::Value>, Option<String>)> {
    let query = value.get("query")?.as_str()?.to_string();
    let variables = match value.get("variables") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => Some(value.clone()),
    };
    let operation_name = value
        .get("operationName")
        .and_then(|value| value.as_str())
        .map(str::to_string);
    Some((query, variables, operation_name))
}

async fn handle_graphql(
    body: Vec<u8>,
    content_type: Option<&str>,
    run: Arc<dyn QueryRun>,
) -> Response {
    let parsed: serde_json::Value = match content_type {
        Some("application/graphql") => {
            let Ok(query) = String::from_utf8(body) else {
                return response(400, None, Vec::new());
            };
            let response = graphql::execute(run, &query, None, None).await;
            return serialize_response(&response, false);
        }
        _ => match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(_) => return response(400, None, Vec::new()),
        },
    };
    match &parsed {
        serde_json::Value::Object(_) => {
            let Some((query, variables, operation_name)) = parse_request(&parsed) else {
                return response(400, None, Vec::new());
            };
            let response =
                graphql::execute(run, &query, variables, operation_name.as_deref()).await;
            serialize_response(&response, false)
        }
        serde_json::Value::Array(items) => {
            let Some(requests) = items.iter().map(parse_request).collect::<Option<Vec<_>>>() else {
                return response(400, None, Vec::new());
            };
            let mut responses = Vec::with_capacity(requests.len());
            for (query, variables, operation_name) in requests {
                responses.push(
                    graphql::execute(run.clone(), &query, variables, operation_name.as_deref())
                        .await,
                );
            }
            serialize_response(&serde_json::Value::Array(responses), true)
        }
        _ => response(400, None, Vec::new()),
    }
}

fn serialize_response(value: &serde_json::Value, _batch: bool) -> Response {
    match serde_json::to_vec(value) {
        Ok(body) => json_response(body),
        Err(_) => response(500, None, Vec::new()),
    }
}

async fn handle_request(
    method: &str,
    path: &str,
    headers: &HashMap<String, String>,
    body: Vec<u8>,
    run: Arc<dyn QueryRun>,
) -> Response {
    let allowed_host = headers
        .get("host")
        .map(String::as_str)
        .is_some_and(is_allowed_host);
    if !allowed_host {
        return response(403, None, Vec::new());
    }
    if path != "/" {
        return response(404, None, Vec::new());
    }
    match method {
        "GET" => html_response(crate::graphiql().await),
        "HEAD" => head_response(crate::graphiql().await),
        "POST" => {
            let content_type = headers
                .get("content-type")
                .map(|value| {
                    value
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase()
                })
                .filter(|value| value == "application/graphql");
            handle_graphql(body, content_type.as_deref(), run).await
        }
        _ => response(405, None, Vec::new()),
    }
}

pub async fn run_server(run: Arc<dyn QueryRun>) -> std::io::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:8000").await?;
    loop {
        let (stream, _) = listener.accept().await?;
        let run = run.clone();
        tokio::task::spawn(async move {
            let _ = handle_connection(stream, run).await;
        });
    }
}

async fn handle_connection(stream: TcpStream, run: Arc<dyn QueryRun>) -> std::io::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await? == 0 {
        return Ok(());
    }
    let request_line = request_line.trim_end_matches(['\r', '\n']);
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            break;
        }
        if line.len() > MAX_HEADER_LINE {
            let resp = response(400, None, Vec::new());
            write_response(&mut write_half, &resp).await?;
            return Ok(());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let chunked = headers
        .get("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
    let mut body = Vec::new();
    if chunked {
        loop {
            let mut size_line = String::new();
            if reader.read_line(&mut size_line).await? == 0 {
                break;
            }
            let size_text = size_line.trim().split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_text, 16).unwrap_or(0);
            if size == 0 {
                loop {
                    let mut trailing = String::new();
                    if reader.read_line(&mut trailing).await? == 0 || trailing.trim().is_empty() {
                        break;
                    }
                }
                break;
            }
            if body.len() + size > MAX_BODY_BYTES {
                let resp = response(413, None, Vec::new());
                write_response(&mut write_half, &resp).await?;
                return Ok(());
            }
            let start = body.len();
            body.resize(start + size, 0);
            reader.read_exact(&mut body[start..]).await?;
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf).await;
        }
    } else if let Some(length) = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
    {
        if length > MAX_BODY_BYTES {
            let resp = response(413, None, Vec::new());
            write_response(&mut write_half, &resp).await?;
            return Ok(());
        }
        if length > 0 {
            body.resize(length, 0);
            reader.read_exact(&mut body).await?;
        }
    }

    let path = target.split('?').next().unwrap_or("/");
    let response = handle_request(&method, path, &headers, body, run).await;
    write_response(&mut write_half, &response).await
}

async fn write_response(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    response: &Response,
) -> std::io::Result<()> {
    let reason = match response.status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status,
        reason,
        response.content_length()
    );
    if let Some(content_type) = response.content_type {
        head.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    head.push_str("\r\n");
    writer.write_all(head.as_bytes()).await?;
    writer.write_all(&response.body).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::{head_response, html_response, is_allowed_host};

    #[tokio::test]
    async fn serves_pinned_graphiql_page() {
        let response = html_response(crate::graphiql().await);
        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, Some("text/html; charset=utf-8"));
        let page = String::from_utf8(response.body).expect("page is utf-8");
        assert!(page.contains("graphiql@5.0.0-rc.1/graphiql.min.js"));
        assert!(page.contains("graphiql@5.0.0-rc.1/graphiql.min.css"));
        assert!(page.contains("url: createUrl('/')"));
    }

    #[tokio::test]
    async fn head_response_advertises_page_length() {
        let page = crate::graphiql().await;
        let response = head_response(page);
        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, Some("text/html; charset=utf-8"));
        assert!(response.body.is_empty());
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
