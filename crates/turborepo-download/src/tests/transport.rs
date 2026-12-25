//! Loopback-only TLS/proxy fixtures. Environment tests run in child processes:
//! no process-global env mutation or dependency on the developer's proxy/CA.
use std::{io, net::SocketAddr, sync::Mutex};

use reqwest::redirect::Policy;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use tokio::{
    io::{AsyncRead, AsyncWrite, copy_bidirectional},
    net::TcpStream,
    process::Command,
};
use tokio_rustls::TlsAcceptor;

use super::*;

const CA: &[u8] = include_bytes!("fixtures/ca.pem");
const SERVER: &[u8] = include_bytes!("fixtures/server.pem");
const P521_SERVER: &[u8] = include_bytes!("fixtures/p521-server.pem");
const P521_CA_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/tests/fixtures/p521-ca.pem"
);
const EXPIRED: &[u8] = include_bytes!("fixtures/expired.pem");
const KEY: &[u8] = include_bytes!("fixtures/server-key.pem");
const PROXY_AUTH: &str = "HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: \
                          12\r\nConnection: close\r\n\r\nprivate-body";
const CA_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/tests/fixtures/ca.pem");
const INVALID_DER: &[u8] = include_bytes!("fixtures/invalid-der.pem");
const INVALID_DER_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/tests/fixtures/invalid-der.pem"
);

trait Socket: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Socket for T {}

struct Local {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<io::Result<()>>,
}

impl Local {
    async fn listen(
        certificate: Option<&[u8]>,
        tunnel: Option<SocketAddr>,
        response: impl AsRef<[u8]>,
    ) -> Result<Self, Box<dyn StdError>> {
        let acceptor = if let Some(certificate) = certificate {
            let config = rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from_pem_slice(certificate)?],
                PrivateKeyDer::from_pem_slice(KEY)?,
            )?;
            Some(TlsAcceptor::from(Arc::new(config)))
        } else {
            None
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let response = response.as_ref().to_owned();
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await?;
                let mut stream: Box<dyn Socket> = if let Some(acceptor) = &acceptor {
                    match acceptor.accept(stream).await {
                        Ok(stream) => Box::new(stream),
                        Err(_) => continue, // Untrusted/expired/hostname-negative cases.
                    }
                } else {
                    Box::new(stream)
                };
                let request = read_headers(&mut stream).await?;
                recorded
                    .lock()
                    .map_err(|_| io::Error::other("poisoned fixture"))?
                    .push(request.clone());
                if let Some(upstream) = tunnel {
                    // Never resolve or connect to the request's authority: this
                    // proxy can only tunnel to its preselected loopback fixture.
                    if !request.starts_with(&format!(
                        "CONNECT localhost:{} HTTP/1.1\r\n",
                        upstream.port()
                    )) {
                        return Err(io::Error::other("unexpected CONNECT target"));
                    }
                    let mut upstream = TcpStream::connect(upstream).await?;
                    stream
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await?;
                    let _ = copy_bidirectional(&mut stream, &mut upstream).await;
                } else {
                    let _ = stream.write_all(&response).await;
                }
                let _ = stream.shutdown().await;
            }
        });
        Ok(Self {
            addr,
            requests,
            task,
        })
    }

    fn http_origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn https_origin(&self) -> String {
        format!("https://localhost:{}", self.addr.port())
    }

    fn requests(&self) -> Result<Vec<String>, Box<dyn StdError>> {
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

fn assert_private(error: &Error) {
    let diagnostic = format!("{error} {error:?}");
    for private in [
        "http://",
        "https://",
        "localhost",
        "127.0.0.1",
        "private-query",
        "private-body",
        "private-proxy-user",
        "private-proxy-password",
        "private-ca-path",
        "private-certificate-host",
        "Turborepo download test CA",
    ] {
        assert!(
            !diagnostic.contains(private),
            "diagnostic leaked private data"
        );
    }
    assert!(StdError::source(error).is_none());
}

// Child-only entry point. The ordinary test run performs no work here.
#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn environment_child() -> TestResult {
    let Ok(url) = std::env::var("TURBO_DOWNLOAD_TEST_URL") else {
        return Ok(());
    };
    let parsed = Url::parse(&url)?;
    if !matches!(parsed.host_str(), Some("127.0.0.1" | "localhost")) {
        return Err("environment fixture must be loopback".into());
    }
    let origin = parsed.origin().ascii_serialization();
    let approved = if parsed.scheme() == "http" {
        ApprovedOrigin::loopback_http_for_tests(&origin)?
    } else {
        ApprovedOrigin::https(&origin)?
    };
    if std::env::var_os("TURBO_DOWNLOAD_TEST_BAD_NATIVE_ROOTS").is_some() {
        // Prove this fixture triggers reqwest's native-root build failure even
        // with webpki and an explicit valid custom CA. Injected trust must not
        // be silently replaced by a fresh default builder on failure.
        let builder = Client::builder()
            .use_rustls_tls()
            .tls_built_in_native_certs(true)
            .tls_built_in_webpki_certs(true)
            .add_root_certificate(reqwest::Certificate::from_pem(CA)?);
        let error = DownloadClient::with_http_builder(builder, [approved.clone()])
            .err()
            .ok_or("expected native-root client build failure")?;
        assert_eq!(error, Error::ClientBuild);
        assert_private(&error);
        let denied = DownloadClient::new([])?;
        assert_eq!(
            denied.read_metadata(&url, limits(3)?).await,
            Err(Error::UnapprovedOrigin)
        );
    }
    // This fresh subprocess has not constructed an API client or any rustls
    // client. The default download bootstrap must install P-521 itself.
    if std::env::var_os("TURBO_DOWNLOAD_TEST_P521").is_some() {
        assert!(rustls::crypto::CryptoProvider::get_default().is_none());
    }
    let client = if std::env::var_os("TURBO_DOWNLOAD_TEST_LOOPBACK_CLIENT").is_some() {
        DownloadClient::loopback_http_for_tests(&origin)?
    } else {
        DownloadClient::new([approved])?
    };
    let result = client
        .download_verified(&url, ExpectedSha256::from_hex(ABC_SHA256)?, limits(3)?)
        .await;
    let expected = std::env::var("TURBO_DOWNLOAD_TEST_EXPECTED")?;
    match result {
        Ok(artifact) => {
            assert_eq!(expected, "success");
            assert_eq!(artifact.as_bytes(), b"abc");
        }
        Err(error) => {
            assert_eq!(format!("{error:?}"), expected);
            assert_private(&error);
        }
    }
    Ok(())
}

