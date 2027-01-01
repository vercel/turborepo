use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Seek, SeekFrom},
};

use proptest::{
    prelude::*,
    test_runner::{Config as ProptestConfig, FileFailurePersistence, contextualize_config},
};
use tempfile::tempdir;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf};

use crate::{
    ArchivePathRemap,
    cache_archive::{CacheReader, CacheWriter, RestoreManifest},
};

const FILE_PATHS: [&str; 6] = [
    "root.txt",
    "empty.bin",
    "dir/nested.bin",
    "dir/sub/deep file.txt",
    "bin/script.sh",
    "dir/.gitignore",
];

const DIR_PATHS: [&str; 5] = ["empty_dir", "dir", "dir/sub", "dir/empty_sub", "bin"];

#[cfg(unix)]
const FILE_MODES: [u32; 5] = [0o644, 0o600, 0o755, 0o750, 0o444];

#[cfg(unix)]
const DIR_MODES: [u32; 3] = [0o755, 0o750, 0o700];

const SENTINEL_PATH: &str = "sentinel.keep";
const SENTINEL_BYTES: &[u8] = b"pre-existing-unrelated-file";

const DEFAULT_ROUNDTRIP_CASES: u32 = 32;
const EXTENDED_ROUNDTRIP_CASES: u32 = 192;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveTransport {
    MemoryUncompressed,
    MemoryCompressed,
    FileUncompressed,
    FileCompressed,
    SpooledMemoryCompressed,
    SpooledDiskCompressed,
}

