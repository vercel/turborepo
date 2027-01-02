//! Byte-compatible hashing for normalized lockfile package closures.

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use capnp::{
    message::{Builder, HeapAllocator},
    traits::{Owned, SetterInput},
};

// `scripts/generate-capnp.sh` writes `proto_capnp.rs` from `proto.capnp`.
// Generated Cap'n Proto setters use infallible unwraps and mark every item pub
// in a private module.
#[allow(dead_code, clippy::unwrap_used, unreachable_pub)]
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

/// Returns the byte-compatible xxHash64 fingerprint as 16 lowercase hex chars.
/// Input order is preserved. Repository callers provide lexicographic
/// `(key, version)` ordering.
pub fn hash<'a>(
    packages: impl ExactSizeIterator<Item = (&'a str, &'a str)>,
) -> Result<String, Error> {
    let message = canonical_builder(packages)?;
    debug_assert_eq!(message.get_segments_for_output().len(), 1);
    let bytes = message.get_segments_for_output()[0];
    Ok(hex::encode(
        xxhash_rust::xxh64::xxh64(bytes, 0).to_be_bytes(),
    ))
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
    use super::{canonical_builder, hash, proto_capnp};

    fn canonical_bytes<'a>(packages: impl ExactSizeIterator<Item = (&'a str, &'a str)>) -> Vec<u8> {
        let message = canonical_builder(packages).unwrap();
        let segments = message.get_segments_for_output();
        assert_eq!(segments.len(), 1);
        segments[0].to_vec()
    }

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

    #[test]
    fn resolution_preserving_closure_keeps_hash_while_real_dependency_changes_alter_it() {
        let base = [
            ("debug@4.3.4", "4.3.4"),
            ("ms@2.1.2", "2.1.2"),
            ("react@18.3.1", "18.3.1"),
        ];
        let base_hash = hash(base.into_iter()).unwrap();
        let base_bytes = canonical_bytes(base.into_iter());
        assert_eq!(base_hash.len(), 16);
        assert!(
            base_hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );

        let reallocated: Vec<(String, String)> = base
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let same_pairs = reallocated.iter().map(|(k, v)| (k.as_str(), v.as_str()));
        assert_eq!(hash(same_pairs.clone()).unwrap(), base_hash);
        assert_eq!(canonical_bytes(same_pairs), base_bytes);

        let version_bump = [
            ("debug@4.3.4", "4.3.4"),
            ("ms@2.1.2", "2.1.3"),
            ("react@18.3.1", "18.3.1"),
        ];
        let key_change = [
            ("debug@4.3.4", "4.3.4"),
            ("ms@2.1.3", "2.1.2"),
            ("react@18.3.1", "18.3.1"),
        ];
        let added_dep = [
            ("debug@4.3.4", "4.3.4"),
            ("left-pad@1.3.0", "1.3.0"),
            ("ms@2.1.2", "2.1.2"),
            ("react@18.3.1", "18.3.1"),
        ];
        let removed_dep = [("ms@2.1.2", "2.1.2"), ("react@18.3.1", "18.3.1")];
        let reordered = [
            ("ms@2.1.2", "2.1.2"),
            ("debug@4.3.4", "4.3.4"),
            ("react@18.3.1", "18.3.1"),
        ];

        for (label, changed) in [
            ("version bump", version_bump.as_slice()),
            ("key change", key_change.as_slice()),
            ("added dependency", added_dep.as_slice()),
            ("removed dependency", removed_dep.as_slice()),
            ("order change", reordered.as_slice()),
        ] {
            let changed_hash = hash(changed.iter().copied()).unwrap();
            let changed_bytes = canonical_bytes(changed.iter().copied());
            assert_ne!(changed_hash, base_hash, "{label} must alter the hash");
            assert_ne!(
                changed_bytes, base_bytes,
                "{label} must alter the canonical bytes"
            );
        }
    }

    #[test]
    fn canonical_layout_separates_key_and_version_boundaries() {
        let ab_c = [("ab", "c")];
        let a_bc = [("a", "bc")];
        assert_ne!(
            hash(ab_c.into_iter()).unwrap(),
            hash(a_bc.into_iter()).unwrap()
        );
        assert_ne!(
            canonical_bytes(ab_c.into_iter()),
            canonical_bytes(a_bc.into_iter())
        );

        let two = [("a", "1"), ("b", "2")];
        let joined = [("a", "1b2")];
        assert_ne!(
            hash(two.into_iter()).unwrap(),
            hash(joined.into_iter()).unwrap()
        );

        let message = canonical_builder(two.into_iter()).unwrap();
        let reader = message
            .get_root_as_reader::<proto_capnp::lock_file_packages::Reader<'_>>()
            .unwrap();
        let decoded: Vec<(&str, &str, bool)> = reader
            .get_packages()
            .unwrap()
            .iter()
            .map(|pkg| {
                (
                    pkg.get_key().unwrap().to_str().unwrap(),
                    pkg.get_version().unwrap().to_str().unwrap(),
                    pkg.get_found(),
                )
            })
            .collect();
        assert_eq!(decoded, [("a", "1", true), ("b", "2", true)]);
    }
}
