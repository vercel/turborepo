//! Bounded, in-memory downloads, without extraction, installation, or CLI
//! wiring.
//!
//! Callers explicitly approve origins and choose byte/time limits per
//! operation. Metadata is **not verified**: a digest fetched alongside an
//! artifact from an untrusted source does not establish authenticity. Artifact
//! digests must come from a caller's pinned or otherwise trusted source.
//! Platform selection belongs to consumers (using `turborepo-platform`), not
//! this transport library.
//!
//! The default client uses reqwest's system proxy discovery (`HTTPS_PROXY`,
//! `HTTP_PROXY`, `NO_PROXY`, including reqwest's lowercase variants) and rustls
//! with native + bundled webpki roots, like Remote Cache. The native-root
//! loader honors `SSL_CERT_FILE` (PEM bundle) and `SSL_CERT_DIR` (certificate
//! directories). If default construction fails with native roots, it retries
//! with verified webpki roots only. Environment trust never disables
//! verification. Set environment configuration before constructing the client;
//! reuse it for subsequent downloads. Trusted callers can inject a builder to
//! add roots or override proxy discovery without changing the download safety
//! limits.
//!
//! A download whose answer a new request can clear, such as a gateway timeout
//! or a redirect that expired, starts again from its first URL. It does so at
//! most twice, after a short pause, and inside the same time limit.
//!
//! ```no_run
//! use std::time::Duration;
//! use turborepo_download::{ApprovedOrigin, DownloadClient, Error, ExpectedSha256, Limits};
//!
//! // The caller supplies a pinned digest, not one taken from untrusted metadata.
//! async fn artifact(pinned_sha256: &str) -> Result<Vec<u8>, Error> {
//!     let client = DownloadClient::new([
//!         ApprovedOrigin::https("https://downloads.example.test")?,
//!     ])?;
//!     let digest = ExpectedSha256::from_hex(pinned_sha256)?;
//!     let limits = Limits::new(16 * 1024 * 1024, Duration::from_secs(30))?;
//!     Ok(client.download_verified(
//!         "https://downloads.example.test/artifact", digest, limits,
//!     ).await?.into_bytes())
//! }
//! ```

use std::{error::Error as StdError, sync::OnceLock, time::Duration};

use reqwest::{
    Client, ClientBuilder, StatusCode,
    header::{ACCEPT_ENCODING, LOCATION},
    redirect::Policy,
};
use sha2::{Digest, Sha256, Sha512};
use url::{Host, Origin, Url};

/// Returned errors deliberately contain no URLs, response bodies, or underlying
/// HTTP errors, including in `Debug` and the error source chain. This contract
/// does not cover dependency logging (reqwest debug logs can include URLs).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("invalid absolute HTTP(S) URL")]
    InvalidUrl,
    #[error("URL credentials are forbidden")]
    UrlCredentials,
    #[error("approval requires an HTTPS origin or explicit loopback HTTP test origin")]
    InvalidOrigin,
    #[error("URL origin is not approved")]
    UnapprovedOrigin,
    #[error("nonzero byte limit and representable, nonzero timeout are required")]
    InvalidLimits,
    #[error("SHA-256 digest is required")]
    MissingDigest,
    #[error("SHA-256 digest must contain exactly 64 hexadecimal characters")]
    InvalidDigest,
    #[error("could not build download HTTP client; check TLS and proxy configuration")]
    ClientBuild,
    #[error("download certificate verification failed; check custom CA trust")]
    CertificateFailed,
    #[error("download proxy authentication required")]
    ProxyAuthenticationRequired,
    #[error("download connection failed; check network, proxy, and certificate configuration")]
    ConnectionFailed,
    #[error("download HTTP request failed")]
    RequestFailed,
    #[error("download time limit exceeded")]
    TimedOut,
    #[error("download byte limit exceeded")]
    TooLarge,
    #[error("download redirect is not to an approved HTTPS origin, or exceeds the hop limit")]
    RedirectRejected,
    #[error("download returned HTTP status {0}")]
    HttpStatus(u16),
    #[error("artifact SHA-256 does not match the trusted digest")]
    DigestMismatch,
    #[error("SHA-512 digest is required")]
    MissingSha512Digest,
    #[error("SHA-512 digest must contain exactly 128 hexadecimal characters")]
    InvalidSha512Digest,
    #[error("artifact SHA-512 does not match the trusted digest")]
    Sha512DigestMismatch,
}

