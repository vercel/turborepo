//! How Turborepo builds the outbound HTTP clients it makes requests with.
//!
//! One factory owns everything a client shares: the rustls crypto provider used
//! to verify certificate chains, the certificate policy and its fallback to the
//! bundled roots, the roots named by `SSL_CERT_FILE` and `SSL_CERT_DIR`,
//! redirect handling, body decoding, retries, and timeouts. A caller states
//! what it needs in a [`ClientConfig`] and keeps its own requests and API
//! calls.
//!
//! The `rustls-tls` feature is what gives a client its TLS configuration, so
//! without it both certificate policies produce the same client.
#![allow(clippy::disallowed_macros)]

mod client;
mod crypto;

pub use client::{Backend, Certificates, ClientConfig, Decoding, Redirects, Retries};
pub use crypto::ensure_crypto_provider;
#[cfg(feature = "test-support")]
pub mod test_support;