impl ArchiveTransport {
    const ALL: [Self; 6] = [
        Self::MemoryUncompressed,
        Self::MemoryCompressed,
        Self::FileUncompressed,
        Self::FileCompressed,
        Self::SpooledMemoryCompressed,
        Self::SpooledDiskCompressed,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryOrder {
    Sorted,
    Reverse,
    SymlinksFirst,
    FilesBeforeDirs,
}

impl EntryOrder {
    const ALL: [Self; 4] = [
        Self::Sorted,
        Self::Reverse,
        Self::SymlinksFirst,
        Self::FilesBeforeDirs,
    ];
}

#[derive(Debug, Clone)]
struct GeneratedFile {
    path_idx: usize,
    bytes: Vec<u8>,
    #[cfg_attr(not(unix), allow(dead_code))]
    mode_idx: usize,
}

#[derive(Debug, Clone)]
struct GeneratedDir {
    path_idx: usize,
    #[cfg_attr(not(unix), allow(dead_code))]
    mode_idx: usize,
}

#[derive(Debug, Clone)]
struct GeneratedTree {
    files: Vec<GeneratedFile>,
    dirs: Vec<GeneratedDir>,
    include_file_symlink: bool,
    include_relative_parent_symlink: bool,
    include_dir_symlink: bool,
    include_symlink_chain: bool,
    include_broken_symlink: bool,
    transport: ArchiveTransport,
    order: EntryOrder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TreeEntry {
    File {
        bytes: Vec<u8>,
        #[cfg(unix)]
        mode: u32,
    },
    Dir {
        #[cfg(unix)]
        mode: u32,
    },
    Symlink {
        target: String,
    },
}

#[derive(Debug, Clone)]
enum PlannedEntry {
    File {
        path: String,
        bytes: Vec<u8>,
        #[cfg(unix)]
        mode: u32,
    },
    Dir {
        path: String,
        #[cfg(unix)]
        mode: u32,
    },
    Symlink {
        path: String,
        target: String,
        target_is_dir: bool,
    },
}

impl PlannedEntry {
    fn path(&self) -> &str {
        match self {
            Self::File { path, .. } | Self::Dir { path, .. } | Self::Symlink { path, .. } => path,
        }
    }

    fn is_symlink(&self) -> bool {
        matches!(self, Self::Symlink { .. })
    }

    fn is_dir(&self) -> bool {
        matches!(self, Self::Dir { .. })
    }
}

fn transport_strategy() -> impl Strategy<Value = ArchiveTransport> {
    prop::sample::select(ArchiveTransport::ALL.to_vec())
}

fn order_strategy() -> impl Strategy<Value = EntryOrder> {
    prop::sample::select(EntryOrder::ALL.to_vec())
}

fn tree_strategy() -> impl Strategy<Value = GeneratedTree> {
    (
        proptest::collection::vec(
            (
                0usize..FILE_PATHS.len(),
                proptest::collection::vec(any::<u8>(), 0..256),
                0usize..5,
            ),
            1..=FILE_PATHS.len(),
        ),
        proptest::collection::vec((0usize..DIR_PATHS.len(), 0usize..3), 0..=DIR_PATHS.len()),
        (
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
        ),
        transport_strategy(),
        order_strategy(),
    )
        .prop_map(|(raw_files, raw_dirs, symlinks, transport, order)| {
            let mut dedup_files = BTreeMap::new();
            for (path_idx, bytes, mode_idx) in raw_files {
                dedup_files.insert(
                    path_idx,
                    GeneratedFile {
                        path_idx,
                        bytes,
                        mode_idx,
                    },
                );
            }
            let mut dedup_dirs = BTreeMap::new();
            for (path_idx, mode_idx) in raw_dirs {
                dedup_dirs.insert(path_idx, GeneratedDir { path_idx, mode_idx });
            }
            GeneratedTree {
                files: dedup_files.into_values().collect(),
                dirs: dedup_dirs.into_values().collect(),
                include_file_symlink: symlinks.0,
                include_relative_parent_symlink: symlinks.1,
                include_dir_symlink: symlinks.2,
                include_symlink_chain: symlinks.3,
                include_broken_symlink: symlinks.4,
                transport,
                order,
            }
        })
}

/// Probe the process umask without mutating global state.
#[cfg(unix)]
fn effective_permission_mask(dir: &AbsoluteSystemPath) -> Result<u32, TestCaseError> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let probe = dir.join_component(".umask-probe");
    let file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o777)
        .open(probe.as_std_path())
        .map_err(|e| TestCaseError::fail(format!("umask probe open: {e}")))?;
    let mask = file
        .metadata()
        .map_err(|e| TestCaseError::fail(format!("umask probe metadata: {e}")))?
        .permissions()
        .mode()
        & 0o777;
    drop(file);
    fs::remove_file(probe.as_std_path())
        .map_err(|e| TestCaseError::fail(format!("umask probe remove: {e}")))?;
    Ok(mask)
}

fn plan_entries(spec: &GeneratedTree) -> Vec<PlannedEntry> {
    let mut entries = Vec::new();

    for dir in &spec.dirs {
        entries.push(PlannedEntry::Dir {
            path: DIR_PATHS[dir.path_idx].to_owned(),
            #[cfg(unix)]
            mode: DIR_MODES[dir.mode_idx % DIR_MODES.len()],
        });
    }

    let mut first_file: Option<String> = None;
    for file in &spec.files {
        let path = FILE_PATHS[file.path_idx].to_owned();
        if first_file.is_none() {
            first_file = Some(path.clone());
        }
        entries.push(PlannedEntry::File {
            path,
            bytes: file.bytes.clone(),
            #[cfg(unix)]
            mode: FILE_MODES[file.mode_idx % FILE_MODES.len()],
        });
    }

    if let Some(target_file) = first_file {
        if spec.include_file_symlink {
            entries.push(PlannedEntry::Symlink {
                path: "link-to-file".to_owned(),
                target: target_file.clone(),
                target_is_dir: false,
            });
        }
        if spec.include_relative_parent_symlink {
            entries.push(PlannedEntry::Symlink {
                path: "links/up-to-file".to_owned(),
                target: format!("../{target_file}"),
                target_is_dir: false,
            });
        }
        if spec.include_symlink_chain {
            entries.push(PlannedEntry::Symlink {
                path: "chain/a".to_owned(),
                target: "b".to_owned(),
                target_is_dir: false,
            });
            entries.push(PlannedEntry::Symlink {
                path: "chain/b".to_owned(),
                target: format!("../{target_file}"),
                target_is_dir: false,
            });
        }
    }

    if spec.include_dir_symlink
        && let Some(first_dir) = spec.dirs.first()
    {
        entries.push(PlannedEntry::Symlink {
            path: "link-to-dir".to_owned(),
            target: DIR_PATHS[first_dir.path_idx].to_owned(),
            target_is_dir: true,
        });
    }

    if spec.include_broken_symlink {
        entries.push(PlannedEntry::Symlink {
            path: "dangling-link".to_owned(),
            target: "missing-target".to_owned(),
            target_is_dir: false,
        });
    }

    match spec.order {
        EntryOrder::Sorted => entries.sort_by(|a, b| a.path().cmp(b.path())),
        EntryOrder::Reverse => entries.sort_by(|a, b| b.path().cmp(a.path())),
        EntryOrder::SymlinksFirst => entries.sort_by(|a, b| {
            (!a.is_symlink())
                .cmp(&(!b.is_symlink()))
                .then_with(|| a.path().cmp(b.path()))
        }),
        EntryOrder::FilesBeforeDirs => entries.sort_by(|a, b| {
            a.is_dir()
                .cmp(&b.is_dir())
                .then_with(|| a.path().cmp(b.path()))
        }),
    }

    entries
}

fn materialize_source(
    src: &AbsoluteSystemPath,
    entries: &[PlannedEntry],
) -> Result<(), TestCaseError> {
    // Apply explicit directory modes bottom-up after children are created so a
    // restrictive parent mode cannot block populating nested files.
    #[cfg(unix)]
    let mut dirs_to_chmod: Vec<(AbsoluteSystemPathBuf, u32)> = Vec::new();

    for entry in entries {
        if let PlannedEntry::Dir {
            path,
            #[cfg(unix)]
            mode,
        } = entry
        {
            let full = src.resolve(&AnchoredSystemPathBuf::try_from(path.as_str()).unwrap());
            fs::create_dir_all(full.as_std_path())
                .map_err(|e| TestCaseError::fail(format!("create src dir {path}: {e}")))?;
            #[cfg(unix)]
            dirs_to_chmod.push((full, *mode));
        }
    }

    for entry in entries {
        match entry {
            PlannedEntry::Dir { .. } => {}
            PlannedEntry::File {
                path,
                bytes,
                #[cfg(unix)]
                mode,
            } => {
                let full = src.resolve(&AnchoredSystemPathBuf::try_from(path.as_str()).unwrap());
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent.as_std_path())
                        .map_err(|e| TestCaseError::fail(format!("mkdir parent {path}: {e}")))?;
                }
                fs::write(full.as_std_path(), bytes)
                    .map_err(|e| TestCaseError::fail(format!("write src file {path}: {e}")))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(full.as_std_path(), fs::Permissions::from_mode(*mode))
                        .map_err(|e| TestCaseError::fail(format!("chmod src file {path}: {e}")))?;
                }
            }
            PlannedEntry::Symlink {
                path,
                target,
                target_is_dir,
            } => {
                let full = src.resolve(&AnchoredSystemPathBuf::try_from(path.as_str()).unwrap());
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent.as_std_path()).map_err(|e| {
                        TestCaseError::fail(format!("mkdir link parent {path}: {e}"))
                    })?;
                }
                if *target_is_dir {
                    full.symlink_to_dir(target.as_str())
                        .map_err(|e| TestCaseError::fail(format!("symlink dir {path}: {e}")))?;
                } else {
                    full.symlink_to_file(target.as_str())
                        .map_err(|e| TestCaseError::fail(format!("symlink file {path}: {e}")))?;
                }
            }
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        dirs_to_chmod.sort_by_key(|a| std::cmp::Reverse(a.0.as_str().len()));
        for (full, mode) in dirs_to_chmod {
            fs::set_permissions(full.as_std_path(), fs::Permissions::from_mode(mode))
                .map_err(|e| TestCaseError::fail(format!("chmod src dir {full}: {e}")))?;
        }
    }

    Ok(())
}

