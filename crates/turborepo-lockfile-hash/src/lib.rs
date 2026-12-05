//! Byte-compatible hashing for normalized lockfile package closures.

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use capnp::{
    message::{Builder, HeapAllocator},
    traits::{Owned, SetterInput},
};

// `scripts/generate-capnp.sh` writes `proto_capnp.rs` from `proto.capnp`.
// Generated Cap'n Proto setters use infallible unwraps.
#[allow(dead_code, clippy::unwrap_used)]
mod proto_capnp {
    include!("proto_capnp.rs");
}

/// Failures while constructing the canonical Cap'n Proto message.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Cap'n Proto could not calculate the source message size.
    #[error("failed to calculate message size")]
    MessageSize(#[source] capnp::Error),
    /// Cap'n Proto could not write the canonical single-segment message.
    #[error("failed to canonicalize lockfile packages")]
    Canonicalize(#[source] capnp::Error),
}

/// Serializes `(key, version)` pairs in the supplied order.
/// Repository callers provide lexicographic `(key, version)` ordering;
/// compatibility wrappers intentionally preserve their supplied order.
pub fn canonical_builder<'a>(
    packages: impl ExactSizeIterator<Item = (&'a str, &'a str)>,
) -> Result<Builder<HeapAllocator>, Error> {
    let mut message = ::capnp::message::TypedBuilder::<
        proto_capnp::lock_file_packages::Owned,
        HeapAllocator,
    >::new_default();
    let mut builder = message.init_root();

    {
        let mut packages_builder = builder.reborrow().init_packages(packages.len() as u32);
        for (index, (key, version)) in packages.enumerate() {
            let mut output = packages_builder.reborrow().get(index as u32);
            output.set_key(key);
            output.set_version(version);
            output.set_found(true);
        }
    }

    canonicalize::<proto_capnp::lock_file_packages::Owned>(
        builder.total_size(),
        builder.reborrow_as_reader(),
    )
}

/// Returns the byte-compatible xxHash64 fingerprint as 16 lowercase hex chars.
/// Input order is preserved. Repository callers provide lexicographic
/// `(key, version)` ordering; compatibility wrappers preserve supplied order.
pub fn hash<'a>(
    packages: impl ExactSizeIterator<Item = (&'a str, &'a str)>,
) -> Result<String, Error> {
    let count = packages.len();
    if count == 0 {
        // Canonical single-segment encoding of an empty `LockFilePackages`
        // (root struct pointer -> empty composite list). Verified against
        // `canonical_builder` in unit tests.
        return Ok(String::from("459c029558afe716"));
    }

    // Collect only borrowed string references (zero string allocations) so we
    // can emit the fixed-layout canonical Cap'n Proto struct table followed by
    // the padded UTF-8 text payloads directly into `Xxh64` without building or
    // canonical-copying any Cap'n Proto segment buffers.
    let items: Vec<(&'a str, &'a str)> = packages.collect();
    if items.len() != count || count > (1usize << 27) {
        let message = canonical_builder(items.into_iter())?;
        debug_assert_eq!(message.get_segments_for_output().len(), 1);
        let bytes = message.get_segments_for_output()[0];
        return Ok(hex::encode(
            xxhash_rust::xxh64::xxh64(bytes, 0).to_be_bytes(),
        ));
    }

    // Compute exact total word count to ensure relative pointer offsets fit in
    // Cap'n Proto's signed 30-bit word offset (otherwise fall back).
    let Some(list_words) = count.checked_mul(3) else {
        let message = canonical_builder(items.into_iter())?;
        let bytes = message.get_segments_for_output()[0];
        return Ok(hex::encode(
            xxhash_rust::xxh64::xxh64(bytes, 0).to_be_bytes(),
        ));
    };
    let mut text_cursor: usize = 3 + list_words;
    let mut total_text_words: usize = 0;
    for &(key, version) in &items {
        let kw = (key.len() + 1).div_ceil(8);
        let vw = (version.len() + 1).div_ceil(8);
        total_text_words = total_text_words.saturating_add(kw).saturating_add(vw);
    }
    if text_cursor.saturating_add(total_text_words) >= (1usize << 29) {
        let message = canonical_builder(items.into_iter())?;
        let bytes = message.get_segments_for_output()[0];
        return Ok(hex::encode(
            xxhash_rust::xxh64::xxh64(bytes, 0).to_be_bytes(),
        ));
    }

    // Stack-buffered streamer so `Xxh64` always ingests large aligned chunks
    // instead of tiny 8-byte updates.
    struct BufferedXxh64 {
        hasher: xxhash_rust::xxh64::Xxh64,
        buf: [u8; 4096],
        len: usize,
    }

    impl BufferedXxh64 {
        fn new() -> Self {
            Self {
                hasher: xxhash_rust::xxh64::Xxh64::new(0),
                buf: [0u8; 4096],
                len: 0,
            }
        }

        #[inline]
        fn flush(&mut self) {
            if self.len > 0 {
                self.hasher.update(&self.buf[..self.len]);
                self.len = 0;
            }
        }

        #[inline]
        fn push_word(&mut self, word: u64) {
            if self.len + 8 > self.buf.len() {
                self.flush();
            }
            self.buf[self.len..self.len + 8].copy_from_slice(&word.to_le_bytes());
            self.len += 8;
        }

        #[inline]
        fn push_bytes(&mut self, bytes: &[u8]) {
            if self.len + bytes.len() <= self.buf.len() {
                self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
                self.len += bytes.len();
            } else {
                self.flush();
                if bytes.len() >= self.buf.len() {
                    self.hasher.update(bytes);
                } else {
                    self.buf[..bytes.len()].copy_from_slice(bytes);
                    self.len = bytes.len();
                }
            }
        }

        fn finish(mut self) -> u64 {
            self.flush();
            self.hasher.digest()
        }
    }

    const ZERO_WORD: [u8; 8] = [0u8; 8];

    let mut out = BufferedXxh64::new();

    // Word 0: root struct pointer for LockFilePackages (0 data words, 1 pointer
    // word, offset 0).
    out.push_word(1u64 << 48);
    // Word 1: composite list pointer (kind=1, offset=0, elem_size=7,
    // word_count=3*count).
    out.push_word(1u64 | (7u64 << 32) | ((list_words as u64) << 35));
    // Word 2: composite list struct tag (kind=0, elem_count=count, data_words=1,
    // pointer_words=2).
    out.push_word(((count as u64) << 2) | (1u64 << 32) | (2u64 << 48));

    // Words 3 .. 3 + 3*count: `Package` struct array (each: found=true, key ptr,
    // version ptr).
    let mut struct_word = 3usize;
    for &(key, version) in &items {
        // Data word 0: `found = true` (bit 0).
        out.push_word(1u64);

        // Pointer word 0 (at `struct_word + 1`): `key` text pointer.
        let key_bytes = key.len() + 1;
        let key_off = text_cursor - (struct_word + 2);
        out.push_word(1u64 | ((key_off as u64) << 2) | (2u64 << 32) | ((key_bytes as u64) << 35));
        text_cursor += key_bytes.div_ceil(8);

        // Pointer word 1 (at `struct_word + 2`): `version` text pointer.
        let ver_bytes = version.len() + 1;
        let ver_off = text_cursor - (struct_word + 3);
        out.push_word(1u64 | ((ver_off as u64) << 2) | (2u64 << 32) | ((ver_bytes as u64) << 35));
        text_cursor += ver_bytes.div_ceil(8);

        struct_word += 3;
    }

    // Remaining words: NUL-terminated, 8-byte zero-padded UTF-8 text payloads.
    for &(key, version) in &items {
        out.push_bytes(key.as_bytes());
        out.push_bytes(&ZERO_WORD[..(8 - (key.len() % 8))]);
        out.push_bytes(version.as_bytes());
        out.push_bytes(&ZERO_WORD[..(8 - (version.len() % 8))]);
    }

    Ok(hex::encode(out.finish().to_be_bytes()))
}

