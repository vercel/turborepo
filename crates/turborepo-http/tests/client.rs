//! Loopback fixtures: a client built by the factory is checked against a local
//! server, and the certificate policy runs in a child process so that no test
//! reads another test's environment.
#![allow(clippy::disallowed_methods)]

use std::{
    error::Error,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
#[cfg(feature = "rustls-tls")]
use tokio::process::Command;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};
use tokio_rustls::TlsAcceptor;
#[cfg(feature = "rustls-tls")]
use turborepo_http::Certificates;
use turborepo_http::{ClientConfig, Redirects};

#[cfg(feature = "rustls-tls")]
const P521_SERVER: &[u8] = include_bytes!("fixtures/p521-server.pem");
#[cfg(feature = "rustls-tls")]
const P521_CA_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/p521-ca.pem");
/// A PEM block whose DER is one truncated byte.
#[cfg(feature = "rustls-tls")]
const INVALID_DER_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/invalid-der.pem"
);
const KEY: &[u8] = include_bytes!("fixtures/server-key.pem");

type TestResult = Result<(), Box<dyn Error>>;

trait Socket: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Socket for T {}

struct Local {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<io::Result<()>>,
}

impl Local {
    /// Answers every request with `respond`, over TLS when `certificate` is
    /// given, and records the request heads it saw.
    async fn listen(
        certificate: Option<&[u8]>,
        respond: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let acceptor = match certificate {
            Some(pem) => {
                let config = rustls::ServerConfig::builder_with_provider(Arc::new(
                    rustls::crypto::aws_lc_rs::default_provider(),
                ))
                .with_safe_default_protocol_versions()
                .map_err(io::Error::other)?
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from_pem_slice(pem).map_err(io::Error::other)?],
                    PrivateKeyDer::from_pem_slice(KEY).map_err(io::Error::other)?,
                )
                .map_err(io::Error::other)?;
                Some(TlsAcceptor::from(Arc::new(config)))
            }
            None => None,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let respond = Arc::new(respond);
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await?;
                let mut stream: Box<dyn Socket> = match &acceptor {
                    Some(acceptor) => match acceptor.accept(stream).await {
                        Ok(stream) => Box::new(stream),
                        Err(_) => continue,
                    },
                    None => Box::new(stream),
                };
                let request = read_headers(&mut stream).await?;
                recorded
                    .lock()
                    .map_err(|_| io::Error::other("poisoned fixture"))?
                    .push(request.clone());
                let _ = stream.write_all(respond(&request).as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        Ok(Self {
            addr,
            requests,
            task,
        })
    }

    #[cfg(feature = "rustls-tls")]
    fn https_url(&self) -> String {
        format!("https://localhost:{}/artifact", self.addr.port())
    }

    fn requests(&self) -> Result<Vec<String>, Box<dyn Error>> {
        Ok(self
            .requests
            .lock()
            .map_err(|_| "poisoned fixture")?
            .clone())
    }
}

impl Drop for Local {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_headers(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<String> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 1024];
    while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut buffer).await?;
        if n == 0 || bytes.len() + n > 8192 {
            return Err(io::Error::other("incomplete/oversized fixture headers"));
        }
        bytes.extend_from_slice(&buffer[..n]);
    }
    String::from_utf8(bytes).map_err(io::Error::other)
}

#[tokio::test]
async fn redirect_policy_decides_how_far_a_client_follows() -> TestResult {
    let origin = Local::listen(None, |request| {
        if request.starts_with("GET /source ") {
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: /destination\r\ncontent-length: \
             0\r\nconnection: close\r\n\r\n"
                .to_owned()
        } else {
            "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok".to_owned()
        }
    })
    .await?;
    let source = format!("http://{}/source", origin.addr);

    let following = ClientConfig::default().build()?;
    assert_eq!(following.get(&source).send().await?.status(), 200);
    assert_eq!(origin.requests()?.len(), 2);

    let refusing = ClientConfig {
        redirects: Redirects::Refuse,
        ..ClientConfig::default()
    }
    .build()?;
    assert_eq!(refusing.get(&source).send().await?.status(), 307);
    assert_eq!(origin.requests()?.len(), 3);
    Ok(())
}

