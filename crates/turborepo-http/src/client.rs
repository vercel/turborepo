#![allow(clippy::disallowed_methods)]

use std::time::Duration;
#[cfg(feature = "rustls-tls")]
use std::{env, io::Cursor, path::Path};

use reqwest::{ClientBuilder, redirect::Policy};
#[cfg(feature = "rustls-tls")]
use rustls::pki_types::{CertificateDer, pem::PemObject};
#[cfg(feature = "rustls-tls")]
use rustls_pemfile::{self, Item};

/// The roots a client verifies a server's certificate against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Certificates {
    /// The platform's certificate store, falling back to the bundled Mozilla
    /// roots when the platform store cannot be read, as on a locked-down
    /// Windows machine. Setting `SSL_CERT_FILE` or `SSL_CERT_DIR` makes the
    /// platform loader read those paths instead of the platform store.
    Platform,
    /// The bundled Mozilla roots plus the roots named by `SSL_CERT_FILE` and
    /// `SSL_CERT_DIR`. Reading no platform store keeps building a client
    /// instant, which matters on macOS where it costs about 200ms.
    Bundled,
}

/// How much of a redirect chain a client follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redirects {
    /// Follow them, as HTTP clients do by default.
    Follow,
    /// Return the first response whatever its status. A credential that may
    /// only be sent to one origin depends on this.
    Refuse,
}

/// Whether a client decompresses a response body for the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decoding {
    /// Decode a compressed body, as HTTP clients do.
    Automatic,
    /// Hand the caller the bytes as they arrived. A digest over an artifact
    /// covers the bytes on the wire, so a decoded body could never match one.
    Raw,
}

/// Whether a client repeats a request on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retries {
    /// Repeat the protocol failures reqwest knows are safe to repeat.
    Protocol,
    /// Never repeat a request. A caller that counts its own attempts, pauses
    /// and deadline must not have one spent behind its back.
    Never,
}

/// Which TLS backend a client uses when the build has more than one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// Whatever the build selects, which is native-tls when reqwest's default
    /// backend is compiled in and rustls otherwise.
    Default,
    /// rustls, the backend whose root configuration this factory sets: the
    /// platform store, the bundled roots, and the roots named by
    /// `SSL_CERT_FILE` and `SSL_CERT_DIR`. A caller that promises to read those
    /// roots has to ask for it, because native-tls reads only the OS store on
    /// macOS and Windows.
    Rustls,
}

/// Everything a caller chooses about the client it asks for. Requests and
/// their own timeouts stay with the caller.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Which roots to verify certificates against.
    pub certificates: Certificates,
    /// Whether to follow redirects.
    pub redirects: Redirects,
    /// Whether to decompress a response body.
    pub decoding: Decoding,
    /// Whether to repeat a request.
    pub retries: Retries,
    /// Which TLS backend to use.
    pub backend: Backend,
    /// A bound on establishing a connection.
    pub connect_timeout: Option<Duration>,
    /// A bound on a whole request, which most callers set per request instead.
    pub timeout: Option<Duration>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            certificates: Certificates::Platform,
            redirects: Redirects::Follow,
            decoding: Decoding::Automatic,
            retries: Retries::Protocol,
            backend: Backend::Default,
            connect_timeout: None,
            timeout: None,
        }
    }
}

impl ClientConfig {
    /// Builds the client this config describes.
    ///
    /// The crypto provider is installed before anything is built, and a client
    /// asking for the platform store that cannot be read is rebuilt against the
    /// bundled roots, with one warning saying so.
    pub fn build(&self) -> Result<reqwest::Client, reqwest::Error> {
        match build(self) {
            Ok(client) => Ok(client),
            Err(error) if self.certificates == Certificates::Platform => {
                tracing::warn!(
                    "System certificate store is unavailable ({error}), using bundled certificates"
                );
                build(&ClientConfig {
                    certificates: Certificates::Bundled,
                    ..self.clone()
                })
            }
            Err(error) => Err(error),
        }
    }
}

fn build(config: &ClientConfig) -> Result<reqwest::Client, reqwest::Error> {
    let mut builder = reqwest::Client::builder();
    #[cfg(feature = "rustls-tls")]
    {
        if config.backend == Backend::Rustls {
            builder = builder.use_rustls_tls();
        }
        let platform = config.certificates == Certificates::Platform;
        builder = builder
            .tls_built_in_webpki_certs(true)
            .tls_built_in_native_certs(platform);
        // The platform loader already honours SSL_CERT_FILE and SSL_CERT_DIR,
        // so only the bundled policy reads them here. That is pure file I/O,
        // which keeps the fast path fast.
        if !platform {
            builder = add_env_certificates(builder);
        }
    }
    if let Some(timeout) = config.connect_timeout {
        builder = builder.connect_timeout(timeout);
    }
    if let Some(timeout) = config.timeout {
        builder = builder.timeout(timeout);
    }
    config.build_with(builder)
}

