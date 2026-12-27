//! Loopback TLS fixtures for the tests of crates that build a client here.
//!
//! A caller's test proves the client it asks for trusts a chain whose issuer is
//! P-521, which a bare `ring` provider cannot verify. The trust anchor arrives
//! through `SSL_CERT_FILE`, which is process-wide, so the requesting half runs
//! in a child process of the calling test binary.

use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    process::{Command, Output},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use rustls::{
    ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};

/// The P-521 CA that signs [`Loopback`]'s leaf, as a path a child process can
/// name in `SSL_CERT_FILE`.
pub const P521_CA_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/p521-ca.pem");

const P521_SERVER: &[u8] = include_bytes!("../tests/fixtures/p521-server.pem");
const SERVER_KEY: &[u8] = include_bytes!("../tests/fixtures/server-key.pem");

/// A loopback HTTPS server that answers every request with one fixed body and
/// counts the requests it saw.
pub struct Loopback {
    addr: SocketAddr,
    requests: Arc<AtomicUsize>,
}

impl Loopback {
    /// Serves `body` over TLS with the leaf the P-521 fixture CA signs.
    pub fn serve_p521(body: &'static str) -> io::Result<Self> {
        let certificate = CertificateDer::from_pem_slice(P521_SERVER).map_err(io::Error::other)?;
        let key = PrivateKeyDer::from_pem_slice(SERVER_KEY).map_err(io::Error::other)?;
        // The fixture's server key is P-256, so the handshake needs no P-521
        // signing. Only the chain's signature does, and that is the client's
        // provider to get right.
        let config = Arc::new(
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .map_err(io::Error::other)?
                .with_no_client_auth()
                .with_single_cert(vec![certificate], key)
                .map_err(io::Error::other)?,
        );
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let requests = Arc::new(AtomicUsize::new(0));
        let counted = requests.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                counted.fetch_add(1, Ordering::SeqCst);
                let _ = answer(&config, stream, body);
            }
        });
        Ok(Self { addr, requests })
    }

    /// The server's own address, for a caller that appends the path it wants.
    pub fn origin(&self) -> String {
        format!("https://{}", self.addr)
    }

    /// A URL on the loopback server.
    pub fn https_url(&self, path: &str) -> String {
        format!("{}{path}", self.origin())
    }

    /// How many requests reached the server.
    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

fn answer(config: &Arc<ServerConfig>, stream: TcpStream, body: &str) -> io::Result<()> {
    let connection = ServerConnection::new(config.clone()).map_err(io::Error::other)?;
    let mut stream = StreamOwned::new(connection, stream);
    let mut head = Vec::new();
    let mut buffer = [0; 1024];
    while head.len() < 8192 {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        head.extend_from_slice(&buffer[..read]);
        if head.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: \
         close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

/// Runs `test`, named as the suite names it, in a child process of the current
/// test binary with `env` set. Ambient proxy and certificate variables are
/// dropped first, so the child sees only what it is given.
pub fn run_child(test: &str, env: &[(&str, &str)]) -> io::Result<Output> {
    let mut command = Command::new(std::env::current_exe()?);
    command.args(["--exact", test, "--nocapture"]);
    for name in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ] {
        command.env_remove(name);
    }
    command.envs(env.iter().copied());
    command.output()
}

/// Fails with the child's own output when it did not run, or did not pass.
pub fn assert_passed(output: &Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "child failed: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // A renamed child would match nothing and still exit successfully.
    assert!(stdout.contains("1 passed"), "child ran no test: {stdout}");
}
