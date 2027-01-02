use std::collections::{BTreeMap, BTreeSet};

use proptest::{
    collection::vec as prop_vec,
    prelude::*,
    sample::select,
    test_runner::{
        Config as ProptestConfig, FileFailurePersistence, TestRunner, contextualize_config,
    },
};

use super::*;

const DEFAULT_TREE_CASES: u32 = 24;
const EXTENDED_TREE_CASES: u32 = 192;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RestoredEntry {
    Dir {
        #[cfg(unix)]
        mode: u32,
    },
    File {
        bytes: Vec<u8>,
        #[cfg(unix)]
        mode: u32,
    },
    #[cfg(unix)]
    Symlink { target: String },
}

pub(super) type RestoredTree = BTreeMap<String, RestoredEntry>;

impl RestoredEntry {
    pub(crate) fn dir() -> Self {
        Self::Dir {
            #[cfg(unix)]
            mode: 0o700,
        }
    }

    pub(crate) fn file(bytes: impl Into<Vec<u8>>, mode: u32) -> Self {
        #[cfg(not(unix))]
        let _ = mode;
        Self::File {
            bytes: bytes.into(),
            #[cfg(unix)]
            mode: 0o600 | (mode & 0o777),
        }
    }

    #[cfg(unix)]
    pub(super) fn symlink(target: impl Into<String>) -> Self {
        Self::Symlink {
            target: target.into(),
        }
    }
}

pub(crate) fn snapshot_tree(root: &Path) -> RestoredTree {
    let meta = fs::symlink_metadata(root).unwrap();
    assert!(meta.file_type().is_dir(), "root must be a real directory");
    #[cfg(unix)]
    assert_eq!(meta.permissions().mode() & 0o7777, 0o700);
    let mut tree = BTreeMap::new();
    collect_tree(root, "", &mut tree);
    tree
}

fn collect_tree(dir: &Path, prefix: &str, tree: &mut RestoredTree) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name().into_string().unwrap();
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).unwrap();
        let file_type = meta.file_type();
        if file_type.is_dir() {
            tree.insert(
                rel.clone(),
                RestoredEntry::Dir {
                    #[cfg(unix)]
                    mode: meta.permissions().mode() & 0o7777,
                },
            );
            collect_tree(&path, &rel, tree);
        } else if file_type.is_file() {
            tree.insert(
                rel,
                RestoredEntry::File {
                    bytes: fs::read(&path).unwrap(),
                    #[cfg(unix)]
                    mode: meta.permissions().mode() & 0o7777,
                },
            );
        } else if file_type.is_symlink() {
            #[cfg(unix)]
            {
                let target = fs::read_link(&path)
                    .unwrap()
                    .into_os_string()
                    .into_string()
                    .unwrap();
                tree.insert(rel, RestoredEntry::Symlink { target });
            }
            #[cfg(not(unix))]
            panic!("unexpected symlink at {rel}");
        } else {
            panic!("unexpected file type at {rel}");
        }
    }
}

#[derive(Debug, Clone)]
enum OrdinaryEntry {
    Dir {
        path: String,
        mode: u32,
    },
    File {
        path: String,
        mode: u32,
        bytes: Vec<u8>,
    },
}

fn expected_tree(entries: &[OrdinaryEntry]) -> RestoredTree {
    let mut tree = BTreeMap::new();
    for entry in entries {
        let path = match entry {
            OrdinaryEntry::Dir { path, .. } | OrdinaryEntry::File { path, .. } => path.as_str(),
        };
        let mut parent = String::new();
        let parts: Vec<_> = path.split('/').collect();
        for component in &parts[..parts.len().saturating_sub(1)] {
            if !parent.is_empty() {
                parent.push('/');
            }
            parent.push_str(component);
            tree.entry(parent.clone())
                .or_insert_with(RestoredEntry::dir);
        }
        match entry {
            OrdinaryEntry::Dir { path, .. } => {
                tree.insert(path.clone(), RestoredEntry::dir());
            }
            OrdinaryEntry::File { path, mode, bytes } => {
                tree.insert(path.clone(), RestoredEntry::file(bytes.clone(), *mode));
            }
        }
    }
    tree
}

fn prefixed(root: &str, rel: &str, trailing_slash: bool) -> String {
    let mut out = if root.is_empty() {
        rel.to_owned()
    } else {
        format!("{root}/{rel}")
    };
    if trailing_slash {
        out.push('/');
    }
    out
}

