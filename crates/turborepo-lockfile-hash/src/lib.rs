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
/// Repository callers provide lexicographic `(key, version)` ordering.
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

// Canonical Cap'n Proto xxHash64 of an empty `proto_capnp::LockFilePackages`
// message (`init_packages(0)`). Verified against `canonical_builder` in tests.
const EMPTY_LOCK_FILE_PACKAGES_XXH64: u64 = 0x459c_0295_58af_e716;

// Cap'n Proto encodes pointer offsets as signed 30-bit integers and list
// element/word counts as unsigned 29-bit integers.
const MAX_CAPNP_POINTER_OFFSET: u64 = (1 << 29) - 1;
const MAX_CAPNP_LIST_COUNT: u64 = (1 << 29) - 1;
const WORD_BUF_LEN: usize = 512;
const ZERO_PAD: [u8; 8] = [0u8; 8];

/// Stack-buffered xxHash64 feeder that batches 8-byte words and padded text
/// payloads into 512-byte (16 xxh64 stripes) chunks with zero heap allocations.
struct StreamingXxh64 {
    hasher: xxhash_rust::xxh64::Xxh64,
    buf: [u8; WORD_BUF_LEN],
    pos: usize,
}

impl StreamingXxh64 {
    #[inline]
    fn new() -> Self {
        Self {
            hasher: xxhash_rust::xxh64::Xxh64::new(0),
            buf: [0u8; WORD_BUF_LEN],
            pos: 0,
        }
    }

    #[inline]
    fn push_word(&mut self, word: u64) {
        if self.pos > WORD_BUF_LEN - 8 {
            self.hasher.update(&self.buf[..self.pos]);
            self.pos = 0;
        }
        self.buf[self.pos..self.pos + 8].copy_from_slice(&word.to_le_bytes());
        self.pos += 8;
    }

    #[inline]
    fn push_padded_text(&mut self, bytes: &[u8]) {
        let pad = 8 - (bytes.len() & 7);
        let total = bytes.len() + pad;
        if total <= WORD_BUF_LEN {
            if self.pos + total > WORD_BUF_LEN {
                self.hasher.update(&self.buf[..self.pos]);
                self.pos = 0;
            }
            let mid = self.pos + bytes.len();
            self.buf[self.pos..mid].copy_from_slice(bytes);
            self.buf[mid..self.pos + total].fill(0);
            self.pos += total;
        } else {
            if self.pos > 0 {
                self.hasher.update(&self.buf[..self.pos]);
                self.pos = 0;
            }
            self.hasher.update(bytes);
            self.hasher.update(&ZERO_PAD[..pad]);
        }
    }

    #[inline]
    fn finish(mut self) -> u64 {
        if self.pos > 0 {
            self.hasher.update(&self.buf[..self.pos]);
        }
        self.hasher.digest()
    }
}

/// Returns the byte-compatible xxHash64 fingerprint as 16 lowercase hex chars.
/// Input order is preserved. Repository callers provide lexicographic
/// `(key, version)` ordering.
pub fn hash<'a>(
    packages: impl ExactSizeIterator<Item = (&'a str, &'a str)>,
) -> Result<String, Error> {
    let entries: Vec<(&'a str, &'a str)> = packages.collect();
    let digest = hash_packages_canonical(&entries)?;
    Ok(hex::encode(digest.to_be_bytes()))
}

fn hash_canonical_builder(message: &Builder<HeapAllocator>) -> u64 {
    let segments = message.get_segments_for_output();
    debug_assert_eq!(segments.len(), 1);
    xxhash_rust::xxh64::xxh64(segments[0], 0)
}