fn canonicalize<T: Owned>(
    size: capnp::Result<capnp::MessageSize>,
    value: impl SetterInput<T>,
) -> Result<Builder<HeapAllocator>, Error> {
    let size = size.map_err(Error::MessageSize)?.word_count + 1;
    let mut canonical = Builder::new(HeapAllocator::default().first_segment_words(size as u32));
    canonical
        .set_root_canonical::<T>(value)
        .map_err(Error::Canonicalize)?;
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::{canonical_builder, hash};

    fn oracle_hash<'a>(packages: impl ExactSizeIterator<Item = (&'a str, &'a str)>) -> String {
        let message = canonical_builder(packages).unwrap();
        assert_eq!(message.get_segments_for_output().len(), 1);
        let bytes = message.get_segments_for_output()[0];
        hex::encode(xxhash_rust::xxh64::xxh64(bytes, 0).to_be_bytes())
    }

    #[test]
    fn preserves_byte_compatible_fingerprints() {
        let empty = Vec::<(&str, &str)>::new();
        assert_eq!(hash(empty.iter().copied()).unwrap(), "459c029558afe716");
        assert_eq!(
            hash(empty.iter().copied()).unwrap(),
            oracle_hash(empty.into_iter())
        );

        let one = [("key", "version")];
        assert_eq!(hash(one.into_iter()).unwrap(), "1b266409f3ae154e");
        assert_eq!(hash(one.into_iter()).unwrap(), oracle_hash(one.into_iter()));

        let multiple = [("key", "version"), ("zey", "version")];
        assert_eq!(hash(multiple.into_iter()).unwrap(), "6c0185544234b6dc");
        assert_eq!(
            hash(multiple.into_iter()).unwrap(),
            oracle_hash(multiple.into_iter())
        );
    }

    #[test]
    fn streaming_hash_matches_capnp_canonical_oracle_across_edge_cases() {
        let edge_cases: Vec<Vec<(&str, &str)>> = vec![
            vec![("", "")],
            vec![("", "1.0.0"), ("pkg", "")],
            vec![("1234567", "12345678"), ("12345678", "123456789")],
            vec![("pkg-é-🦀", "1.0.0-α.1")],
        ];
        for case in edge_cases {
            assert_eq!(
                hash(case.iter().copied()).unwrap(),
                oracle_hash(case.iter().copied()),
                "mismatch for {case:?}"
            );
        }

        // Sweep every length 0..33 to verify word padding & 4 KiB buffer boundaries
        let long_owned: Vec<(String, String)> = (0..300)
            .map(|i| ("k".repeat(i % 33), "v".repeat((i * 7) % 33)))
            .collect();
        let long_pairs: Vec<(&str, &str)> = long_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(
            hash(long_pairs.iter().copied()).unwrap(),
            oracle_hash(long_pairs.iter().copied())
        );
    }
}