#[tokio::test]
async fn the_configured_timeout_ends_a_stalled_request() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let stalling = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(stream);
        Ok::<_, io::Error>(())
    });

    let bounded = ClientConfig {
        timeout: Some(Duration::from_millis(50)),
        ..ClientConfig::default()
    }
    .build()?;
    let error = bounded
        .get(format!("http://{addr}/"))
        .send()
        .await
        .err()
        .ok_or("a stalled response must exceed the configured timeout")?;
    assert!(error.is_timeout(), "{error}");
    stalling.abort();
    Ok(())
}

/// The bundled policy trusts the roots named by `SSL_CERT_FILE`, and the
/// process provider can verify the P-521 chain those roots sign. Both run in a
/// child process: the parent owns the server, and the child owns the
/// environment the client reads.
#[cfg(feature = "rustls-tls")]
#[tokio::test]
async fn bundled_certificates_trust_the_roots_in_ssl_cert_file() -> TestResult {
    let Ok(url) = std::env::var("TURBO_HTTP_TEST_URL") else {
        let origin = Local::listen(Some(P521_SERVER), |_| {
            "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok".to_owned()
        })
        .await?;
        for (name, ssl_cert_file, expected) in [
            ("trusted", Some(P521_CA_PATH), "success"),
            ("untrusted", None, "rejected"),
        ] {
            let mut command = Command::new(std::env::current_exe()?);
            command
                .args([
                    "--exact",
                    "bundled_certificates_trust_the_roots_in_ssl_cert_file",
                    "--nocapture",
                ])
                .env("TURBO_HTTP_TEST_URL", origin.https_url())
                .env("TURBO_HTTP_TEST_EXPECTED", expected)
                .env("NO_PROXY", "localhost")
                .env_remove("HTTPS_PROXY")
                .env_remove("https_proxy")
                .env_remove("SSL_CERT_DIR");
            match ssl_cert_file {
                Some(path) => command.env("SSL_CERT_FILE", path),
                None => command.env_remove("SSL_CERT_FILE"),
            };
            assert!(
                command.status().await?.success(),
                "the {name} client answered something other than {expected}"
            );
        }
        assert_eq!(origin.requests()?.len(), 1);
        return Ok(());
    };

    let expected = std::env::var("TURBO_HTTP_TEST_EXPECTED")?;
    let client = ClientConfig {
        certificates: Certificates::Bundled,
        ..ClientConfig::default()
    }
    .build()?;
    let response = client.get(&url).send().await;
    match (response, expected.as_str()) {
        (Ok(response), "success") => assert_eq!(response.status(), 200),
        (Err(error), "rejected") => assert!(
            error.is_connect() || error.is_request(),
            "an unknown issuer must fail before any response: {error}"
        ),
        (response, expected) => {
            return Err(format!(
                "expected {expected}, got {:?}",
                response.map(|response| response.status())
            )
            .into());
        }
    }
    Ok(())
}

/// A root named by the environment that cannot be used is left out instead of
/// failing the whole client, and it is not a trust anchor either. One
/// malformed file in `SSL_CERT_FILE` must not stop every download and cache
/// request from starting.
#[cfg(feature = "rustls-tls")]
#[tokio::test]
async fn a_malformed_root_in_the_environment_is_left_out() -> TestResult {
    let Ok(url) = std::env::var("TURBO_HTTP_TEST_URL") else {
        let origin = Local::listen(Some(P521_SERVER), |_| {
            "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok".to_owned()
        })
        .await?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args([
                "--exact",
                "a_malformed_root_in_the_environment_is_left_out",
                "--nocapture",
            ])
            .env("TURBO_HTTP_TEST_URL", origin.https_url())
            .env("SSL_CERT_FILE", INVALID_DER_PATH)
            .env("NO_PROXY", "localhost")
            .env_remove("SSL_CERT_DIR")
            .env_remove("HTTPS_PROXY")
            .env_remove("https_proxy");
        assert!(
            command.status().await?.success(),
            "the client must build, and still refuse the unknown issuer"
        );
        assert!(origin.requests()?.is_empty());
        return Ok(());
    };

    let client = ClientConfig {
        certificates: Certificates::Bundled,
        ..ClientConfig::default()
    }
    .build()?;
    let error = client
        .get(&url)
        .send()
        .await
        .err()
        .ok_or("a malformed root is not a trust anchor")?;
    assert!(error.is_connect() || error.is_request(), "{error}");
    Ok(())
}