fn hash_packages_canonical(entries: &[(&str, &str)]) -> Result<u64, Error> {
    if entries.is_empty() {
        return Ok(EMPTY_LOCK_FILE_PACKAGES_XXH64);
    }

    let n = entries.len() as u64;
    let Some(list_words) = n.checked_mul(3) else {
        return Ok(hash_canonical_builder(&canonical_builder(
            entries.iter().copied(),
        )?));
    };
    if list_words > MAX_CAPNP_LIST_COUNT {
        return Ok(hash_canonical_builder(&canonical_builder(
            entries.iter().copied(),
        )?));
    }

    let mut stream = StreamingXxh64::new();

    // Word 0: root struct pointer (type=0, offset=0, data=0, ptrs=1).
    stream.push_word(1u64 << 48);
    // Word 1: `packages` composite list pointer (type=1, offset=0, elem_size=7,
    // word_count=3*n).
    stream.push_word(1u64 | (7u64 << 32) | (list_words << 35));
    // Word 2: composite list tag (type=0, elem_count=n, data=1, ptrs=2).
    stream.push_word((n << 2) | (1u64 << 32) | (2u64 << 48));

    // Pass 1: Package entry table (3 words per entry: data word, key @0, version
    // @1).
    let mut text_cursor = list_words;
    for (i, &(key, version)) in entries.iter().enumerate() {
        let base = (i as u64) * 3;

        // Data word 0: `found = true` at bit 0.
        stream.push_word(1u64);

        let Some(key_len) = (key.len() as u64)
            .checked_add(1)
            .filter(|&len| len <= MAX_CAPNP_LIST_COUNT)
        else {
            return Ok(hash_canonical_builder(&canonical_builder(
                entries.iter().copied(),
            )?));
        };
        let key_off = text_cursor - (base + 2);
        if key_off > MAX_CAPNP_POINTER_OFFSET {
            return Ok(hash_canonical_builder(&canonical_builder(
                entries.iter().copied(),
            )?));
        }
        stream.push_word(1u64 | (key_off << 2) | (2u64 << 32) | (key_len << 35));
        let Some(next_cursor) = text_cursor.checked_add(key_len.div_ceil(8)) else {
            return Ok(hash_canonical_builder(&canonical_builder(
                entries.iter().copied(),
            )?));
        };
        text_cursor = next_cursor;

        let Some(ver_len) = (version.len() as u64)
            .checked_add(1)
            .filter(|&len| len <= MAX_CAPNP_LIST_COUNT)
        else {
            return Ok(hash_canonical_builder(&canonical_builder(
                entries.iter().copied(),
            )?));
        };
        let ver_off = text_cursor - (base + 3);
        if ver_off > MAX_CAPNP_POINTER_OFFSET {
            return Ok(hash_canonical_builder(&canonical_builder(
                entries.iter().copied(),
            )?));
        }
        stream.push_word(1u64 | (ver_off << 2) | (2u64 << 32) | (ver_len << 35));
        let Some(next_cursor) = text_cursor.checked_add(ver_len.div_ceil(8)) else {
            return Ok(hash_canonical_builder(&canonical_builder(
                entries.iter().copied(),
            )?));
        };
        text_cursor = next_cursor;
    }

    // Ensure the full canonical message also fits within Cap'n Proto's
    // single-segment limit.
    if text_cursor > MAX_CAPNP_POINTER_OFFSET - 3 {
        return Ok(hash_canonical_builder(&canonical_builder(
            entries.iter().copied(),
        )?));
    }

    // Pass 2: NUL-terminated, 8-byte-padded text payloads in entry order,
    // continuing directly in the same stack buffer without a mid-stream flush.
    for &(key, version) in entries {
        stream.push_padded_text(key.as_bytes());
        stream.push_padded_text(version.as_bytes());
    }

    Ok(stream.finish())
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

    #[test]
    fn preserves_byte_compatible_fingerprints() {
        let empty = Vec::<(&str, &str)>::new();
        assert_eq!(hash(empty.into_iter()).unwrap(), "459c029558afe716");

        let one = [("key", "version")];
        assert_eq!(hash(one.into_iter()).unwrap(), "1b266409f3ae154e");

        let multiple = [("key", "version"), ("zey", "version")];
        assert_eq!(hash(multiple.into_iter()).unwrap(), "6c0185544234b6dc");
    }

    #[test]
    fn pins_an_empty_version() {
        let one = [("key", "")];
        assert_eq!(hash(one.into_iter()).unwrap(), "bde280722f61644a");
    }

    #[test]
    fn preserves_the_supplied_order() {
        let reversed = [("zey", "version"), ("key", "version")];
        assert_eq!(hash(reversed.into_iter()).unwrap(), "26a67c9beeb0d16f");
    }

    #[test]
    fn pins_a_long_package_list() {
        let packages: Vec<(String, String)> = (0..100)
            .map(|i| (format!("key{i}"), format!("version{i}")))
            .collect();
        let pairs = packages
            .iter()
            .map(|(key, version)| (key.as_str(), version.as_str()));
        assert_eq!(hash(pairs).unwrap(), "4fd770c37194168e");
    }

    fn assert_matches_canonical_builder(entries: &[(&str, &str)]) {
        let builder = canonical_builder(entries.iter().copied()).unwrap();
        let segments = builder.get_segments_for_output();
        assert_eq!(segments.len(), 1, "capnp builder output must be canonical");
        let expected = hex::encode(xxhash_rust::xxh64::xxh64(segments[0], 0).to_be_bytes());
        let actual = hash(entries.iter().copied()).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn streaming_hash_matches_canonical_builder() {
        // Empty
        assert_matches_canonical_builder(&[]);

        // Single package
        assert_matches_canonical_builder(&[("lodash", "4.17.21")]);

        // Empty key and/or version
        assert_matches_canonical_builder(&[("pkg", "")]);
        assert_matches_canonical_builder(&[("", "1.0.0")]);
        assert_matches_canonical_builder(&[("", "")]);
        assert_matches_canonical_builder(&[("a", ""), ("", "2.0.0"), ("b", "3.0.0"), ("c", "")]);

        // Unicode keys and versions
        assert_matches_canonical_builder(&[
            ("@スコープ/パッケージ", "1.0.0-β.1"),
            ("café", "2.3.4+ビルド"),
            ("pkg-🚀", ""),
            ("Ω", "0.0.1"),
        ]);

        // All string lengths 0..=64 across alignment boundaries
        for len in 0..=64 {
            let key = "k".repeat(len);
            let ver = "v".repeat(len);
            assert_matches_canonical_builder(&[(key.as_str(), ver.as_str())]);
            assert_matches_canonical_builder(&[(key.as_str(), "")]);
            assert_matches_canonical_builder(&[("a", ver.as_str())]);
        }

        // Combined entries covering all string lengths 0..=64
        let all_lengths_owned: Vec<(String, String)> = (0..=64)
            .map(|len| ("k".repeat(len), "v".repeat(64 - len)))
            .collect();
        let all_lengths: Vec<(&str, &str)> = all_lengths_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_matches_canonical_builder(&all_lengths);

        // Reversed order
        let reversed: Vec<(&str, &str)> = all_lengths.iter().copied().rev().collect();
        assert_matches_canonical_builder(&reversed);
        assert_ne!(
            hash(all_lengths.iter().copied()).unwrap(),
            hash(reversed.iter().copied()).unwrap()
        );

        // Strings around and exceeding WORD_BUF_LEN (512 bytes) to exercise both
        // exact buffer boundaries and the large-string streaming branch.
        for len in [504, 511, 512, 513, 600, 607, 608] {
            let long_key = "k".repeat(len);
            let long_ver = "v".repeat(len);
            assert_matches_canonical_builder(&[
                ("a-short", "1.0.0"),
                (long_key.as_str(), long_ver.as_str()),
                ("z-tail", "2.0.0"),
            ]);
        }

        // 500 packages (exercises repeated word buffer flushes and multi-word offsets)
        let five_hundred_owned: Vec<(String, String)> = (0..500)
            .map(|i| {
                (
                    format!("@scope/pkg-{i:03}"),
                    format!("{i}.{}.{}", i % 10, i % 7),
                )
            })
            .collect();
        let five_hundred: Vec<(&str, &str)> = five_hundred_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_matches_canonical_builder(&five_hundred);
    }
}