/// Exact scheme/host/effective-port approval, never a URL prefix or wildcard.
#[derive(Clone)]
pub struct ApprovedOrigin(Origin);

impl ApprovedOrigin {
    /// Approves HTTPS only. Paths, queries, fragments, and credentials are not
    /// allowed in an origin; requests may have paths and queries.
    pub fn https(origin: &str) -> Result<Self, Error> {
        Self::parse(origin, false)
    }

    /// Explicit test-only opt-in for HTTP at a literal loopback IP address.
    /// DNS names (including `localhost`) are not accepted by this escape hatch.
    pub fn loopback_http_for_tests(origin: &str) -> Result<Self, Error> {
        Self::parse(origin, true)
    }

    fn parse(origin: &str, allow_loopback_http: bool) -> Result<Self, Error> {
        // Inspect raw spelling before URL parsing erases dot segments.
        let raw = origin.split_once("://").ok_or(Error::InvalidUrl)?.1;
        let suffix = raw.find(['/', '\\', '?', '#']).map_or("", |i| &raw[i..]);
        if !matches!(suffix, "" | "/") {
            return Err(Error::InvalidOrigin);
        }
        let url = parse_url(origin)?;
        let scheme_allowed = if allow_loopback_http {
            url.scheme() == "http" && loopback(&url)
        } else {
            url.scheme() == "https"
        };
        if !scheme_allowed || url.path() != "/" || url.query().is_some() || url.fragment().is_some()
        {
            return Err(Error::InvalidOrigin);
        }
        Ok(Self(url.origin()))
    }
}

/// Nonzero body-byte limit and a total time budget for every request, retry,
/// body, and verification of one download.
/// Payload length is bounded, not total allocator/protocol overhead. Bytes are
/// buffered in memory, never written to disk; timeouts are not CPU preemption.
#[derive(Clone, Copy)]
pub struct Limits {
    max_bytes: usize,
    timeout: Duration,
}

impl Limits {
    pub fn new(max_bytes: usize, timeout: Duration) -> Result<Self, Error> {
        if max_bytes == 0
            || timeout.is_zero()
            || std::time::Instant::now().checked_add(timeout).is_none()
        {
            return Err(Error::InvalidLimits);
        }
        Ok(Self { max_bytes, timeout })
    }
}

/// An expected SHA-256 value. Parsing validates format, **not trust**; the
/// caller must obtain the value from a pinned or otherwise trusted source.
#[derive(Clone, Copy)]
pub struct ExpectedSha256([u8; 32]);

impl ExpectedSha256 {
    pub fn from_hex(digest: &str) -> Result<Self, Error> {
        if digest.is_empty() {
            return Err(Error::MissingDigest);
        }
        if digest.len() != 64 {
            return Err(Error::InvalidDigest);
        }
        let mut bytes = [0; 32];
        hex::decode_to_slice(digest, &mut bytes).map_err(|_| Error::InvalidDigest)?;
        Ok(Self(bytes))
    }
}

#[derive(Clone, Copy)]
pub struct ExpectedSha512([u8; 64]);

impl ExpectedSha512 {
    // Format validation is not publisher trust; callers supply a trusted pin.
    pub fn from_hex(digest: &str) -> Result<Self, Error> {
        if digest.is_empty() {
            return Err(Error::MissingSha512Digest);
        }
        if digest.len() != 128 {
            return Err(Error::InvalidSha512Digest);
        }
        let mut bytes = [0; 64];
        hex::decode_to_slice(digest, &mut bytes).map_err(|_| Error::InvalidSha512Digest)?;
        Ok(Self(bytes))
    }
}

// Immutable digest expectation so each retry attempt starts a fresh hasher.
#[derive(Clone, Copy)]
enum ExpectedDigest {
    Sha256(ExpectedSha256),
    Sha512(ExpectedSha512, Option<ExpectedSha256>),
}

