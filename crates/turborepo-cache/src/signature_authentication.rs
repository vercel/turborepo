#![allow(clippy::disallowed_methods)]

use std::{env, io::Read};

use base64::{Engine, prelude::BASE64_STANDARD};
use hmac::{Hmac, Mac};
use os_str_bytes::OsStringBytes;
use sha2::Sha256;
use thiserror::Error;

type HmacSha256 = Hmac<Sha256>;

pub(crate) const MIN_SIGNATURE_KEY_LENGTH: usize = 32;
/// The variable a run takes its artifact signing key from.
pub(crate) const SIGNATURE_KEY_ENV_VAR: &str = "TURBO_REMOTE_CACHE_SIGNATURE_KEY";
const SIGNATURE_MESSAGE_PREFIX: &[u8] = b"artifact-signature:v2";

#[derive(Debug, Error)]
pub enum SignatureError {
    #[error(
        "signature secret key not found. You must specify a secret key in the \
         TURBO_REMOTE_CACHE_SIGNATURE_KEY environment variable"
    )]
    NoSignatureSecretKey,
    #[error(
        "TURBO_REMOTE_CACHE_SIGNATURE_KEY is too short ({got} {got_unit}). A minimum of {min} \
         bytes is required for cryptographic strength."
    )]
    SignatureKeyTooShort {
        got: usize,
        got_unit: &'static str,
        min: usize,
    },
    #[error("serialization error: {0}")]
    SerializationError(#[from] serde_json::Error),
    #[error("base64 encoding error: {0}")]
    Base64EncodingError(#[from] base64::DecodeError),
    #[error(transparent)]
    Hmac(#[from] hmac::digest::InvalidLength),
    #[error("I/O error while reading artifact body for signing: {source}")]
    Io {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug)]
pub(crate) struct ArtifactSignatureAuthenticator {
    pub(crate) team_id: Vec<u8>,
    // Read once, when the remote store is built. `None` when the environment
    // sets no key, which signing reports at the artifact rather than at build.
    secret_key: Option<Vec<u8>>,
}

impl ArtifactSignatureAuthenticator {
    /// Reads the signing key once, so every artifact a run signs or verifies
    /// uses the key the run started with, and the length check made when the
    /// store was built applies to that same key.
    pub(crate) fn from_env(team_id: Vec<u8>) -> Self {
        Self::new(
            team_id,
            env::var_os(SIGNATURE_KEY_ENV_VAR).map(OsStringBytes::into_raw_vec),
        )
    }

    pub(crate) fn new(team_id: Vec<u8>, secret_key: Option<Vec<u8>>) -> Self {
        Self {
            team_id,
            secret_key,
        }
    }

    pub(crate) fn validate_key_length(&self) -> Result<(), SignatureError> {
        let key = self.secret_key()?;
        if key.len() < MIN_SIGNATURE_KEY_LENGTH {
            let len = key.len();
            return Err(SignatureError::SignatureKeyTooShort {
                got: len,
                got_unit: if len == 1 { "byte" } else { "bytes" },
                min: MIN_SIGNATURE_KEY_LENGTH,
            });
        }
        Ok(())
    }

    // HMAC_SHA256 has no key length limit, although it's generally recommended
    // to keep key length under 64 bytes since anything longer is hashed using
    // SHA-256.
    fn secret_key(&self) -> Result<&[u8], SignatureError> {
        self.secret_key
            .as_deref()
            .ok_or(SignatureError::NoSignatureSecretKey)
    }

    /// Writes every field that precedes the artifact body. The body is the
    /// final length-prefixed field, so knowing `body_len` up front lets
    /// callers stream the body in bounded chunks instead of holding the whole
    /// artifact in memory.
    fn start_tag_generator(
        &self,
        hash: &[u8],
        body_len: u64,
    ) -> Result<HmacSha256, SignatureError> {
        let mut mac = HmacSha256::new_from_slice(self.secret_key()?)?;
        update_message_field(&mut mac, SIGNATURE_MESSAGE_PREFIX);
        update_message_field(&mut mac, hash);
        update_message_field(&mut mac, &self.team_id);
        mac.update(&body_len.to_le_bytes());

        Ok(mac)
    }

    fn get_tag_generator(
        &self,
        hash: &[u8],
        artifact_body: &[u8],
    ) -> Result<HmacSha256, SignatureError> {
        let mut mac = self.start_tag_generator(hash, artifact_body.len() as u64)?;
        mac.update(artifact_body);

        Ok(mac)
    }

    /// Starts an incremental tag computation for a body that will be fed in
    /// chunks, e.g. while a download streams to disk.
    pub(crate) fn start_streaming_tag(
        &self,
        hash: &[u8],
        body_len: u64,
    ) -> Result<StreamingTag, SignatureError> {
        Ok(StreamingTag {
            mac: self.start_tag_generator(hash, body_len)?,
        })
    }

    /// Computes the tag for a body that is read in bounded chunks rather than
    /// held in memory all at once.
    #[tracing::instrument(skip_all)]
    pub(crate) fn generate_tag_reader(
        &self,
        hash: &[u8],
        mut artifact_body: impl Read,
        body_len: u64,
    ) -> Result<String, SignatureError> {
        let tag = self.start_streaming_tag(hash, body_len)?;
        let tag = tag.update_from_reader(&mut artifact_body)?;
        Ok(tag.finalize_tag())
    }

    /// Validates a body that is read in bounded chunks rather than held in
    /// memory all at once.
    #[tracing::instrument(skip_all)]
    pub(crate) fn validate_reader(
        &self,
        hash: &[u8],
        mut artifact_body: impl Read,
        body_len: u64,
        expected_tag: &str,
    ) -> Result<bool, SignatureError> {
        let tag = self.start_streaming_tag(hash, body_len)?;
        let tag = tag.update_from_reader(&mut artifact_body)?;
        tag.verify(expected_tag)
    }

    #[cfg(test)]
    #[tracing::instrument(skip_all)]
    pub(crate) fn generate_tag_bytes(
        &self,
        hash: &[u8],
        artifact_body: &[u8],
    ) -> Result<Vec<u8>, SignatureError> {
        let mac = self.get_tag_generator(hash, artifact_body)?;
        let hmac_output = mac.finalize();
        Ok(hmac_output.into_bytes().to_vec())
    }

    #[tracing::instrument(skip_all)]
    pub(crate) fn generate_tag(
        &self,
        hash: &[u8],
        artifact_body: &[u8],
    ) -> Result<String, SignatureError> {
        let hmac_ctx = self.get_tag_generator(hash, artifact_body)?;
        let hmac_output = hmac_ctx.finalize();
        Ok(BASE64_STANDARD.encode(hmac_output.into_bytes()))
    }

    #[cfg(test)]
    #[tracing::instrument(skip_all)]
    pub(crate) fn validate(
        &self,
        hash: &[u8],
        artifact_body: &[u8],
        expected_tag: &str,
    ) -> Result<bool, SignatureError> {
        let mac = self.get_tag_generator(hash, artifact_body)?;

        let expected_bytes = BASE64_STANDARD.decode(expected_tag)?;
        Ok(mac.verify_slice(&expected_bytes).is_ok())
    }
}

fn update_message_field(mac: &mut HmacSha256, field: &[u8]) {
    mac.update(&(field.len() as u64).to_le_bytes());
    mac.update(field);
}

/// An in-progress tag computation over an artifact body that arrives in
/// bounded chunks. Produced by
/// [`ArtifactSignatureAuthenticator::start_streaming_tag`], which has already
/// absorbed the fixed message fields and the body's length prefix.
pub(crate) struct StreamingTag {
    mac: HmacSha256,
}

impl StreamingTag {
    pub(crate) fn update(&mut self, chunk: &[u8]) {
        self.mac.update(chunk);
    }

    pub(crate) fn update_from_reader(
        mut self,
        mut reader: impl Read,
    ) -> Result<Self, SignatureError> {
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buffer).map_err(|source| {
                crate::signature_authentication::SignatureError::Io {
                    operation: "update_from_reader",
                    source,
                }
            })?;
            if n == 0 {
                break;
            }
            self.mac.update(&buffer[..n]);
        }
        Ok(self)
    }

    pub(crate) fn finalize_tag(self) -> String {
        let output = self.mac.finalize();
        BASE64_STANDARD.encode(output.into_bytes())
    }

    pub(crate) fn verify(self, expected_tag: &str) -> Result<bool, SignatureError> {
        let expected_bytes = BASE64_STANDARD.decode(expected_tag)?;
        Ok(self.mac.verify_slice(&expected_bytes).is_ok())
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;

    use super::*;

    impl ArtifactSignatureAuthenticator {
        pub(crate) fn validate_tag(
            &self,
            hash: &[u8],
            artifact_body: &[u8],
            expected_tag: &[u8],
        ) -> Result<bool, SignatureError> {
            let mac = self.get_tag_generator(hash, artifact_body)?;

            Ok(mac.verify_slice(expected_tag).is_ok())
        }
    }

    struct TestCase {
        secret_key: &'static str,
        team_id: &'static [u8],
        artifact_hash: &'static [u8],
        artifact_body: &'static [u8],
    }

    fn get_test_cases() -> Vec<TestCase> {
        vec![
            TestCase {
                secret_key: "x3vq8mFz0J",
                team_id: b"tH7sL1Rn9K",
                artifact_hash: b"d5b7e4688f",
                artifact_body: &[5, 72, 219, 39, 156],
            },
            TestCase {
                secret_key: "r8cP5sTn0Y",
                team_id: b"sL2vM9Qj1D",
                artifact_hash: b"a1c8f3e3d7",
                artifact_body: &[128, 234, 49, 67, 96],
            },
            TestCase {
                secret_key: "g4kS2nDv6L",
                team_id: b"mB8pF9hJ0X",
                artifact_hash: b"f2e6d4a2c1",
                artifact_body: &[217, 88, 71, 16, 53],
            },
            TestCase {
                secret_key: "j0fT3qPz6N",
                team_id: b"cH1rK7vD5B",
                artifact_hash: b"e8a5c7f0b2",
                artifact_body: &[202, 12, 104, 90, 182],
            },
            TestCase {
                secret_key: "w1xM5bVz2Q",
                team_id: b"sL9cJ0nK7F",
                artifact_hash: b"c4e6f9a1d8",
                artifact_body: &[67, 93, 241, 78, 192],
            },
            TestCase {
                secret_key: "f9gD2tNc8K",
                team_id: b"pJ1xL6rF0V",
                artifact_hash: b"b3a9c5e8f7",
                artifact_body: &[23, 160, 36, 208, 97],
            },
            TestCase {
                secret_key: "k5nB1tLc9Z",
                team_id: b"wF0xV8jP7G",
                artifact_hash: b"e7a9c1b8f6",
                artifact_body: &[237, 148, 107, 51, 241],
            },
            TestCase {
                secret_key: "d8mR2vZn5X",
                team_id: b"kP6cV1jN7T",
                artifact_hash: b"f2c8e7b6a1",
                artifact_body: &[128, 36, 180, 67, 230],
            },
            TestCase {
                secret_key: "p4kS5nHv3L",
                team_id: b"tR1cF2bD0M",
                artifact_hash: b"d5b8e4f3c9",
                artifact_body: &[47, 161, 218, 119, 223],
            },
            TestCase {
                secret_key: "j5nG1bDv6X",
                team_id: b"tH8rK0pJ3L",
                artifact_hash: b"e3c5a9b2f1",
                artifact_body: &[188, 245, 109, 12, 167],
            },
            TestCase {
                secret_key: "f2cB1tLm9X",
                team_id: b"rG7sK0vD4N",
                artifact_hash: b"b5a9c8e3f6",
                artifact_body: &[205, 154, 83, 60, 27],
            },
            TestCase {
                secret_key: "t1sN2mFj8Z",
                team_id: b"pK3cH7rD6B",
                artifact_hash: b"d4e9c1f7b6",
                artifact_body: &[226, 245, 85, 79, 136],
            },
            TestCase {
                secret_key: "h5jM3pZv8X",
                team_id: b"dR1bF2cK6L",
                artifact_hash: b"f2e6d5b1c8",
                artifact_body: &[70, 184, 71, 150, 238],
            },
            TestCase {
                secret_key: "n0cT2bDk9J",
                team_id: b"pJ3sF6rM8N",
                artifact_hash: b"e4a9d7c1f8",
                artifact_body: &[240, 130, 13, 167, 75],
            },
            TestCase {
                secret_key: "b2dV6kPf9X",
                team_id: b"tN3cH7mK8J",
                artifact_hash: b"c9e3d7b6f8",
                artifact_body: &[58, 42, 80, 138, 189],
            },
        ]
    }

    #[test]
    fn test_signatures() -> Result<()> {
        for test_case in get_test_cases() {
            test_signature(test_case)?;
        }
        Ok(())
    }

    #[test]
    fn test_streaming_tag_matches_in_memory_tag() -> Result<()> {
        let signature = ArtifactSignatureAuthenticator::new(
            b"team-stream".to_vec(),
            Some(b"streaming-secret-key-that-is-long-enough".to_vec()),
        );

        // A body larger than the reader's internal chunk size, with bytes
        // that do not repeat so chunk boundaries cannot mask ordering bugs.
        let mut body = Vec::with_capacity(300_000);
        let mut state: u64 = 0x853c49e6748fea9b;
        for _ in 0..300_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            body.push((state >> 32) as u8);
        }

        let expected = signature.generate_tag(b"stream-hash", &body)?;
        let streamed =
            signature.generate_tag_reader(b"stream-hash", &body[..], body.len() as u64)?;
        assert_eq!(expected, streamed);

        assert!(signature.validate_reader(
            b"stream-hash",
            &body[..],
            body.len() as u64,
            &expected
        )?);

        // An incremental tag fed with irregular chunk sizes must agree too.
        let mut tag = signature.start_streaming_tag(b"stream-hash", body.len() as u64)?;
        for chunk in body.chunks(7_777) {
            tag.update(chunk);
        }
        assert!(tag.verify(&expected)?);

        // Tampering with a single byte must fail validation.
        let mut tampered = body.clone();
        tampered[150_000] ^= 0xFF;
        assert!(!signature.validate_reader(
            b"stream-hash",
            &tampered[..],
            tampered.len() as u64,
            &expected
        )?);

        Ok(())
    }

    #[test]
    fn test_streaming_tag_empty_body_matches_in_memory() -> Result<()> {
        let signature =
            ArtifactSignatureAuthenticator::new(b"team".to_vec(), Some(b"key".to_vec()));
        let expected = signature.generate_tag(b"hash", b"")?;
        assert_eq!(
            signature.generate_tag_reader(b"hash", &b""[..], 0)?,
            expected
        );
        assert!(signature.validate_reader(b"hash", &b""[..], 0, &expected)?);
        Ok(())
    }

    fn test_signature(test_case: TestCase) -> Result<()> {
        let secret_key = test_case.secret_key.as_bytes().to_vec();
        let signature =
            ArtifactSignatureAuthenticator::new(test_case.team_id.to_vec(), Some(secret_key));

        let hash = test_case.artifact_hash;
        let artifact_body = &test_case.artifact_body;
        let tag = signature.generate_tag_bytes(hash, artifact_body)?;

        assert!(signature.validate_tag(hash, artifact_body, tag.as_ref())?);

        // Generate some bad tag that is not correct
        let bad_tag = BASE64_STANDARD.encode(b"bad tag");
        assert!(!signature.validate(hash, artifact_body, &bad_tag)?);

        // Use a different key and confirm the original tag is no longer valid
        let different_signature = ArtifactSignatureAuthenticator::new(
            test_case.team_id.to_vec(),
            Some(b"some other key".to_vec()),
        );

        assert!(!different_signature.validate_tag(hash, artifact_body, tag.as_ref())?);

        // Generate new tag with the different key
        let tag = different_signature.generate_tag(hash, artifact_body)?;

        // Confirm it's valid with the same key
        assert!(different_signature.validate(hash, artifact_body, &tag)?);
        Ok(())
    }

    #[test]
    fn test_key_too_short_rejected() {
        let auth = ArtifactSignatureAuthenticator::new(
            b"team".to_vec(),
            Some(b"only31bytes_padded_to_31_bytes!".to_vec()),
        );
        assert_eq!(auth.secret_key().unwrap().len(), 31);

        let err = auth.validate_key_length().unwrap_err();
        assert!(
            matches!(
                err,
                SignatureError::SignatureKeyTooShort {
                    got: 31,
                    got_unit: "bytes",
                    min: 32
                }
            ),
            "expected SignatureKeyTooShort, got: {err:?}"
        );
    }

    #[test]
    fn test_key_exactly_32_bytes_accepted() {
        let auth = ArtifactSignatureAuthenticator::new(
            b"team".to_vec(),
            Some(b"exactly_32_bytes_long_key_value!".to_vec()),
        );
        assert_eq!(auth.secret_key().unwrap().len(), 32);
        auth.validate_key_length().unwrap();
    }

    #[test]
    fn test_key_longer_than_32_bytes_accepted() {
        let auth = ArtifactSignatureAuthenticator::new(
            b"team".to_vec(),
            Some(b"this_key_is_definitely_longer_than_32_bytes_total".to_vec()),
        );
        assert!(auth.secret_key().unwrap().len() > 32);
        auth.validate_key_length().unwrap();
    }

    #[test]
    fn test_short_key_still_works_for_signing() {
        // Without the future flag, short keys must still work (backward compat)
        let auth = ArtifactSignatureAuthenticator::new(b"team".to_vec(), Some(b"short".to_vec()));
        let tag = auth.generate_tag(b"hash", b"body").unwrap();
        assert!(auth.validate(b"hash", b"body", &tag).unwrap());
    }

    #[test]
    fn test_signature_fields_are_separated() {
        let secret_key = b"shared signing key".to_vec();
        let attacker =
            ArtifactSignatureAuthenticator::new(b"team_abc".to_vec(), Some(secret_key.clone()));
        let victim = ArtifactSignatureAuthenticator::new(b"team_ab".to_vec(), Some(secret_key));

        let tag = attacker.generate_tag(b"0123456789abcdef", b"body").unwrap();

        assert!(
            !victim
                .validate(b"0123456789abcdef", b"cbody", &tag)
                .unwrap()
        );
    }
}
