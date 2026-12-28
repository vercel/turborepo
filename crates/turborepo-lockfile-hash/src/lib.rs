//! Byte-compatible hashing for normalized lockfile package closures.

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use turborepo_hash::canonical::Message;

/// Serializes `(key, version)` pairs in the supplied order.
/// Repository callers provide lexicographic `(key, version)` ordering.
fn canonical_bytes<'a>(packages: impl ExactSizeIterator<Item = (&'a str, &'a str)>) -> Vec<u8> {
    let mut message = Message::new();
    let root = message.init_struct(0, 0, 1);
    // Every package is marked found, so each element keeps its data word:
    // one data word and two text pointers per element.
    let first = message.init_struct_list(root, packages.len() as u32, 1, 2);
    for (index, (key, version)) in packages.enumerate() {
        let package = first + index as u32 * 3;
        message.write_word(package, 1);
        message.set_text(package + 1, key);
        message.set_text(package + 2, version);
    }
    message.into_bytes()
}

/// Returns the byte-compatible xxHash64 fingerprint as 16 lowercase hex chars.
/// Input order is preserved. Repository callers provide lexicographic
/// `(key, version)` ordering.
pub fn hash<'a>(packages: impl ExactSizeIterator<Item = (&'a str, &'a str)>) -> String {
    hex::encode(xxhash_rust::xxh64::xxh64(&canonical_bytes(packages), 0).to_be_bytes())
}

#[cfg(test)]
mod tests {
    use super::hash;

    #[test]
    fn preserves_byte_compatible_fingerprints() {
        let empty = Vec::<(&str, &str)>::new();
        assert_eq!(hash(empty.into_iter()), "459c029558afe716");

        let one = [("key", "version")];
        assert_eq!(hash(one.into_iter()), "1b266409f3ae154e");

        let multiple = [("key", "version"), ("zey", "version")];
        assert_eq!(hash(multiple.into_iter()), "6c0185544234b6dc");
    }

    #[test]
    fn pins_an_empty_version() {
        let one = [("key", "")];
        assert_eq!(hash(one.into_iter()), "bde280722f61644a");
    }

    #[test]
    fn preserves_the_supplied_order() {
        let reversed = [("zey", "version"), ("key", "version")];
        assert_eq!(hash(reversed.into_iter()), "26a67c9beeb0d16f");
    }

    #[test]
    fn pins_a_long_package_list() {
        let packages: Vec<(String, String)> = (0..100)
            .map(|i| (format!("key{i}"), format!("version{i}")))
            .collect();
        let pairs = packages
            .iter()
            .map(|(key, version)| (key.as_str(), version.as_str()));
        assert_eq!(hash(pairs), "4fd770c37194168e");
    }
}