fn insert_implicit_ancestors(
    tree: &mut BTreeMap<String, TreeEntry>,
    rel_path: &str,
    #[cfg(unix)] allowed_mask: u32,
) {
    let mut prefix = String::new();
    let components: Vec<&str> = rel_path.split('/').collect();
    for component in &components[..components.len().saturating_sub(1)] {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(component);
        tree.entry(prefix.clone()).or_insert(TreeEntry::Dir {
            #[cfg(unix)]
            mode: 0o755 & allowed_mask,
        });
    }
}

fn expected_restored_tree(
    entries: &[PlannedEntry],
    include_sentinel: bool,
    #[cfg(unix)] allowed_mask: u32,
    #[cfg(unix)] sentinel_mode: u32,
) -> BTreeMap<String, TreeEntry> {
    let mut tree = BTreeMap::new();

    if include_sentinel {
        tree.insert(
            SENTINEL_PATH.to_owned(),
            TreeEntry::File {
                bytes: SENTINEL_BYTES.to_vec(),
                #[cfg(unix)]
                mode: sentinel_mode,
            },
        );
    }

    for entry in entries {
        match entry {
            PlannedEntry::Dir {
                path,
                #[cfg(unix)]
                mode,
            } => {
                // `open_or_create_directory` passes `mode & 0o777` for every missing
                // component along the directory path when creating it.
                let mut prefix = String::new();
                for component in path.split('/') {
                    if !prefix.is_empty() {
                        prefix.push('/');
                    }
                    prefix.push_str(component);
                    tree.entry(prefix.clone()).or_insert(TreeEntry::Dir {
                        #[cfg(unix)]
                        mode: (*mode & 0o777) & allowed_mask,
                    });
                }
            }
            PlannedEntry::File {
                path,
                bytes,
                #[cfg(unix)]
                mode,
            } => {
                insert_implicit_ancestors(
                    &mut tree,
                    path,
                    #[cfg(unix)]
                    allowed_mask,
                );
                tree.insert(
                    path.clone(),
                    TreeEntry::File {
                        bytes: bytes.clone(),
                        #[cfg(unix)]
                        mode: (*mode & 0o777) & allowed_mask,
                    },
                );
            }
            PlannedEntry::Symlink { path, target, .. } => {
                insert_implicit_ancestors(
                    &mut tree,
                    path,
                    #[cfg(unix)]
                    allowed_mask,
                );
                tree.insert(
                    path.clone(),
                    TreeEntry::Symlink {
                        target: target.clone(),
                    },
                );
            }
        }
    }

    tree
}

