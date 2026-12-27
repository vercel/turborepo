//! Process-wide rustls crypto provider configuration.
//!
//! The process installs the `aws-lc-rs` provider as its rustls default. It
//! supports P-521 (`secp521r1`) ECDSA certificate chains natively, which the
//! `ring` provider cannot verify; without it a chain with a P-521 issuer fails
//! with `UnsupportedSignatureAlgorithmForPublicKeyContext` behind TLS
//! inspection setups such as Cloudflare Zero Trust / WARP (see
//! <https://github.com/vercel/turborepo/issues/13035>).

use std::sync::Once;

use rustls::crypto::CryptoProvider;

static INSTALL: Once = Once::new();

/// Ensures a rustls `CryptoProvider` capable of verifying P-521 certificate
/// chains is installed as the process-wide default.
///
/// reqwest (and any other rustls consumer in the process) picks up the default
/// provider via `CryptoProvider::get_default()`, so installing it once here
/// fixes every TLS client we build. The work happens at most once and is cheap
/// to call repeatedly. If another provider has already been installed we leave
/// it in place rather than fighting over the global default.
pub fn ensure_crypto_provider() {
    INSTALL.call_once(|| {
        if CryptoProvider::get_default().is_some() {
            return;
        }
        // Ignore the error: the only failure mode is that another thread
        // installed a default between the check above and here, which is fine.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}
