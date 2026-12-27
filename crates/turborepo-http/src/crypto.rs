//! Process-wide rustls crypto provider configuration.
//!
//! rustls' default `ring` crypto provider has no support for P-521
//! (`secp521r1`) ECDSA at all. As a result, any TLS certificate chain that
//! contains a P-521 issuer is rejected during verification with
//! `UnsupportedSignatureAlgorithmForPublicKeyContext`, even though curl, Node,
//! and the OS-native TLS stacks happily accept the same chain. This shows up in
//! the wild against remote caches behind Cloudflare Zero Trust / WARP TLS
//! inspection, where the inspecting CA is a P-521 ECDSA certificate (see
//! <https://github.com/vercel/turborepo/issues/13035>).
//!
//! `ring` cannot verify P-521 signatures, so we install a process-wide
//! `CryptoProvider` that keeps `ring` for everything it already does and only
//! adds the three P-521 certificate-signature verification algorithms. This is
//! the narrowest change that fixes the chain while leaving cipher suites, key
//! exchange, and handshake signing untouched.

use std::sync::Once;

use p521::ecdsa::{Signature, VerifyingKey, signature::hazmat::PrehashVerifier};
use rustls::{
    SignatureScheme,
    crypto::{CryptoProvider, WebPkiSupportedAlgorithms},
    pki_types::{
        AlgorithmIdentifier, InvalidSignature, SignatureVerificationAlgorithm,
        alg_id::{ECDSA_P521, ECDSA_SHA256, ECDSA_SHA384, ECDSA_SHA512},
    },
};
use sha2::{Digest, Sha256, Sha384, Sha512};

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
        let _ = provider_with_p521().install_default();
    });
}

/// Builds a `ring`-based provider whose certificate signature verification
/// algorithms are augmented with P-521 implementations.
fn provider_with_p521() -> CryptoProvider {
    let base = rustls::crypto::ring::default_provider();
    CryptoProvider {
        signature_verification_algorithms: signature_algorithms_with_p521(
            base.signature_verification_algorithms,
        ),
        ..base
    }
}

/// Returns `ring`'s supported signature algorithms with the three P-521 ECDSA
/// verification algorithms (SHA-256/384/512) added. `ring` never supplies P-521
/// algorithms, so these are purely additive.
fn signature_algorithms_with_p521(
    ring_algs: WebPkiSupportedAlgorithms,
) -> WebPkiSupportedAlgorithms {
    const P521_ALGS: &[&dyn SignatureVerificationAlgorithm] =
        &[ECDSA_P521_SHA256, ECDSA_P521_SHA384, ECDSA_P521_SHA512];

    // `all` is used to verify signatures within the certificate chain (the
    // P-521 issuer case from the bug report).
    let mut all: Vec<&'static dyn SignatureVerificationAlgorithm> = ring_algs.all.to_vec();
    all.extend_from_slice(P521_ALGS);

    // `mapping` is used to verify the server's handshake signature, keyed by the
    // TLS `SignatureScheme`. Add P-521 so endpoints presenting a P-521 leaf can
    // complete the handshake too. ECDSA_NISTP521_SHA512 is the only ECDSA P-521
    // scheme defined by TLS.
    let mut mapping = ring_algs.mapping.to_vec();
    mapping.push((
        SignatureScheme::ECDSA_NISTP521_SHA512,
        const { &[ECDSA_P521_SHA512] },
    ));

    WebPkiSupportedAlgorithms {
        all: Box::leak(all.into_boxed_slice()),
        mapping: Box::leak(mapping.into_boxed_slice()),
    }
}

/// P-521's field is 66 bytes, which bounds the digest a signature covers.
const FIELD_BYTES: usize = 66;

/// The hash a P-521 signature is computed over.
#[derive(Debug)]
enum DigestKind {
    Sha256,
    Sha384,
    Sha512,
}

impl DigestKind {
    /// `message`'s digest as the P-521 field element ECDSA verifies against.
    ///
    /// A digest shorter than the field is an integer with leading zero bits, so
    /// placing it in the field's low bytes leaves its value unchanged.
    fn field_element(&self, message: &[u8]) -> [u8; FIELD_BYTES] {
        let mut field = [0u8; FIELD_BYTES];
        match self {
            DigestKind::Sha256 => {
                field[FIELD_BYTES - 32..].copy_from_slice(&Sha256::digest(message));
            }
            DigestKind::Sha384 => {
                field[FIELD_BYTES - 48..].copy_from_slice(&Sha384::digest(message));
            }
            DigestKind::Sha512 => {
                field[FIELD_BYTES - 64..].copy_from_slice(&Sha512::digest(message));
            }
        }
        field
    }
}

/// P-521 ECDSA signature verification over a SHA-2 digest. `ring` implements
/// P-256 and P-384 only, so the P-521 cases it refuses are handled here.
#[derive(Debug)]
struct P521Ecdsa {
    public_key_alg_id: AlgorithmIdentifier,
    signature_alg_id: AlgorithmIdentifier,
    digest: DigestKind,
}

impl SignatureVerificationAlgorithm for P521Ecdsa {
    fn verify_signature(
        &self,
        public_key: &[u8],
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), InvalidSignature> {
        // RFC 5480 section 2.2: an EC public key is an uncompressed (0x04) or
        // compressed (0x02, 0x03) SEC1 point, and nothing else is acceptable.
        match public_key.first() {
            Some(0x04) | Some(0x02) | Some(0x03) => {}
            _ => return Err(InvalidSignature),
        }
        let key = VerifyingKey::from_sec1_bytes(public_key).map_err(|_| InvalidSignature)?;
        let signature = Signature::from_der(signature).map_err(|_| InvalidSignature)?;
        key.verify_prehash(&self.digest.field_element(message), &signature)
            .map_err(|_| InvalidSignature)
    }

    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        self.public_key_alg_id
    }

    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        self.signature_alg_id
    }
}

static ECDSA_P521_SHA256: &dyn SignatureVerificationAlgorithm = &P521Ecdsa {
    public_key_alg_id: ECDSA_P521,
    signature_alg_id: ECDSA_SHA256,
    digest: DigestKind::Sha256,
};

static ECDSA_P521_SHA384: &dyn SignatureVerificationAlgorithm = &P521Ecdsa {
    public_key_alg_id: ECDSA_P521,
    signature_alg_id: ECDSA_SHA384,
    digest: DigestKind::Sha384,
};

static ECDSA_P521_SHA512: &dyn SignatureVerificationAlgorithm = &P521Ecdsa {
    public_key_alg_id: ECDSA_P521,
    signature_alg_id: ECDSA_SHA512,
    digest: DigestKind::Sha512,
};