fn snapshot_tree(
    anchor: &AbsoluteSystemPath,
) -> Result<BTreeMap<String, TreeEntry>, TestCaseError> {
    let mut out = BTreeMap::new();
    collect_snapshot(anchor.as_std_path(), "", &mut out)?;
    Ok(out)
}

fn collect_snapshot(
    dir: &std::path::Path,
    prefix: &str,
    out: &mut BTreeMap<String, TreeEntry>,
) -> Result<(), TestCaseError> {
    let read_dir = fs::read_dir(dir)
        .map_err(|e| TestCaseError::fail(format!("read_dir {}: {e}", dir.display())))?;
    for entry in read_dir {
        let entry = entry.map_err(|e| TestCaseError::fail(format!("dir entry: {e}")))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| TestCaseError::fail(format!("symlink_metadata {rel}: {e}")))?;

        if meta.is_symlink() {
            let raw_target = fs::read_link(&path)
                .map_err(|e| TestCaseError::fail(format!("read_link {rel}: {e}")))?;
            let normalized = raw_target.to_string_lossy().replace('\\', "/");
            out.insert(rel, TreeEntry::Symlink { target: normalized });
        } else if meta.is_dir() {
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                meta.permissions().mode() & 0o7777
            };
            out.insert(
                rel.clone(),
                TreeEntry::Dir {
                    #[cfg(unix)]
                    mode,
                },
            );
            collect_snapshot(&path, &rel, out)?;
        } else if meta.is_file() {
            let bytes = fs::read(&path)
                .map_err(|e| TestCaseError::fail(format!("read file {rel}: {e}")))?;
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                meta.permissions().mode() & 0o7777
            };
            out.insert(
                rel,
                TreeEntry::File {
                    bytes,
                    #[cfg(unix)]
                    mode,
                },
            );
        } else {
            return Err(TestCaseError::fail(format!(
                "unexpected file type restored at {rel}"
            )));
        }
    }
    Ok(())
}

enum WrittenArchive {
    Bytes { bytes: Vec<u8>, compressed: bool },
    File { path: AbsoluteSystemPathBuf },
    Spooled { spool: tempfile::SpooledTempFile },
}

