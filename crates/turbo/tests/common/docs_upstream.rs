#![allow(clippy::disallowed_methods)]

use std::{
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use rustls::{
    ServerConfig, StreamOwned,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};

/// The test CA trust anchor, named in `SSL_CERT_FILE` for the child binary.
pub(crate) const CA_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/docs_upstream/ca.pem"
);

const CERT: &[u8] = include_bytes!("../fixtures/docs_upstream/server.pem");
const KEY: &[u8] = include_bytes!("../fixtures/docs_upstream/server-key.pem");
const DOCS_ORIGINS: [&str; 2] = [
    "v2-7-5.turborepo.dev:443",
    "v2-7-5-canary-12.turborepo.dev:443",
];

/// A TLS-terminating CONNECT proxy that answers the versioned docs origins
/// with one fixed search response. Other origins receive a refusal so a test
/// observes every request the binary makes.
pub(crate) struct DocsUpstream {
    proxy: String,
    requests: Arc<AtomicUsize>,
    paths: Arc<Mutex<Vec<String>>>,
}

impl DocsUpstream {
    pub(crate) fn new(body: &'static str) -> Self {
        let tls = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from_pem_slice(CERT).unwrap()],
                PrivateKeyDer::from_pem_slice(KEY).unwrap(),
            )
            .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let paths = Arc::new(Mutex::new(Vec::new()));
        let counted = requests.clone();
        let recorded = paths.clone();
        // Detached: the accept loop ends with the test process.
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let (tls, counted, recorded) = (tls.clone(), counted.clone(), recorded.clone());
                thread::spawn(move || {
                    let _ = tunnel(client, tls, body, &counted, &recorded);
                });
            }
        });
        Self {
            proxy,
            requests,
            paths,
        }
    }

    pub(crate) fn proxy(&self) -> &str {
        &self.proxy
    }

    pub(crate) fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    pub(crate) fn paths(&self) -> Vec<String> {
        self.paths.lock().unwrap().clone()
    }
}

fn tunnel(
    mut client: TcpStream,
    tls: Arc<ServerConfig>,
    body: &'static str,
    requests: &AtomicUsize,
    paths: &Mutex<Vec<String>>,
) -> io::Result<()> {
    let head = String::from_utf8_lossy(&read_head(&mut client)?).into_owned();
    let target = head
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    if !head.starts_with("CONNECT ") || !DOCS_ORIGINS.contains(&target.as_str()) {
        return client.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
    }
    client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
    let session = rustls::ServerConnection::new(tls).map_err(io::Error::other)?;
    let mut stream = StreamOwned::new(session, client);
    let request = String::from_utf8_lossy(&read_head(&mut stream)?).into_owned();
    let path = request
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    paths.lock().unwrap().push(path);
    requests.fetch_add(1, Ordering::SeqCst);
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: \
         close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.conn.send_close_notify();
    stream.flush()
}

/// Bounded HTTP head read, byte by byte so nothing past the head is consumed.
fn read_head(stream: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 * 1024 || stream.read(&mut byte)? == 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        head.push(byte[0]);
    }
    Ok(head)
}