/// Runs one test of this binary in a child process, with the proxy and
/// certificate environment the download reads cleared, so a fixture can own
/// that environment without touching other tests.
async fn child(test: &str, vars: &[(&str, &str)]) -> TestResult {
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
        "REQUEST_METHOD",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "TURBO_DOWNLOAD_TEST_BAD_NATIVE_ROOTS",
        "TURBO_DOWNLOAD_TEST_P521",
        "TURBO_DOWNLOAD_TEST_LOOPBACK_CLIENT",
    ] {
        command.env_remove(name);
    }
    command.envs(vars.iter().copied());
    let output = command.output().await?;
    assert!(
        output.status.success(),
        "child failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

async fn environment(url: &str, vars: &[(&str, &str)], expected: &str) -> TestResult {
    child(
        "tests::transport::environment_child",
        &[
            ("TURBO_DOWNLOAD_TEST_URL", url),
            ("TURBO_DOWNLOAD_TEST_EXPECTED", expected),
        ]
        .into_iter()
        .chain(vars.iter().copied())
        .collect::<Vec<_>>(),
    )
    .await
}

#[tokio::test]
async fn loopback_fixture_ignores_proxy_and_native_root_environment() -> TestResult {
    let http = Fixture::new(OK, "", Duration::ZERO).await?;
    let proxy = Local::listen(None, None, PROXY_AUTH).await?;
    let proxy_url = proxy.http_origin();
    environment(
        &http.url(),
        &[
            ("HTTP_PROXY", &proxy_url),
            ("http_proxy", &proxy_url),
            ("HTTPS_PROXY", &proxy_url),
            ("ALL_PROXY", &proxy_url),
            ("all_proxy", &proxy_url),
            ("NO_PROXY", ""),
            ("SSL_CERT_FILE", INVALID_DER_PATH),
            ("SSL_CERT_DIR", "/not-read/private-ca-path"),
            ("TURBO_DOWNLOAD_TEST_LOOPBACK_CLIENT", "1"),
        ],
        "success",
    )
    .await?;
    assert_eq!(http.hits(), 1);
    assert!(proxy.requests()?.is_empty());
    Ok(())
}

/// The default client, built by `turborepo-http` with this crate's profile,
/// refuses a redirect on its own. Only the download follows a hop, to a target
/// it approved, so a client that followed this one would reach a destination
/// nobody approved.
#[tokio::test]
async fn default_client_refuses_a_redirect_the_transport_would_follow() -> TestResult {
    let target = Local::listen(None, None, OK).await?;
    let response = format!(
        "HTTP/1.1 302 Redirect\r\nLocation: {}/artifact\r\nContent-Length: 0\r\nConnection: \
         close\r\n\r\n",
        target.http_origin()
    );
    let source = Local::listen(None, None, &response).await?;
    environment(
        &format!("{}/artifact", source.http_origin()),
        &[],
        "RedirectRejected",
    )
    .await?;
    assert_eq!(source.requests()?.len(), 1);
    assert!(target.requests()?.is_empty());
    Ok(())
}

/// gzip of `abc`, so a body the server encoded is real gzip.
const ABC_GZIP: [u8; 23] = [
    0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x03, 0x4b, 0x4c, 0x4a, 0x06, 0x00, 0xc2,
    0x41, 0x24, 0x35, 0x03, 0x00, 0x00, 0x00,
];

/// A body the server encoded reaches the caller as it arrived, so the digest a
/// caller pins covers the bytes on the wire. The control client below does
/// decode the same body, which is what the profile turns off.
#[tokio::test]
async fn encoded_bodies_reach_the_caller_undecoded() -> TestResult {
    let mut response = format!(
        "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: \
         close\r\n\r\n",
        ABC_GZIP.len()
    )
    .into_bytes();
    response.extend_from_slice(&ABC_GZIP);
    let origin = Local::listen(None, None, &response).await?;
    let url = format!("{}/artifact", origin.http_origin());
    let client = DownloadClient::with_http_builder(
        http_fixture_builder(),
        [ApprovedOrigin::loopback_http_for_tests(
            &origin.http_origin(),
        )?],
    )?;
    assert_eq!(
        client.read_metadata(&url, limits(ABC_GZIP.len())?).await?,
        ABC_GZIP
    );
    // The download asks for the bytes it will digest, and asks once.
    let requests = origin.requests()?;
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .to_ascii_lowercase()
            .contains("accept-encoding: identity"),
        "the download asks for an undecoded body"
    );
    // Control: the decoding feature is compiled into this test build, so a
    // client left to decode gives back the artifact, not the wire bytes.
    let decoding = Client::builder().no_proxy().gzip(true).build()?;
    assert_eq!(
        decoding.get(&url).send().await?.bytes().await?.as_ref(),
        b"abc"
    );
    assert_eq!(origin.requests()?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn pem_valid_der_invalid_default_fallback_keeps_verification() -> TestResult {
    let der = CertificateDer::from_pem_slice(INVALID_DER)?;
    assert_eq!(der.as_ref(), &[0x30]); // Valid PEM, truncated DER SEQUENCE.
    assert!(rustls::RootCertStore::empty().add(der).is_err());
    let http = Local::listen(None, None, OK).await?;
    let https = Local::listen(Some(SERVER), None, OK).await?;
    let proxy = Local::listen(None, None, OK).await?;
    let proxy_url = proxy.http_origin();
    let vars = [
        ("SSL_CERT_FILE", INVALID_DER_PATH),
        ("SSL_CERT_DIR", ""),
        ("HTTP_PROXY", proxy_url.as_str()),
        ("NO_PROXY", "localhost"),
        ("TURBO_DOWNLOAD_TEST_BAD_NATIVE_ROOTS", "1"),
    ];
    environment(
        &format!("{}/artifact?token=private-query", http.http_origin()),
        &vars,
        "success",
    )
    .await?;
    // The fallback still rejects a CA absent from the bundled trust store;
    // neither invalid-certificate nor hostname verification may be bypassed.
    environment(
        &format!("{}/artifact?token=private-query", https.https_origin()),
        &vars,
        "CertificateFailed",
    )
    .await?;
    assert!(http.requests()?.is_empty());
    assert_eq!(proxy.requests()?.len(), 1);
    assert!(https.requests()?.is_empty());
    Ok(())
}

#[tokio::test]
async fn p521_issuer_default_bootstrap_trust_and_proxy() -> TestResult {
    let origin = Local::listen(Some(P521_SERVER), None, OK).await?;
    let proxy = Local::listen(None, Some(origin.addr), "").await?;
    let url = format!("{}/artifact", origin.https_origin());
    // Negative control: trusting this CA with unaugmented ring is insufficient.
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(include_bytes!(
        "fixtures/p521-ca.pem"
    ))?)?;
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let client = DownloadClient::with_http_builder(
        Client::builder().no_proxy().use_preconfigured_tls(tls),
        [ApprovedOrigin::https(&origin.https_origin())?],
    )?;
    assert_eq!(
        client.read_metadata(&url, limits(3)?).await,
        Err(Error::CertificateFailed)
    );
    environment(
        &url,
        &[("TURBO_DOWNLOAD_TEST_P521", "1")],
        "CertificateFailed",
    )
    .await?;
    environment(
        &url,
        &[
            ("TURBO_DOWNLOAD_TEST_P521", "1"),
            ("SSL_CERT_FILE", P521_CA_PATH),
            ("HTTPS_PROXY", &proxy.http_origin()),
            ("NO_PROXY", ""),
        ],
        "success",
    )
    .await?;
    assert_eq!(proxy.requests()?.len(), 1);
    assert_eq!(origin.requests()?.len(), 1);
    Ok(())
}

/// Child entry point. The ordinary test run performs no work here.
#[allow(clippy::disallowed_methods)]
#[tokio::test]
async fn injected_root_child() -> TestResult {
    let Ok(url) = std::env::var("TURBO_DOWNLOAD_TEST_INJECTED_ROOT_URL") else {
        return Ok(());
    };
    // No other client has been built in this process, so an injected builder
    // has to leave behind a provider that can verify the roots it brought.
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
    let builder = Client::builder()
        .use_rustls_tls()
        .no_proxy()
        .tls_built_in_native_certs(false)
        .tls_built_in_webpki_certs(false)
        .add_root_certificate(reqwest::Certificate::from_pem(&std::fs::read(
            P521_CA_PATH,
        )?)?);
    let parsed = Url::parse(&url)?;
    let client = DownloadClient::with_http_builder(
        builder,
        [ApprovedOrigin::https(
            &parsed.origin().ascii_serialization(),
        )?],
    )?;
    assert_eq!(
        client.read_metadata(&url, limits(3)?).await?,
        b"abc".to_vec()
    );
    Ok(())
}

/// An injected builder brings its own roots, and the transport still installs
/// the process provider that verifies the chains those roots anchor. A chain
/// signed by a P-521 issuer is the case ring alone cannot verify.
#[tokio::test]
async fn injected_roots_get_the_provider_that_verifies_them() -> TestResult {
    let origin = Local::listen(Some(P521_SERVER), None, OK).await?;
    child(
        "tests::transport::injected_root_child",
        &[(
            "TURBO_DOWNLOAD_TEST_INJECTED_ROOT_URL",
            &format!("{}/artifact", origin.https_origin()),
        )],
    )
    .await?;
    assert_eq!(origin.requests()?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn http_proxy_environment_and_lowercase_variant() -> TestResult {
    let origin = Local::listen(None, None, OK).await?;
    let proxy = Local::listen(None, None, OK).await?;
    let url = format!("{}/artifact?token=private-query", origin.http_origin());
    for name in ["HTTP_PROXY", "http_proxy"] {
        environment(
            &url,
            &[(name, &proxy.http_origin()), ("NO_PROXY", "")],
            "success",
        )
        .await?;
    }
    assert!(origin.requests()?.is_empty());
    let requests = proxy.requests()?;
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert!(request.starts_with(&format!("GET {url} HTTP/1.1\r\n")));
    }
    Ok(())
}

#[tokio::test]
async fn https_proxy_connect_and_custom_ca_verify_artifact() -> TestResult {
    let origin = Local::listen(Some(SERVER), None, OK).await?;
    let proxy = Local::listen(None, Some(origin.addr), "").await?;
    environment(
        &format!("{}/artifact?token=private-query", origin.https_origin()),
        &[
            ("HTTPS_PROXY", &proxy.http_origin()),
            ("SSL_CERT_FILE", CA_PATH),
            ("NO_PROXY", ""),
        ],
        "success",
    )
    .await?;
    assert_eq!(proxy.requests()?.len(), 1);
    assert_eq!(origin.requests()?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn no_proxy_bypasses_http_and_https_proxies() -> TestResult {
    let http = Local::listen(None, None, OK).await?;
    let https = Local::listen(Some(SERVER), None, OK).await?;
    let proxy = Local::listen(None, None, PROXY_AUTH).await?;
    for origin in [http.http_origin(), https.https_origin()] {
        environment(
            &format!("{origin}/artifact"),
            &[
                ("HTTP_PROXY", &proxy.http_origin()),
                ("HTTPS_PROXY", &proxy.http_origin()),
                ("NO_PROXY", "127.0.0.1,localhost"),
                ("SSL_CERT_FILE", CA_PATH),
            ],
            "success",
        )
        .await?;
    }
    assert!(proxy.requests()?.is_empty());
    assert_eq!(http.requests()?.len(), 1);
    assert_eq!(https.requests()?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn ca_environment_file_and_directory_and_untrusted_failure() -> TestResult {
    let origin = Local::listen(Some(SERVER), None, OK).await?;
    let url = format!("{}/artifact?token=private-query", origin.https_origin());
    environment(&url, &[], "CertificateFailed").await?;
    environment(&url, &[("SSL_CERT_FILE", CA_PATH)], "success").await?;
    // File and directory loading are separately exercised, not accidentally
    // satisfied by the file setting or a machine's native trust store.
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))?;
    std::fs::write(dir.path().join("root.pem"), CA)?;
    let path = dir.path().to_str().ok_or("non-UTF8 fixture path")?;
    environment(&url, &[("SSL_CERT_DIR", path)], "success").await?;
    std::fs::write(
        dir.path().join("root.pem"),
        b"not a certificate: private-ca-path",
    )?;
    environment(&url, &[("SSL_CERT_DIR", path)], "CertificateFailed").await?;
    let missing = dir.path().join("private-ca-path");
    environment(
        &url,
        &[(
            "SSL_CERT_FILE",
            missing.to_str().ok_or("non-UTF8 fixture path")?,
        )],
        "CertificateFailed",
    )
    .await?;
    assert_eq!(origin.requests()?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn proxy_failures_are_redacted_and_not_attributed_to_origin() -> TestResult {
    let http = Local::listen(None, None, OK).await?;
    let https = Local::listen(Some(SERVER), None, OK).await?;
    let proxy = Local::listen(None, None, PROXY_AUTH).await?;
    let proxy_url = format!(
        "http://private-proxy-user:private-proxy-password@{}",
        proxy.addr
    );
    for (origin, name, expected) in [
        (
            http.http_origin(),
            "HTTP_PROXY",
            "ProxyAuthenticationRequired",
        ),
        (https.https_origin(), "HTTPS_PROXY", "ConnectionFailed"),
    ] {
        environment(
            &format!("{origin}/artifact?token=private-query"),
            &[(name, &proxy_url), ("NO_PROXY", "")],
            expected,
        )
        .await?;
    }
    assert_eq!(proxy.requests()?.len(), 2);
    assert!(http.requests()?.is_empty());
    assert!(https.requests()?.is_empty());
    Ok(())
}

fn custom_root_builder() -> Result<ClientBuilder, Error> {
    Ok(Client::builder()
        .use_rustls_tls()
        .no_proxy()
        .tls_built_in_native_certs(false)
        .tls_built_in_webpki_certs(false)
        .add_root_certificate(reqwest::Certificate::from_pem(CA).map_err(|_| Error::ClientBuild)?))
}

#[tokio::test]
async fn injected_custom_root_keeps_digest_size_and_redirect_checks() -> TestResult {
    let origin = Local::listen(Some(SERVER), None, OK).await?;
    let url = format!("{}/artifact", origin.https_origin());
    let client = DownloadClient::with_http_builder(
        custom_root_builder()?,
        [ApprovedOrigin::https(&origin.https_origin())?],
    )?;
    assert_eq!(
        client
            .download_verified(&url, ExpectedSha256::from_hex(ABC_SHA256)?, limits(3)?)
            .await?
            .as_bytes(),
        b"abc"
    );
    assert!(matches!(
        client
            .download_verified(&url, ExpectedSha256::from_hex(&"0".repeat(64))?, limits(3)?)
            .await,
        Err(Error::DigestMismatch)
    ));
    assert!(matches!(
        client
            .download_verified(&url, ExpectedSha256::from_hex(ABC_SHA256)?, limits(2)?)
            .await,
        Err(Error::TooLarge)
    ));
    let response = format!(
        "HTTP/1.1 302 Redirect\r\nLocation: {url}\r\nContent-Length: 0\r\nConnection: \
         close\r\n\r\n"
    );
    let redirect = Local::listen(Some(SERVER), None, &response).await?;
    let client = DownloadClient::with_http_builder(
        custom_root_builder()?.redirect(Policy::limited(10)),
        [
            ApprovedOrigin::https(&origin.https_origin())?,
            ApprovedOrigin::https(&redirect.https_origin())?,
        ],
    )?;
    assert_eq!(
        client
            .read_metadata(&redirect.https_origin(), limits(3)?)
            .await,
        Err(Error::RedirectRejected)
    );
    assert_eq!(origin.requests()?.len(), 3);
    Ok(())
}

#[tokio::test]
async fn injected_builder_cannot_disable_certificate_or_hostname_verification() -> TestResult {
    for certificate in [SERVER, EXPIRED] {
        let origin = Local::listen(Some(certificate), None, OK).await?;
        let cases = [
            (
                Client::builder()
                    .use_rustls_tls()
                    .no_proxy()
                    .tls_built_in_native_certs(false)
                    .tls_built_in_webpki_certs(false),
                origin.https_origin(),
            ),
            (
                custom_root_builder()?.resolve("private-certificate-host.invalid", origin.addr),
                format!(
                    "https://private-certificate-host.invalid:{}",
                    origin.addr.port()
                ),
            ),
        ];
        for (builder, url) in cases {
            let client = DownloadClient::with_http_builder(
                builder
                    .danger_accept_invalid_certs(true)
                    .danger_accept_invalid_hostnames(true),
                [ApprovedOrigin::https(&url)?],
            )?;
            let error = client
                .read_metadata(&url, limits(3)?)
                .await
                .err()
                .ok_or("expected certificate failure")?;
            assert_eq!(error, Error::CertificateFailed);
            assert_private(&error);
        }
        // Explicitly trust the issuer: the expired leaf must still be rejected.
        if certificate == EXPIRED {
            let client = DownloadClient::with_http_builder(
                custom_root_builder()?,
                [ApprovedOrigin::https(&origin.https_origin())?],
            )?;
            assert_eq!(
                client
                    .read_metadata(&origin.https_origin(), limits(3)?)
                    .await,
                Err(Error::CertificateFailed)
            );
        }
        assert!(origin.requests()?.is_empty());
    }
    Ok(())
}

mod https_redirects;