impl ExpectedDigest {
    fn start(self) -> Verification {
        match self {
            Self::Sha256(digest) => Verification::Sha256(digest, Sha256::new()),
            Self::Sha512(digest, sha256) => Verification::Sha512(digest, Sha512::new(), sha256),
        }
    }
}

enum AttemptError {
    Final(Error),
    Retryable(Error),
}

// One streaming verification state inside the existing transport path.
enum Verification {
    Sha256(ExpectedSha256, Sha256),
    Sha512(ExpectedSha512, Sha512, Option<ExpectedSha256>),
}

impl Verification {
    fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Sha256(_, hash) => hash.update(bytes),
            Self::Sha512(_, hash, _) => hash.update(bytes),
        }
    }

    fn finish(self, bytes: &[u8]) -> Result<(), Error> {
        match self {
            Self::Sha256(expected, hash) => {
                let actual: [u8; 32] = hash.finalize().into();
                if actual != expected.0 {
                    return Err(Error::DigestMismatch);
                }
            }
            Self::Sha512(expected, hash, sha256) => {
                let actual: [u8; 64] = hash.finalize().into();
                if actual != expected.0 {
                    return Err(Error::Sha512DigestMismatch);
                }
                // Never derive/compare SHA-256 before mandatory SHA-512 matches.
                if let Some(expected) = sha256 {
                    let actual: [u8; 32] = Sha256::digest(bytes).into();
                    if actual != expected.0 {
                        return Err(Error::DigestMismatch);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Constructed only after successful verification; has no filesystem effects.
pub struct VerifiedArtifact(Vec<u8>);

impl VerifiedArtifact {
    /// Synchronously verifies local bytes against a mandatory, caller-supplied
    /// SHA-256 digest from a pinned or otherwise trusted source.
    ///
    /// The caller must bound input size before calling; this helper applies no
    /// byte or time limits. It performs no HTTP, filesystem, or cache I/O and
    /// has no CLI or installer behavior. A matching digest pins the bytes, not
    /// publisher trust or authenticity.
    ///
    /// Returns [`Error::DigestMismatch`] without bytes or digests on mismatch.
    pub fn verify_bytes(bytes: Vec<u8>, digest: ExpectedSha256) -> Result<Self, Error> {
        let actual: [u8; 32] = Sha256::digest(&bytes).into();
        if actual != digest.0 {
            return Err(Error::DigestMismatch);
        }
        Ok(Self(bytes))
    }

    // As with verify_bytes, the caller must bound local input before calling.
    pub fn verify_bytes_sha512(
        bytes: Vec<u8>,
        digest: ExpectedSha512,
        sha256: Option<ExpectedSha256>,
    ) -> Result<Self, Error> {
        let mut verification = Verification::Sha512(digest, Sha512::new(), sha256);
        verification.update(&bytes);
        verification.finish(&bytes)?;
        Ok(Self(bytes))
    }

    // Only verified or pinned bytes can produce this lock-ready artifact
    // identity.
    pub fn sha256_hex(&self) -> String {
        hex::encode(Sha256::digest(&self.0))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

/// Bytes downloaded for the first time, before any digest exists to check
/// them against. They are not verified and not metadata: the only thing to do
/// with them is [`pin`](Self::pin) them. The pinned bytes may decide one
/// thing, whether their own artifact is recorded: a caller may refuse to
/// record an archive that does not unpack. They never decide a version, a
/// URL, or another artifact's digest.
pub struct UnpinnedArtifact(Vec<u8>);

impl UnpinnedArtifact {
    /// Binds exactly these bytes to their own SHA-256, and returns that
    /// digest as lowercase hex with them. The caller must record the digest
    /// where it is reviewed and enforced from then on, such as a committed
    /// lock, or record nothing about the artifact. Pinning establishes what
    /// the bytes are for every later download, not that their publisher is
    /// trustworthy.
    pub fn pin(self) -> (VerifiedArtifact, String) {
        let artifact = VerifiedArtifact(self.0);
        let sha256 = artifact.sha256_hex();
        (artifact, sha256)
    }
}

/// Redirect hops a client with approved redirect targets will follow.
const MAX_REDIRECTS: usize = 3;

/// The pauses before the second and the third attempt at a download whose
/// status is [`transient`] or whose stream stalled past [`IDLE_TIMEOUT`].
const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(250), Duration::from_secs(1)];

/// Per-attempt connect timeout and per-chunk idle timeout so a single stalled
/// TCP connection cannot consume the entire download budget without retrying.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether a new request, starting again from the first URL, can get a
/// different answer than this status.
///
/// 618 is the answer of GitHub's release CDN to a signed redirect that has
/// expired. `github.com` caches those redirects, and can hand out one that is
/// already past its five minutes before it issues the next. The other statuses
/// are a request or a gateway that timed out, and a server that failed or is
/// briefly unavailable. A rate limit (429) is not here: it asks for fewer
/// requests, and these retries do not wait as long as it asks.
fn transient(status: StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 500 | 502 | 503 | 504 | 618)
}

/// Reusable HTTP transport. Intentionally no `Debug` that could expose URLs.
#[derive(Clone)]
pub struct DownloadClient {
    /// `None` uses the process's default client, built at the first request.
    client: Option<Client>,
    origins: Vec<ApprovedOrigin>,
    redirects: Redirects,
    idle_timeout: Duration,
}

#[derive(Clone)]
enum Redirects {
    /// Only to one of these exactly approved origins.
    Approved(Vec<ApprovedOrigin>),
    /// Verified downloads only, to any HTTPS origin.
    Https,
}

#[derive(Clone, Copy)]
enum Payload {
    Metadata,
    Artifact,
}

/// Redirects, retries, and automatic decoding are always overridden.
fn build(builder: ClientBuilder) -> Result<Client, Error> {
    turborepo_tls::ensure_crypto_provider();
    builder
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .referer(false)
        .danger_accept_invalid_certs(false)
        .danger_accept_invalid_hostnames(false)
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .build()
        .map_err(|_| Error::ClientBuild)
}

/// Loading native roots reads the OS trust store (~80 ms on macOS), so the
/// process builds this once and only when something is actually downloaded.
fn default_client() -> Result<&'static Client, Error> {
    static DEFAULT: OnceLock<Option<Client>> = OnceLock::new();
    DEFAULT
        .get_or_init(|| {
            // Match Remote Cache's native -> bundled trust fallback, without an
            // API-client dependency or overriding reqwest's proxy discovery.
            let with_native = |native| {
                build(
                    Client::builder()
                        .use_rustls_tls()
                        .tls_built_in_native_certs(native)
                        .tls_built_in_webpki_certs(true),
                )
            };
            // reqwest can reject PEM-valid but DER-invalid native roots even
            // with webpki enabled; keep verified bundled trust instead.
            with_native(true).or_else(|_| with_native(false)).ok()
        })
        .as_ref()
        .ok_or(Error::ClientBuild)
}

impl DownloadClient {
    /// Isolated fixture transport: exactly one literal-loopback HTTP origin,
    /// no DNS names, proxies, or native/bundled certificate roots.
    #[cfg(any(test, feature = "test-support"))]
    pub fn loopback_http_for_tests(origin: &str) -> Result<Self, Error> {
        let approved = ApprovedOrigin::loopback_http_for_tests(origin)?;
        Self::with_http_builder(
            Client::builder()
                .use_rustls_tls()
                .no_proxy()
                .tls_built_in_native_certs(false)
                .tls_built_in_webpki_certs(false),
            [approved],
        )
    }

    pub fn new(origins: impl IntoIterator<Item = ApprovedOrigin>) -> Result<Self, Error> {
        Ok(Self {
            client: None,
            origins: origins.into_iter().collect(),
            redirects: Redirects::Approved(Vec::new()),
            idle_timeout: IDLE_TIMEOUT,
        })
    }

    /// Inject trusted HTTP configuration, rather than an already-built client
    /// whose redirect policy cannot be checked. Redirects, retries, and
    /// automatic decoding are overridden here. Callers are responsible for
    /// the security of injected TLS/proxy configuration. For example,
    /// `Client::builder().add_root_certificate(cert)` adds custom trust and
    /// `.no_proxy()` disables environment proxies. An empty approval list
    /// denies all requests. Build failures are returned without substituting a
    /// default client, so explicit injected trust is never silently discarded.
    pub fn with_http_builder(
        builder: ClientBuilder,
        origins: impl IntoIterator<Item = ApprovedOrigin>,
    ) -> Result<Self, Error> {
        Ok(Self {
            client: Some(build(builder)?),
            origins: origins.into_iter().collect(),
            redirects: Redirects::Approved(Vec::new()),
            idle_timeout: IDLE_TIMEOUT,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    /// Follow at most three redirects, each only to one of these exactly
    /// approved origins (for example a vendor's release CDN). Request origins
    /// are not implicit redirect targets. Digests and limits still bind the
    /// final response; approval never makes metadata trusted.
    #[must_use]
    pub fn with_redirect_origins(
        mut self,
        origins: impl IntoIterator<Item = ApprovedOrigin>,
    ) -> Self {
        self.redirects = Redirects::Approved(origins.into_iter().collect());
        self
    }

    /// Let digest-verified downloads follow at most three redirects to any
    /// HTTPS origin, for artifacts whose hosting CDN is not known in advance.
    /// Because the caller's digest pins the bytes, the final host is never
    /// trusted for anything else. A redirect never downgrades to HTTP, and
    /// each hop is a fresh request without credentials, cookies, or a referer.
    /// First-use downloads ([`Self::download_unpinned`]) follow the same
    /// redirects, because their caller pins the bytes it receives. Unverified
    /// metadata reads still follow no redirects.
    #[must_use]
    pub fn with_https_redirects(mut self) -> Self {
        self.redirects = Redirects::Https;
        self
    }

    /// Read bounded, unverified metadata. Consumers must parse and validate it;
    /// this operation does not turn metadata-provided digests into trusted
    /// ones.
    pub async fn read_metadata(&self, url: &str, limits: Limits) -> Result<Vec<u8>, Error> {
        self.fetch(url, limits, None, Payload::Metadata).await
    }

    /// Buffer an artifact that has no digest yet, for a caller that pins the
    /// bytes it receives: it hashes exactly these bytes and records the digest
    /// where it is reviewed and enforced from then on, such as a committed
    /// lock. Every later download of the artifact must use
    /// [`Self::download_verified`] with that digest.
    ///
    /// The request goes only to an approved origin. With
    /// [`Self::with_https_redirects`] it follows the redirects a
    /// digest-verified download follows, under the same rules: HTTPS only, the
    /// same hop limit, and no credentials, cookies, or referer between hops.
    /// That is acceptable here and not for [`Self::read_metadata`] because of
    /// how little the response may decide. The bytes may decide only whether
    /// their own artifact is recorded, as when an archive that does not
    /// unpack is left out. They never select a version, a URL, or another
    /// artifact's digest, and whatever host served them, the recorded digest
    /// is what gets reviewed. Never parse the result as resolver metadata.
    ///
    /// A missing artifact is [`Error::HttpStatus`] with status 404, also when
    /// a redirect target answers it. A caller may take that status as "this
    /// name does not exist" and ask for the artifact under another name it
    /// already knew. That is the one decision the response makes beyond its
    /// own artifact, and it can only choose among the caller's candidates.
    pub async fn download_unpinned(
        &self,
        url: &str,
        limits: Limits,
    ) -> Result<UnpinnedArtifact, Error> {
        self.fetch(url, limits, None, Payload::Artifact)
            .await
            .map(UnpinnedArtifact)
    }

    /// Buffer an artifact and release it only if its SHA-256 matches. A digest
    /// is mandatory in the API; there is no unverified artifact fallback.
    pub async fn download_verified(
        &self,
        url: &str,
        digest: ExpectedSha256,
        limits: Limits,
    ) -> Result<VerifiedArtifact, Error> {
        self.fetch(
            url,
            limits,
            Some(ExpectedDigest::Sha256(digest)),
            Payload::Artifact,
        )
        .await
        .map(VerifiedArtifact)
    }

    pub async fn download_verified_sha512(
        &self,
        url: &str,
        digest: ExpectedSha512,
        sha256: Option<ExpectedSha256>,
        limits: Limits,
    ) -> Result<VerifiedArtifact, Error> {
        self.fetch(
            url,
            limits,
            Some(ExpectedDigest::Sha512(digest, sha256)),
            Payload::Artifact,
        )
        .await
        .map(VerifiedArtifact)
    }

    async fn fetch(
        &self,
        input: &str,
        limits: Limits,
        expected: Option<ExpectedDigest>,
        payload: Payload,
    ) -> Result<Vec<u8>, Error> {
        let url = parse_url(input)?;
        if !self.origins.iter().any(|origin| origin.0 == url.origin()) {
            return Err(Error::UnapprovedOrigin);
        }
        let deadline = tokio::time::Instant::now()
            .checked_add(limits.timeout)
            .ok_or(Error::InvalidLimits)?;
        tokio::time::timeout_at(deadline, async {
            let client = match &self.client {
                Some(client) => client,
                None => default_client()?,
            };
            let mut delays = RETRY_DELAYS.into_iter();
            loop {
                match self
                    .attempt(client, &url, limits, expected, payload, deadline)
                    .await
                {
                    Ok(bytes) => return Ok(bytes),
                    Err(AttemptError::Final(err)) => return Err(err),
                    Err(AttemptError::Retryable(err)) => {
                        // A retry that cannot start inside the time limit would
                        // only replace the status with a timeout, which says less.
                        let delay = delays.next().filter(|delay| {
                            tokio::time::Instant::now()
                                .checked_add(*delay)
                                .is_some_and(|retry_at| retry_at < deadline)
                        });
                        let Some(delay) = delay else {
                            return Err(err);
                        };
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        })
        .await
        .map_err(|_| Error::TimedOut)?
    }

    async fn attempt(
        &self,
        client: &Client,
        url: &Url,
        limits: Limits,
        expected: Option<ExpectedDigest>,
        payload: Payload,
        deadline: tokio::time::Instant,
    ) -> Result<Vec<u8>, AttemptError> {
        let mut response = self.request(client, url, payload, deadline).await?;
        let status = response.status();
        if status == StatusCode::PROXY_AUTHENTICATION_REQUIRED {
            return Err(AttemptError::Final(Error::ProxyAuthenticationRequired));
        }
        if !status.is_success() {
            let err = Error::HttpStatus(status.as_u16());
            return Err(if transient(status) {
                AttemptError::Retryable(err)
            } else {
                AttemptError::Final(err)
            });
        }
        if response
            .content_length()
            .is_some_and(|n| n > limits.max_bytes as u64)
        {
            return Err(AttemptError::Final(Error::TooLarge));
        }
        let mut verification = expected.map(ExpectedDigest::start);
        let mut bytes = Vec::new();
        while let Some(chunk) = tokio::time::timeout(self.idle_timeout, response.chunk())
            .await
            .map_err(|_| AttemptError::Retryable(Error::TimedOut))?
            .map_err(|err| AttemptError::Final(http_error(err)))?
        {
            if chunk.len() > limits.max_bytes - bytes.len() {
                return Err(AttemptError::Final(Error::TooLarge));
            }
            if let Some(verification) = &mut verification {
                verification.update(&chunk);
            }
            bytes.extend_from_slice(&chunk);
        }
        if let Some(verification) = verification {
            verification.finish(&bytes).map_err(AttemptError::Final)?;
        }
        // Async timeouts cannot preempt synchronous hashing/copying. Never
        // return bytes successfully if that work consumed the time budget.
        if tokio::time::Instant::now() >= deadline {
            return Err(AttemptError::Final(Error::TimedOut));
        }
        Ok(bytes)
    }

    /// Request `url`, and follow redirects from it to the first response that
    /// is not one. Every call starts at `url`, so a retry is given new
    /// redirects and never reuses a target from an earlier attempt.
    async fn request(
        &self,
        client: &Client,
        url: &Url,
        payload: Payload,
        deadline: tokio::time::Instant,
    ) -> Result<reqwest::Response, AttemptError> {
        let (mut url, mut hops) = (url.clone(), 0);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(AttemptError::Final(Error::TimedOut));
            }
            let response = tokio::time::timeout(
                self.idle_timeout,
                client
                    .get(url.clone())
                    .header(ACCEPT_ENCODING, "identity")
                    .timeout(remaining)
                    .send(),
            )
            .await
            .map_err(|_| AttemptError::Retryable(Error::TimedOut))?
            .map_err(|err| {
                let mapped = http_error(err);
                if mapped == Error::TimedOut {
                    AttemptError::Retryable(mapped)
                } else {
                    AttemptError::Final(mapped)
                }
            })?;
            if !response.status().is_redirection() {
                return Ok(response);
            }
            hops += 1;
            url = self
                .redirect(&url, &response, hops, payload)
                .map_err(AttemptError::Final)?;
        }
    }

    fn redirect(
        &self,
        from: &Url,
        response: &reqwest::Response,
        hops: usize,
        payload: Payload,
    ) -> Result<Url, Error> {
        let next = response
            .headers()
            .get(LOCATION)
            .and_then(|location| location.to_str().ok())
            .and_then(|location| from.join(location).ok())
            .ok_or(Error::RedirectRejected)?;
        // Joined targets obey the same credential and authority rules.
        let next = parse_url(next.as_str()).map_err(|_| Error::RedirectRejected)?;
        let allowed = match &self.redirects {
            Redirects::Approved(origins) => origins.iter().any(|o| o.0 == next.origin()),
            // Only a loopback fixture request starts on HTTP, and it may only
            // stay on loopback; everything else must be HTTPS.
            Redirects::Https => match payload {
                Payload::Metadata => false,
                Payload::Artifact => {
                    next.scheme() == "https" || (from.scheme() == "http" && loopback(&next))
                }
            },
        };
        if hops > MAX_REDIRECTS || !allowed {
            return Err(Error::RedirectRejected);
        }
        Ok(next)
    }
}

/// A literal loopback IP; DNS names, including `localhost`, never qualify.
fn loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

fn parse_url(input: &str) -> Result<Url, Error> {
    let url = Url::parse(input).map_err(|_| Error::InvalidUrl)?;
    // Also reject empty userinfo (`https://@host`), which URL normalization
    // otherwise erases. Require an explicit absolute authority.
    let (_, rest) = input.split_once("://").ok_or(Error::InvalidUrl)?;
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .ok_or(Error::InvalidUrl)?;
    if authority.contains('@') || !url.username().is_empty() || url.password().is_some() {
        return Err(Error::UrlCredentials);
    }
    if authority.is_empty()
        || authority.contains('\\')
        || !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
    {
        return Err(Error::InvalidUrl);
    }
    Ok(url)
}

fn http_error(error: reqwest::Error) -> Error {
    if error.is_timeout() {
        return Error::TimedOut;
    }
    // Classify typed errors only: no formatting/string matching of sources
    // containing URLs, proxy credentials, certificate names, or filesystem paths.
    let mut source: Option<&(dyn StdError + 'static)> = Some(&error);
    while let Some(cause) = source {
        if matches!(
            cause.downcast_ref::<rustls::Error>(),
            Some(rustls::Error::InvalidCertificate(_) | rustls::Error::NoCertificatesPresented)
        ) {
            return Error::CertificateFailed;
        }
        // io::Error::source may skip its immediate inner error.
        source = if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            io.get_ref().map(|inner| inner as &dyn StdError)
        } else {
            cause.source()
        };
    }
    if error.is_connect() {
        // reqwest cannot reliably distinguish a proxy CONNECT failure from an
        // origin connection failure. Give a neutral hint, not false attribution.
        Error::ConnectionFailed
    } else {
        Error::RequestFailed
    }
}

#[cfg(test)]
mod tests;
