#![allow(clippy::disallowed_methods)]

use std::time::Duration;
#[cfg(feature = "rustls-tls")]
use std::{env, io::Cursor, path::Path};

use reqwest::redirect::Policy;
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

/// Everything a caller chooses about the client it asks for. Requests and
/// their own timeouts stay with the caller.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Which roots to verify certificates against.
    pub certificates: Certificates,
    /// Whether to follow redirects.
    pub redirects: Redirects,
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
    // Make sure rustls can verify P-521 certificate chains before building
    // anything: ring on its own cannot, which breaks servers behind a P-521
    // issuer. See `ensure_crypto_provider`.
    #[cfg(feature = "rustls-tls")]
    crate::ensure_crypto_provider();

    let mut builder = reqwest::Client::builder();
    if config.redirects == Redirects::Refuse {
        builder = builder.redirect(Policy::none());
    }
    #[cfg(feature = "rustls-tls")]
    {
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
    builder.build()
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
                match reqwest::Certificate::from_der(&cert_der) {
                    Ok(cert) => {
                        builder = builder.add_root_certificate(cert);
                        added_any = true;
                    }
                    Err(e) => {
                        tracing::debug!(
                            "Failed to parse DER certificate from {}: {e}",
                            source.display()
                        );
                    }
                }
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

    if let Ok(cert) = reqwest::Certificate::from_pem(bytes) {
        return builder.add_root_certificate(cert);
    }

    if let Ok(cert) = reqwest::Certificate::from_der(bytes) {
        return builder.add_root_certificate(cert);
    }

    if saw_item {
        tracing::debug!("No X509 certificates found in {}", source.display());
    } else {
        tracing::debug!("No certificates found in {}", source.display());
    }
    builder
}