fn encode_tar_ordinary(root: &str, entries: &[OrdinaryEntry]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for entry in entries {
        let mut header = tar::Header::new_gnu();
        let (name, kind, mode, data) = match entry {
            OrdinaryEntry::Dir { path, mode } => {
                (prefixed(root, path, true), Directory, *mode, &[][..])
            }
            OrdinaryEntry::File { path, mode, bytes } => (
                prefixed(root, path, false),
                Regular,
                *mode,
                bytes.as_slice(),
            ),
        };
        header.set_entry_type(kind);
        header.set_mode(mode);
        header.set_size(data.len() as u64);
        header.as_mut_bytes()[..100].fill(0);
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_cksum();
        builder.append(&header, data).unwrap();
    }
    builder.into_inner().unwrap()
}

fn encode_zip_ordinary(
    root: &str,
    entries: &[OrdinaryEntry],
    deflate: bool,
    descriptor: bool,
) -> Vec<u8> {
    let owned: Vec<(String, u32, &[u8])> = entries
        .iter()
        .map(|entry| match entry {
            OrdinaryEntry::Dir { path, mode } => (
                prefixed(root, path, true),
                0o040000 | (mode & 0o7777),
                &[][..],
            ),
            OrdinaryEntry::File { path, mode, bytes } => (
                prefixed(root, path, false),
                0o100000 | (mode & 0o7777),
                bytes.as_slice(),
            ),
        })
        .collect();
    let borrowed: Vec<(&str, u32, &[u8])> = owned
        .iter()
        .map(|(name, mode, data)| (name.as_str(), *mode, *data))
        .collect();
    zip(&borrowed, deflate, descriptor)
}