impl WrittenArchive {
    fn restore(
        &mut self,
        anchor: &AbsoluteSystemPath,
        previous_manifest: Option<&RestoreManifest>,
    ) -> Result<(Vec<AnchoredSystemPathBuf>, RestoreManifest), TestCaseError> {
        match self {
            Self::Bytes { bytes, compressed } => {
                let mut reader = CacheReader::from_reader(&bytes[..], *compressed)
                    .map_err(|e| TestCaseError::fail(format!("CacheReader::from_reader: {e}")))?;
                reader
                    .restore(anchor, previous_manifest)
                    .map_err(|e| TestCaseError::fail(format!("restore bytes: {e}")))
            }
            Self::File { path } => {
                let mut reader = CacheReader::open(path)
                    .map_err(|e| TestCaseError::fail(format!("CacheReader::open: {e}")))?;
                reader
                    .restore(anchor, previous_manifest)
                    .map_err(|e| TestCaseError::fail(format!("restore file: {e}")))
            }
            Self::Spooled { spool } => {
                spool
                    .seek(SeekFrom::Start(0))
                    .map_err(|e| TestCaseError::fail(format!("spool seek: {e}")))?;
                let mut reader = CacheReader::from_reader(spool, true)
                    .map_err(|e| TestCaseError::fail(format!("CacheReader::from_reader: {e}")))?;
                reader
                    .restore(anchor, previous_manifest)
                    .map_err(|e| TestCaseError::fail(format!("restore spool: {e}")))
            }
        }
    }
}

fn write_archive(
    transport: ArchiveTransport,
    archive_dir: &AbsoluteSystemPath,
    src: &AbsoluteSystemPath,
    paths: &[AnchoredSystemPathBuf],
) -> Result<(WrittenArchive, RestoreManifest), TestCaseError> {
    match transport {
        ArchiveTransport::MemoryUncompressed => {
            let mut bytes = Vec::new();
            let manifest = {
                let mut writer = CacheWriter::from_writer(&mut bytes, false)
                    .map_err(|e| TestCaseError::fail(format!("from_writer(false): {e}")))?;
                let manifest = writer
                    .add_files(src, paths)
                    .map_err(|e| TestCaseError::fail(format!("add_files: {e}")))?;
                writer
                    .finish()
                    .map_err(|e| TestCaseError::fail(format!("finish: {e}")))?;
                manifest
            };
            Ok((
                WrittenArchive::Bytes {
                    bytes,
                    compressed: false,
                },
                manifest,
            ))
        }
        ArchiveTransport::MemoryCompressed => {
            let mut bytes = Vec::new();
            let manifest = {
                let mut writer = CacheWriter::from_writer(&mut bytes, true)
                    .map_err(|e| TestCaseError::fail(format!("from_writer(true): {e}")))?;
                let manifest = writer
                    .add_files(src, paths)
                    .map_err(|e| TestCaseError::fail(format!("add_files: {e}")))?;
                writer
                    .finish()
                    .map_err(|e| TestCaseError::fail(format!("finish: {e}")))?;
                manifest
            };
            Ok((
                WrittenArchive::Bytes {
                    bytes,
                    compressed: true,
                },
                manifest,
            ))
        }
        ArchiveTransport::FileUncompressed => {
            let path = archive_dir.join_component("out.tar");
            let mut writer = CacheWriter::create(&path)
                .map_err(|e| TestCaseError::fail(format!("create(.tar): {e}")))?;
            let manifest = writer
                .add_files(src, paths)
                .map_err(|e| TestCaseError::fail(format!("add_files: {e}")))?;
            writer
                .finish()
                .map_err(|e| TestCaseError::fail(format!("finish: {e}")))?;
            Ok((WrittenArchive::File { path }, manifest))
        }
        ArchiveTransport::FileCompressed => {
            let path = archive_dir.join_component("out.tar.zst");
            let mut writer = CacheWriter::create(&path)
                .map_err(|e| TestCaseError::fail(format!("create(.tar.zst): {e}")))?;
            let manifest = writer
                .add_files(src, paths)
                .map_err(|e| TestCaseError::fail(format!("add_files: {e}")))?;
            writer
                .finish()
                .map_err(|e| TestCaseError::fail(format!("finish: {e}")))?;
            Ok((WrittenArchive::File { path }, manifest))
        }
        ArchiveTransport::SpooledMemoryCompressed => {
            let mut writer = CacheWriter::spooled(64 * 1024)
                .map_err(|e| TestCaseError::fail(format!("spooled(mem): {e}")))?;
            let manifest = writer
                .add_files(src, paths)
                .map_err(|e| TestCaseError::fail(format!("add_files: {e}")))?;
            let spool = writer
                .finish_spooled()
                .map_err(|e| TestCaseError::fail(format!("finish_spooled: {e}")))?;
            Ok((WrittenArchive::Spooled { spool }, manifest))
        }
        ArchiveTransport::SpooledDiskCompressed => {
            let mut writer = CacheWriter::spooled(64)
                .map_err(|e| TestCaseError::fail(format!("spooled(disk): {e}")))?;
            let manifest = writer
                .add_files(src, paths)
                .map_err(|e| TestCaseError::fail(format!("add_files: {e}")))?;
            let spool = writer
                .finish_spooled()
                .map_err(|e| TestCaseError::fail(format!("finish_spooled: {e}")))?;
            Ok((WrittenArchive::Spooled { spool }, manifest))
        }
    }
}