impl ClientConfig {
    /// Builds the client from a builder the caller owns, for a caller that
    /// brings its own roots or proxy settings.
    ///
    /// The policy this config states still applies, including the process
    /// crypto provider: a client that verifies a chain signed by a P-521
    /// issuer needs it, and a caller cannot know whether another client in the
    /// process built first. The caller's TLS and proxy configuration is its
    /// own.
    pub fn build_with(&self, builder: ClientBuilder) -> Result<reqwest::Client, reqwest::Error> {
        // Make sure rustls can verify P-521 certificate chains before building
        // anything: the default provider must support them for servers behind a
        // P-521 issuer. See `ensure_crypto_provider`.
        #[cfg(feature = "rustls-tls")]
        crate::ensure_crypto_provider();

        self.apply(builder).build()
    }

    /// Applies what this config states about redirects, decoding, retries and
    /// certificate verification to a builder the caller owns.
    fn apply(&self, builder: ClientBuilder) -> ClientBuilder {
        // Nothing built here skips certificate or hostname verification, and
        // an injected builder cannot turn them off.
        #[cfg(feature = "rustls-tls")]
        let builder = builder
            .danger_accept_invalid_certs(false)
            .danger_accept_invalid_hostnames(false);
        let builder = match self.redirects {
            Redirects::Follow => builder,
            // A refused hop is the response itself: no second request follows
            // it, and no referer is added.
            Redirects::Refuse => builder.redirect(Policy::none()),
        };
        let builder = match self.decoding {
            Decoding::Automatic => builder,
            // These methods exist even when the compression features are off,
            // so a crate elsewhere in the graph enabling one cannot start
            // decoding bytes a caller digests as they arrive.
            Decoding::Raw => builder.no_gzip().no_brotli().no_deflate().no_zstd(),
        };
        match self.retries {
            Retries::Protocol => builder,
            Retries::Never => builder.retry(reqwest::retry::never()),
        }
    }
}

/// Loads root certificates from `SSL_CERT_FILE` and `SSL_CERT_DIR` into
/// `builder`.
#[cfg(feature = "rustls-tls")]
fn add_env_certificates(mut builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    if let Ok(cert_file) = env::var("SSL_CERT_FILE") {
        match std::fs::read(&cert_file) {
            Ok(pem) if !pem.is_empty() => {
                builder = append_certificates_from_bytes(builder, &pem, Path::new(&cert_file));
            }
            Ok(_) => {}
            Err(e) => {
                tracing::debug!("Failed to read SSL_CERT_FILE ({cert_file}): {e}");
            }
        }
    }

    if let Ok(cert_dir) = env::var("SSL_CERT_DIR")
        && let Ok(entries) = std::fs::read_dir(&cert_dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && let Ok(pem) = std::fs::read(&path)
                && !pem.is_empty()
            {
                builder = append_certificates_from_bytes(builder, &pem, path.as_path());
            }
        }
    }

    builder
}

#[cfg(feature = "rustls-tls")]
fn append_certificates_from_bytes(
    mut builder: reqwest::ClientBuilder,
    bytes: &[u8],
    source: &Path,
) -> reqwest::ClientBuilder {
    let mut cursor = Cursor::new(bytes);
    let mut added_any = false;
    let mut saw_item = false;
    for item in rustls_pemfile::read_all(&mut cursor) {
        saw_item = true;
        match item {
            Ok(Item::X509Certificate(cert_der)) => {
                let (with_root, added) = add_root_certificate(builder, cert_der.as_ref(), source);
                builder = with_root;
                added_any |= added;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::debug!(
                    "Failed to parse certificates from {}: {e}",
                    source.display()
                );
            }
        }
    }

    if added_any {
        return builder;
    }

    // A file that is one certificate with no other PEM section in it: a bare
    // DER file, or a PEM block the reader above could not itemize.
    if let Ok(cert_der) = CertificateDer::from_pem_slice(bytes) {
        let (with_root, _) = add_root_certificate(builder, cert_der.as_ref(), source);
        return with_root;
    }
    let (with_der, added) = add_root_certificate(builder, bytes, source);
    if added {
        return with_der;
    }

    if saw_item {
        tracing::debug!("No X509 certificates found in {}", source.display());
    } else {
        tracing::debug!("No certificates found in {}", source.display());
    }
    with_der
}

/// Adds one root certificate, and reports whether it was added.
///
/// The certificate is offered to a trust store first, because that is the
/// parser a client reaches at build time: a root the store rejects, such as a
/// PEM block whose DER is truncated, would otherwise fail the whole client
/// instead of being left out.
#[cfg(feature = "rustls-tls")]
fn add_root_certificate(
    builder: reqwest::ClientBuilder,
    cert_der: &[u8],
    source: &Path,
) -> (reqwest::ClientBuilder, bool) {
    if let Err(e) = rustls::RootCertStore::empty().add(cert_der.to_vec().into()) {
        tracing::debug!("Skipping a root certificate in {}: {e}", source.display());
        return (builder, false);
    }
    match reqwest::Certificate::from_der(cert_der) {
        Ok(cert) => (builder.add_root_certificate(cert), true),
        Err(e) => {
            tracing::debug!(
                "Failed to parse DER certificate from {}: {e}",
                source.display()
            );
            (builder, false)
        }
    }
}