fn encode_all_formats(
    root: &str,
    entries: &[OrdinaryEntry],
) -> [(&'static str, Format, Vec<u8>); 6] {
    let raw_tar = encode_tar_ordinary(root, entries);
    [
        ("tar", Tar, raw_tar.clone()),
        ("tar.gz", TarGz, gzip(&raw_tar)),
        ("tar.xz", TarXz, xz(&raw_tar)),
        (
            "zip-stored",
            Zip,
            encode_zip_ordinary(root, entries, false, false),
        ),
        (
            "zip-deflate",
            Zip,
            encode_zip_ordinary(root, entries, true, false),
        ),
        (
            "zip-deflate-descriptor",
            Zip,
            encode_zip_ordinary(root, entries, true, true),
        ),
    ]
}

fn assert_equivalent_trees(root: &str, entries: &[OrdinaryEntry], required: &[&str]) {
    let expected = expected_tree(entries);
    let tree_limits = Limits::new(64 * 1024, 64, 240, 12).unwrap();
    let mut previous_staging: Option<ExtractedArtifact> = None;

    for (label, format, bytes) in encode_all_formats(root, entries) {
        let extracted = extract(
            &verified(bytes),
            format,
            tree_limits,
            Layout {
                root,
                required_files: required,
            },
        )
        .unwrap_or_else(|error| panic!("{label} (root={root:?}) failed: {error}"));

        assert_eq!(
            extracted.root_path().parent(),
            Some(extracted.staging_path()),
            "{label} root must live directly under owned staging"
        );
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(extracted.staging_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o700,
            "{label} staging directory must stay 0700"
        );
        if let Some(prev) = previous_staging.take() {
            assert_ne!(
                prev.staging_path(),
                extracted.staging_path(),
                "concurrent extractions must own distinct staging directories"
            );
            let prev_path = prev.staging_path().to_owned();
            drop(prev);
            assert!(
                !prev_path.exists(),
                "dropping ExtractedArtifact must remove staging"
            );
        }

        let actual = snapshot_tree(&extracted.root_path());
        assert_eq!(
            actual, expected,
            "{label} (root={root:?}) restored tree differed from oracle"
        );
        previous_staging = Some(extracted);
    }

    if let Some(last) = previous_staging {
        let last_path = last.staging_path().to_owned();
        drop(last);
        assert!(
            !last_path.exists(),
            "dropping ExtractedArtifact must remove staging"
        );
    }
}

#[test]
fn equivalent_ordinary_archives_restore_identical_trees_across_formats() {
    let entries = vec![
        OrdinaryEntry::File {
            path: "bin/tool".into(),
            mode: 0o6755,
            bytes: b"#!/bin/sh\necho tool\n".to_vec(),
        },
        OrdinaryEntry::Dir {
            path: "bin".into(),
            mode: 0o755,
        },
        OrdinaryEntry::File {
            path: "bin/owner-exec".into(),
            mode: 0o700,
            bytes: b"exec".to_vec(),
        },
        OrdinaryEntry::File {
            path: "bin/ro-exec".into(),
            mode: 0o555,
            bytes: b"ro-exec".to_vec(),
        },
        OrdinaryEntry::File {
            path: "lib/nested/deep/data.bin".into(),
            mode: 0o644,
            bytes: vec![0, 1, 2, 254, 255],
        },
        OrdinaryEntry::File {
            path: "lib/nested/private.cfg".into(),
            mode: 0o600,
            bytes: b"secret".to_vec(),
        },
        OrdinaryEntry::File {
            path: "lib/nested/readonly.txt".into(),
            mode: 0o444,
            bytes: b"readonly".to_vec(),
        },
        OrdinaryEntry::File {
            path: "lib/nested/zero-mode.txt".into(),
            mode: 0o000,
            bytes: b"zero".to_vec(),
        },
        OrdinaryEntry::File {
            path: "empty.txt".into(),
            mode: 0o644,
            bytes: Vec::new(),
        },
        OrdinaryEntry::File {
            path: "lib/nested/empty-exec".into(),
            mode: 0o755,
            bytes: Vec::new(),
        },
        OrdinaryEntry::Dir {
            path: "empty-dir".into(),
            mode: 0o755,
        },
        OrdinaryEntry::Dir {
            path: "lib/empty/sub".into(),
            mode: 0o750,
        },
    ];

    for root in ["pkg", ""] {
        assert_equivalent_trees(root, &entries, &["bin/tool", "empty.txt"]);
    }
}

#[test]
fn empty_inputs_and_empty_archives_are_rejected_across_all_formats() {
    for format in [Tar, TarGz, TarXz, Zip] {
        rejected(Vec::new(), format, limits(), InvalidArchive);
    }

    let empty_tar = vec![0u8; 1024];
    let empty_zip = zip(&[], false, false);
    for root in ["pkg", ""] {
        for (format, bytes) in [
            (Tar, empty_tar.clone()),
            (TarGz, gzip(&empty_tar)),
            (TarXz, xz(&empty_tar)),
            (Zip, empty_zip.clone()),
        ] {
            assert_err(
                extract(
                    &verified(bytes),
                    format,
                    limits(),
                    Layout {
                        root,
                        required_files: &["bin/tool"],
                    },
                ),
                LayoutMismatch,
            );
        }
    }
}

#[derive(Debug, Clone)]
struct GeneratedArchive {
    rootless: bool,
    entries: Vec<OrdinaryEntry>,
    required: Vec<String>,
}

fn arb_segment() -> impl Strategy<Value = &'static str> {
    select(&[
        "a", "b", "bin", "Data", "dir-1", "empty_0", "lib", "nested", "sub", "tool.sh",
    ])
}

fn arb_mode() -> impl Strategy<Value = u32> {
    select(&[
        0o000, 0o400, 0o444, 0o555, 0o600, 0o644, 0o700, 0o755, 0o1755, 0o2755, 0o4755, 0o6755,
    ])
}

fn arb_raw_entry() -> impl Strategy<Value = (Vec<&'static str>, bool, u32, Vec<u8>)> {
    (
        prop_vec(arb_segment(), 1..=4),
        any::<bool>(),
        arb_mode(),
        prop_oneof![
            1 => Just(Vec::new()),
            3 => prop_vec(any::<u8>(), 1..=64),
        ],
    )
}