fn write_sentinel(dir: &AbsoluteSystemPath) -> Result<u32, TestCaseError> {
    let sentinel = dir.join_component(SENTINEL_PATH);
    fs::write(sentinel.as_std_path(), SENTINEL_BYTES)
        .map_err(|e| TestCaseError::fail(format!("write sentinel: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::symlink_metadata(sentinel.as_std_path())
            .map_err(|e| TestCaseError::fail(format!("sentinel metadata: {e}")))?
            .permissions()
            .mode()
            & 0o7777;
        Ok(mode)
    }
    #[cfg(not(unix))]
    {
        Ok(0)
    }
}

fn check_round_trip(spec: &GeneratedTree) -> Result<(), TestCaseError> {
    let work = tempdir().map_err(|e| TestCaseError::fail(format!("tempdir: {e}")))?;
    let work_root = AbsoluteSystemPathBuf::try_from(work.path())
        .map_err(|e| TestCaseError::fail(format!("work_root: {e}")))?;
    let src = work_root.join_component("src");
    let archive_dir = work_root.join_component("archive");
    let dst = work_root.join_component("dst");
    let stale_dst = work_root.join_component("stale_dst");
    for dir in [&src, &archive_dir, &dst, &stale_dst] {
        fs::create_dir_all(dir.as_std_path())
            .map_err(|e| TestCaseError::fail(format!("mkdir {dir}: {e}")))?;
    }

    #[cfg(unix)]
    let allowed_mask = effective_permission_mask(&work_root)?;
    let sentinel_mode = write_sentinel(&dst)?;
    let stale_sentinel_mode = write_sentinel(&stale_dst)?;
    #[cfg(not(unix))]
    let _ = (sentinel_mode, stale_sentinel_mode);

    let planned = plan_entries(spec);
    materialize_source(&src, &planned)?;

    let archived_paths: Vec<AnchoredSystemPathBuf> = planned
        .iter()
        .map(|entry| AnchoredSystemPathBuf::try_from(entry.path()).unwrap())
        .collect();
    let expected_path_set: BTreeSet<String> = planned
        .iter()
        .map(|entry| entry.path().to_owned())
        .collect();

    let (mut archive, write_manifest) =
        write_archive(spec.transport, &archive_dir, &src, &archived_paths)?;
    let write_validated = write_manifest
        .validate_all(&src, &ArchivePathRemap::none())
        .ok_or_else(|| TestCaseError::fail("write-side manifest should validate against src"))?;
    prop_assert_eq!(
        write_validated
            .iter()
            .map(|p| p.to_unix().into_inner())
            .collect::<BTreeSet<_>>(),
        expected_path_set.clone()
    );
    prop_assert!(
        write_manifest
            .validate_all(&dst, &ArchivePathRemap::none())
            .is_none(),
        "write-side manifest must not validate against a different anchor"
    );

    let (restored, manifest) = archive.restore(&dst, None)?;
    let restored_set: BTreeSet<String> =
        restored.iter().map(|p| p.to_unix().into_inner()).collect();
    prop_assert_eq!(restored_set, expected_path_set.clone());

    let expected_tree = expected_restored_tree(
        &planned,
        true,
        #[cfg(unix)]
        allowed_mask,
        #[cfg(unix)]
        sentinel_mode,
    );
    prop_assert_eq!(snapshot_tree(&dst)?, expected_tree.clone());

    // Archive symlink targets are restored verbatim with Unix separators; read
    // resolution through `/` relative links is guaranteed on Unix.
    #[cfg(unix)]
    if let Some(first_file) = spec.files.first() {
        for link_path in ["link-to-file", "links/up-to-file", "chain/a"] {
            if expected_tree.contains_key(link_path) {
                let resolved = dst.resolve(&AnchoredSystemPathBuf::try_from(link_path).unwrap());
                let resolved_bytes = fs::read(resolved.as_std_path())
                    .map_err(|e| TestCaseError::fail(format!("read via {link_path}: {e}")))?;
                prop_assert_eq!(resolved_bytes, first_file.bytes.as_slice());
            }
        }
    }

    let validated = manifest
        .validate_all(&dst, &ArchivePathRemap::none())
        .ok_or_else(|| TestCaseError::fail("fresh restore manifest should validate cleanly"))?;
    let validated_set: BTreeSet<String> =
        validated.iter().map(|p| p.to_unix().into_inner()).collect();
    prop_assert_eq!(validated_set, expected_path_set.clone());

    let (repeat_restored, _) = archive.restore(&dst, Some(&manifest))?;
    let repeat_set: BTreeSet<String> = repeat_restored
        .iter()
        .map(|p| p.to_unix().into_inner())
        .collect();
    prop_assert_eq!(repeat_set, expected_path_set.clone());
    prop_assert_eq!(snapshot_tree(&dst)?, expected_tree.clone());

    if let Some(first_file) = spec.files.first() {
        let first_rel = FILE_PATHS[first_file.path_idx];
        let first_full = dst.resolve(&AnchoredSystemPathBuf::try_from(first_rel).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(first_full.as_std_path(), fs::Permissions::from_mode(0o644))
                .map_err(|e| TestCaseError::fail(format!("chmod before tamper: {e}")))?;
        }
        let mut tampered = first_file.bytes.clone();
        tampered.extend_from_slice(b"-tampered");
        fs::write(first_full.as_std_path(), tampered)
            .map_err(|e| TestCaseError::fail(format!("tamper {first_rel}: {e}")))?;
        prop_assert!(
            manifest
                .validate_all(&dst, &ArchivePathRemap::none())
                .is_none(),
            "manifest should invalidate after file content tamper"
        );
    }
    if let Some(second_file) = spec.files.get(1) {
        let second_rel = FILE_PATHS[second_file.path_idx];
        let second_full = dst.resolve(&AnchoredSystemPathBuf::try_from(second_rel).unwrap());
        fs::remove_file(second_full.as_std_path())
            .map_err(|e| TestCaseError::fail(format!("remove {second_rel}: {e}")))?;
    }
    if expected_tree.contains_key("dangling-link") {
        let link_full = dst.join_component("dangling-link");
        fs::remove_file(link_full.as_std_path())
            .map_err(|e| TestCaseError::fail(format!("remove dangling-link: {e}")))?;
        link_full
            .symlink_to_file("tampered-target")
            .map_err(|e| TestCaseError::fail(format!("tamper dangling-link: {e}")))?;
        prop_assert!(
            manifest
                .validate_all(&dst, &ArchivePathRemap::none())
                .is_none(),
            "manifest should invalidate after symlink target tamper"
        );
    }

    let (repaired, _) = archive.restore(&dst, Some(&manifest))?;
    let repaired_set: BTreeSet<String> =
        repaired.iter().map(|p| p.to_unix().into_inner()).collect();
    prop_assert_eq!(repaired_set, expected_path_set.clone());
    prop_assert_eq!(&snapshot_tree(&dst)?, &expected_tree);

    for file in &spec.files {
        let rel = FILE_PATHS[file.path_idx];
        let full = stale_dst.resolve(&AnchoredSystemPathBuf::try_from(rel).unwrap());
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent.as_std_path())
                .map_err(|e| TestCaseError::fail(format!("mkdir stale parent {rel}: {e}")))?;
        }
        fs::write(full.as_std_path(), b"stale-conflicting-bytes")
            .map_err(|e| TestCaseError::fail(format!("write stale {rel}: {e}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(full.as_std_path(), fs::Permissions::from_mode(0o600))
                .map_err(|e| TestCaseError::fail(format!("chmod stale {rel}: {e}")))?;
        }
    }

    if expected_tree.contains_key("link-to-file") {
        let stale_link = stale_dst.join_component("link-to-file");
        fs::write(stale_link.as_std_path(), b"stale-file-at-symlink-path")
            .map_err(|e| TestCaseError::fail(format!("write stale link-to-file: {e}")))?;
    }

    let (overwritten, _) = archive.restore(&stale_dst, None)?;
    let overwritten_set: BTreeSet<String> = overwritten
        .iter()
        .map(|p| p.to_unix().into_inner())
        .collect();
    prop_assert_eq!(overwritten_set, expected_path_set);

    // Restore does not chmod pre-existing directories, so parents created for
    // stale files via `fs::create_dir_all` keep their `0o777 & !umask` mode.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut expected_stale_tree = expected_restored_tree(
        &planned,
        true,
        #[cfg(unix)]
        allowed_mask,
        #[cfg(unix)]
        stale_sentinel_mode,
    );
    #[cfg(unix)]
    for file in &spec.files {
        let rel = FILE_PATHS[file.path_idx];
        let mut prefix = String::new();
        let components: Vec<&str> = rel.split('/').collect();
        for component in &components[..components.len().saturating_sub(1)] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(component);
            expected_stale_tree.insert(
                prefix.clone(),
                TreeEntry::Dir {
                    mode: 0o777 & allowed_mask,
                },
            );
        }
    }
    prop_assert_eq!(snapshot_tree(&stale_dst)?, expected_stale_tree);

    Ok(())
}

#[test]
fn all_transports_and_entry_orders_preserve_tree() {
    for transport in ArchiveTransport::ALL {
        for order in EntryOrder::ALL {
            let tree = GeneratedTree {
                files: vec![
                    GeneratedFile {
                        path_idx: 0,
                        bytes: b"hello world\n".to_vec(),
                        mode_idx: 0,
                    },
                    GeneratedFile {
                        path_idx: 1,
                        bytes: Vec::new(),
                        mode_idx: 1,
                    },
                    GeneratedFile {
                        path_idx: 2,
                        bytes: vec![0, 1, 2, 254, 255],
                        mode_idx: 2,
                    },
                    GeneratedFile {
                        path_idx: 3,
                        bytes: b"spaces in path".to_vec(),
                        mode_idx: 4,
                    },
                    GeneratedFile {
                        path_idx: 4,
                        bytes: b"#!/bin/sh\necho ok\n".to_vec(),
                        mode_idx: 3,
                    },
                    GeneratedFile {
                        path_idx: 5,
                        bytes: b"*.log\n".to_vec(),
                        mode_idx: 0,
                    },
                ],
                dirs: vec![
                    GeneratedDir {
                        path_idx: 0,
                        mode_idx: 2,
                    },
                    GeneratedDir {
                        path_idx: 1,
                        mode_idx: 1,
                    },
                    GeneratedDir {
                        path_idx: 3,
                        mode_idx: 0,
                    },
                ],
                include_file_symlink: true,
                include_relative_parent_symlink: true,
                include_dir_symlink: true,
                include_symlink_chain: true,
                include_broken_symlink: true,
                transport,
                order,
            };
            check_round_trip(&tree).unwrap_or_else(|err| {
                panic!("round trip failed for ({transport:?}, {order:?}): {err}")
            });
        }
    }
}

#[test]
fn archive_round_trip_matches_expected_tree() {
    proptest!(
        proptest_config(DEFAULT_ROUNDTRIP_CASES),
        |(tree in tree_strategy())| {
            check_round_trip(&tree)?;
        }
    );
}

#[test]
#[ignore = "extended generated cache archive round-trip exploration; run with --ignored"]
fn extended_archive_round_trip_matches_expected_tree() {
    proptest!(
        proptest_config(EXTENDED_ROUNDTRIP_CASES),
        |(tree in tree_strategy())| {
            check_round_trip(&tree)?;
        }
    );
}