fn arb_ordinary_archive() -> impl Strategy<Value = GeneratedArchive> {
    (
        any::<bool>(),
        prop_vec(arb_raw_entry(), 1..=6),
        any::<bool>(),
        arb_mode(),
    )
        .prop_map(
            |(rootless, raw_entries, explicit_parent_after, fallback_mode)| {
                let mut entries = Vec::new();
                let mut file_paths = Vec::new();
                let mut lower_files: BTreeSet<String> = BTreeSet::new();
                let mut lower_dirs: BTreeSet<String> = BTreeSet::new();
                let mut explicit_dirs: BTreeSet<String> = BTreeSet::new();
                let mut canonical_dir_names: BTreeMap<String, String> = BTreeMap::new();

                for (segments, is_dir, mode, bytes) in raw_entries {
                    let mut rel = String::new();
                    let mut lower_rel = String::new();
                    let mut pending_dirs = Vec::new();
                    let mut conflict = false;

                    for (idx, seg) in segments.iter().enumerate() {
                        let is_last = idx + 1 == segments.len();
                        let next_lower = if lower_rel.is_empty() {
                            seg.to_ascii_lowercase()
                        } else {
                            format!("{lower_rel}/{}", seg.to_ascii_lowercase())
                        };

                        if lower_files.contains(&next_lower) {
                            conflict = true;
                            break;
                        }

                        if !is_last || is_dir {
                            rel = if let Some(existing) = canonical_dir_names.get(&next_lower) {
                                existing.clone()
                            } else {
                                let next_rel = if rel.is_empty() {
                                    (*seg).to_owned()
                                } else {
                                    format!("{rel}/{seg}")
                                };
                                pending_dirs.push((next_lower.clone(), next_rel.clone()));
                                next_rel
                            };
                        } else {
                            if lower_dirs.contains(&next_lower)
                                || canonical_dir_names.contains_key(&next_lower)
                            {
                                conflict = true;
                                break;
                            }
                            rel = if rel.is_empty() {
                                (*seg).to_owned()
                            } else {
                                format!("{rel}/{seg}")
                            };
                        }
                        lower_rel = next_lower;
                    }

                    if conflict {
                        continue;
                    }

                    for (lower_dir, canonical_dir) in pending_dirs {
                        canonical_dir_names.insert(lower_dir, canonical_dir);
                    }

                    let mut prefix = String::new();
                    let parts: Vec<_> = rel.split('/').collect();
                    for part in &parts[..parts.len().saturating_sub(1)] {
                        if !prefix.is_empty() {
                            prefix.push('/');
                        }
                        prefix.push_str(part);
                        lower_dirs.insert(prefix.to_ascii_lowercase());
                    }

                    if is_dir {
                        if explicit_dirs.insert(lower_rel.clone()) {
                            lower_dirs.insert(lower_rel);
                            entries.push(OrdinaryEntry::Dir { path: rel, mode });
                        }
                    } else {
                        lower_files.insert(lower_rel);
                        file_paths.push(rel.clone());
                        entries.push(OrdinaryEntry::File {
                            path: rel,
                            mode,
                            bytes,
                        });
                    }
                }

                if file_paths.is_empty() {
                    let fallback = "req-file".to_owned();
                    file_paths.push(fallback.clone());
                    entries.push(OrdinaryEntry::File {
                        path: fallback,
                        mode: fallback_mode,
                        bytes: b"ok".to_vec(),
                    });
                }

                // Optionally exercise an explicit directory entry paired with an
                // existing file's parent, ordered either before or after the file.
                if let Some(first_nested_parent) = file_paths
                    .iter()
                    .filter_map(|path| path.rsplit_once('/').map(|(parent, _)| parent.to_owned()))
                    .find(|parent| !explicit_dirs.contains(&parent.to_ascii_lowercase()))
                {
                    let dir_entry = OrdinaryEntry::Dir {
                        path: first_nested_parent,
                        mode: 0o755,
                    };
                    if explicit_parent_after {
                        entries.push(dir_entry);
                    } else {
                        entries.insert(0, dir_entry);
                    }
                }

                let required = vec![file_paths[0].clone()];
                GeneratedArchive {
                    rootless,
                    entries,
                    required,
                }
            },
        )
}

fn proptest_config(cases: u32) -> ProptestConfig {
    contextualize_config(ProptestConfig {
        cases,
        source_file: Some(file!()),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    })
}

fn run_ordinary_tree_property(cases: u32) {
    let mut runner = TestRunner::new(proptest_config(cases));
    runner
        .run(&arb_ordinary_archive(), |archive| {
            let root = if archive.rootless { "" } else { "pkg" };
            let required: Vec<&str> = archive.required.iter().map(String::as_str).collect();
            assert_equivalent_trees(root, &archive.entries, &required);
            Ok(())
        })
        .unwrap();
}

#[test]
fn proptest_ordinary_archives_restore_identical_trees_across_formats() {
    run_ordinary_tree_property(DEFAULT_TREE_CASES);
}

#[test]
#[ignore = "extended cross-format ordinary archive exploration"]
fn extended_ordinary_archives_restore_identical_trees_across_formats() {
    run_ordinary_tree_property(EXTENDED_TREE_CASES);
}
