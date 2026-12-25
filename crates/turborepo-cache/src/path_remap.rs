use std::backtrace::Backtrace;

use turbopath::{AnchoredSystemPath, AnchoredSystemPathBuf};

use crate::{CacheError, cache_archive};

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemapEntry {
    disk_path: AnchoredSystemPathBuf,
    disk_unix: String,
    archive_path: AnchoredSystemPathBuf,
    archive_unix: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchivePathRemap {
    entry: Option<RemapEntry>,
}

impl ArchivePathRemap {
    pub fn none() -> Self {
        Self { entry: None }
    }

    pub fn single(
        disk_path: AnchoredSystemPathBuf,
        archive_path: AnchoredSystemPathBuf,
    ) -> Result<Self, CacheError> {
        if disk_path.as_str().is_empty() || archive_path.as_str().is_empty() {
            return Err(cache_archive::Error::InvalidRemapPath(
                format!("empty remap path: disk={disk_path:?}, archive={archive_path:?}"),
                Backtrace::capture(),
            )
            .into());
        }

        cache_archive::validate_restore_path(&disk_path)?;
        cache_archive::validate_restore_path(&archive_path)?;

        if disk_path == archive_path {
            return Ok(Self::none());
        }

        let disk_unix = disk_path.to_unix().into_inner();
        let archive_unix = archive_path.to_unix().into_inner();

        Ok(Self {
            entry: Some(RemapEntry {
                disk_path,
                disk_unix,
                archive_path,
                archive_unix,
            }),
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entry.is_none()
    }

    pub(crate) fn disk_to_archive(&self, path: &AnchoredSystemPath) -> Option<&AnchoredSystemPath> {
        self.entry
            .as_ref()
            .filter(|entry| &*entry.disk_path == path)
            .map(|entry| entry.archive_path.as_ref())
    }

    pub(crate) fn archive_to_disk(&self, path: &AnchoredSystemPath) -> Option<&AnchoredSystemPath> {
        self.entry
            .as_ref()
            .filter(|entry| &*entry.archive_path == path)
            .map(|entry| entry.disk_path.as_ref())
    }

    pub(crate) fn matches_archive_unix(&self, unix_path: &str) -> bool {
        self.entry
            .as_ref()
            .is_some_and(|entry| entry.archive_unix == unix_path)
    }

    pub(crate) fn matches_disk_unix(&self, unix_path: &str) -> bool {
        self.entry
            .as_ref()
            .is_some_and(|entry| entry.disk_unix == unix_path)
    }

    pub(crate) fn entry_unix_pair(&self) -> Option<(&str, &str)> {
        self.entry
            .as_ref()
            .map(|entry| (entry.archive_unix.as_str(), entry.disk_unix.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Read, sync::Arc};

    use anyhow::Result;
    use camino::Utf8Path;
    use tempfile::tempdir;
    use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf};

    use super::ArchivePathRemap;
    use crate::{
        CacheActions, CacheError, CacheSource,
        artifact_body::Artifact,
        cache_archive::{self, CacheReader, CacheWriter, RestoreManifest},
        fs::{FSCache, LocalLookup},
        multiplexer::{CacheMultiplexer, StoreTier},
        store::{ArtifactStore, StoreAvailability, StoreFuture, StoreGet},
    };

    fn tar_entry_paths(archive_path: &AbsoluteSystemPath) -> Result<Vec<String>> {
        let file = archive_path.open()?;
        let decoder = zstd::Decoder::new(file)?;
        let mut archive = tar::Archive::new(decoder);
        let mut paths = Vec::new();
        for entry in archive.entries()? {
            let entry = entry?;
            paths.push(entry.path()?.to_string_lossy().into_owned());
        }
        Ok(paths)
    }

    struct SinkStore {
        bytes: std::sync::Mutex<Option<Vec<u8>>>,
    }

    impl SinkStore {
        fn new() -> Self {
            Self {
                bytes: std::sync::Mutex::new(None),
            }
        }
    }

    impl ArtifactStore for SinkStore {
        fn name(&self) -> &'static str {
            "sink"
        }

        fn availability(&self) -> StoreAvailability {
            StoreAvailability::ReadWrite
        }

        fn exists<'a>(
            &'a self,
            _key: &'a str,
        ) -> StoreFuture<'a, Result<Option<crate::CacheHitMetadata>, CacheError>> {
            Box::pin(std::future::ready(Ok(None)))
        }

        fn get<'a>(
            &'a self,
            _anchor: &'a AbsoluteSystemPath,
            _key: &'a str,
            _remap: &'a ArchivePathRemap,
        ) -> StoreFuture<'a, Result<Option<StoreGet>, CacheError>> {
            let bytes = self.bytes.lock().unwrap().clone();
            Box::pin(std::future::ready(Ok(bytes.map(|data| {
                StoreGet::Archive {
                    metadata: crate::CacheHitMetadata {
                        source: CacheSource::Remote,
                        time_saved: 42,
                        sha: None,
                        dirty_hash: None,
                    },
                    body: Arc::new(crate::artifact_body::ArtifactBody::InMemory(data.into())),
                    previous_manifest: None,
                }
            }))))
        }

        fn put<'a>(
            &'a self,
            _key: &'a str,
            artifact: &'a Arc<Artifact>,
            _duration: u64,
            _sha: Option<&'a str>,
            _dirty_hash: Option<&'a str>,
        ) -> StoreFuture<'a, Result<(), CacheError>> {
            let mut out = Vec::new();
            let res = artifact
                .body()
                .copy_to(&mut out)
                .map(|()| {
                    *self.bytes.lock().unwrap() = Some(out);
                })
                .map_err(|source| {
                    CacheError::from(cache_archive::Error::IO {
                        operation: "put_from_reader",
                        source,
                        backtrace: std::backtrace::Backtrace::capture(),
                    })
                });
            Box::pin(std::future::ready(res))
        }
    }

    #[test]
    fn single_validation_rejects_empty_and_git_paths() -> Result<()> {
        let valid = AnchoredSystemPathBuf::from_raw("apps/web/.turbo/turbo-build.log")?;
        let empty = AnchoredSystemPathBuf::from_raw("")?;
        assert!(matches!(
            ArchivePathRemap::single(empty.clone(), valid.clone()),
            Err(CacheError::Archive(cache_archive::Error::InvalidRemapPath(
                ..
            )))
        ));
        assert!(matches!(
            ArchivePathRemap::single(valid.clone(), empty),
            Err(CacheError::Archive(cache_archive::Error::InvalidRemapPath(
                ..
            )))
        ));

        let git_path = AnchoredSystemPathBuf::from_raw(".git/hooks/pre-commit")?;
        assert!(matches!(
            ArchivePathRemap::single(git_path.clone(), valid.clone()),
            Err(CacheError::Archive(cache_archive::Error::GitMetadataWrite(
                ..
            )))
        ));
        assert!(matches!(
            ArchivePathRemap::single(valid.clone(), git_path),
            Err(CacheError::Archive(cache_archive::Error::GitMetadataWrite(
                ..
            )))
        ));

        let identity = ArchivePathRemap::single(valid.clone(), valid)?;
        assert!(identity.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn round_trip_local_only_and_multi_store_preserve_wire_format_and_avoid_package_turbo_dir()
    -> Result<()> {
        let log_disk = AnchoredSystemPathBuf::from_raw(
            ".turbo/task-logs/turbo-web-build-deadbeef01234567.log",
        )?;
        let log_archive = AnchoredSystemPathBuf::from_raw("apps/web/.turbo/turbo-build.log")?;
        let dist_file = AnchoredSystemPathBuf::from_raw("apps/web/dist/index.js")?;
        let remap = ArchivePathRemap::single(log_disk.clone(), log_archive.clone())?;

        for multi_store in [false, true] {
            let repo = tempdir()?;
            let repo_root = AbsoluteSystemPathBuf::try_from(repo.path())?;
            let cache_dir = tempdir()?;
            let cache_root = AbsoluteSystemPathBuf::try_from(cache_dir.path())?;

            repo_root.resolve(&log_disk).ensure_dir()?;
            repo_root
                .resolve(&log_disk)
                .create_with_contents("task output\n")?;
            repo_root.resolve(&dist_file).ensure_dir()?;
            repo_root
                .resolve(&dist_file)
                .create_with_contents("console.log('hi');")?;

            let fs = Arc::new(FSCache::new(Utf8Path::new("cache"), &cache_root, None)?);
            let sink = Arc::new(SinkStore::new());
            let mut tiers = vec![StoreTier::new(fs.clone(), CacheActions::enabled())];
            if multi_store {
                tiers.push(StoreTier::new(sink.clone(), CacheActions::enabled()));
            }
            let mux = CacheMultiplexer::from_stores(tiers);

            let files = vec![log_disk.clone(), dist_file.clone()];
            mux.put_with_remap(&repo_root, "hash1", &files, &remap, 100, None, None)
                .await?;

            let archive_path = fs.cache_directory().join_component("hash1.tar.zst");
            let entries = tar_entry_paths(&archive_path)?;
            assert_eq!(
                entries,
                vec![
                    "apps/web/.turbo/turbo-build.log".to_string(),
                    "apps/web/dist/index.js".to_string(),
                ]
            );

            let fresh = tempdir()?;
            let fresh_root = AbsoluteSystemPathBuf::try_from(fresh.path())?;
            let (_, restored) = mux
                .fetch_with_remap(&fresh_root, "hash1", &remap)
                .await?
                .expect("cache hit");
            assert_eq!(restored, vec![log_disk.clone(), dist_file.clone()]);
            assert_eq!(
                fresh_root.resolve(&log_disk).read_to_string()?,
                "task output\n"
            );
            assert_eq!(
                fresh_root.resolve(&dist_file).read_to_string()?,
                "console.log('hi');"
            );
            assert!(
                !fresh_root
                    .join_components(&["apps", "web", ".turbo"])
                    .exists(),
                "package .turbo directory must not be created on restore"
            );

            assert!(matches!(
                fs.lookup(&fresh_root, "hash1", u64::MAX, &remap)?,
                LocalLookup::Unchanged(_, _)
            ));
        }

        Ok(())
    }

    #[tokio::test]
    async fn legacy_v1_archive_upgrades_to_v2_skips_unchanged_outputs_and_is_downgrade_safe()
    -> Result<()> {
        let repo = tempdir()?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo.path())?;
        let cache_dir = tempdir()?;
        let cache_root = AbsoluteSystemPathBuf::try_from(cache_dir.path())?;

        let log_disk = AnchoredSystemPathBuf::from_raw(
            ".turbo/task-logs/turbo-web-build-deadbeef01234567.log",
        )?;
        let log_archive = AnchoredSystemPathBuf::from_raw("apps/web/.turbo/turbo-build.log")?;
        let dist_file = AnchoredSystemPathBuf::from_raw("apps/web/dist/index.js")?;
        let remap = ArchivePathRemap::single(log_disk.clone(), log_archive.clone())?;

        repo_root.resolve(&log_archive).ensure_dir()?;
        repo_root
            .resolve(&log_archive)
            .create_with_contents("legacy log\n")?;
        repo_root.resolve(&dist_file).ensure_dir()?;
        repo_root
            .resolve(&dist_file)
            .create_with_contents("unchanged output")?;

        let fs = Arc::new(FSCache::new(Utf8Path::new("cache"), &cache_root, None)?);
        fs.put(
            &repo_root,
            "legacy_hash",
            &[log_archive.clone(), dist_file.clone()],
            50,
            None,
            None,
        )?;

        let manifest_path = fs
            .cache_directory()
            .join_component("legacy_hash-manifest.json");
        let mut raw_manifest: serde_json::Value =
            serde_json::from_str(&manifest_path.read_to_string()?)?;
        raw_manifest["version"] = serde_json::json!(1);
        manifest_path.create_with_contents(serde_json::to_string(&raw_manifest)?)?;

        repo_root
            .join_components(&["apps", "web", ".turbo"])
            .remove_dir_all()?;

        let dist_before = repo_root.resolve(&dist_file).symlink_metadata()?;
        let mux = CacheMultiplexer::from_stores(vec![StoreTier::new(
            fs.clone(),
            CacheActions::enabled(),
        )]);
        let (_, restored) = mux
            .fetch_with_remap(&repo_root, "legacy_hash", &remap)
            .await?
            .expect("cache hit");
        assert_eq!(restored, vec![log_disk.clone(), dist_file.clone()]);
        assert_eq!(
            repo_root.resolve(&log_disk).read_to_string()?,
            "legacy log\n"
        );
        assert!(
            !repo_root
                .join_components(&["apps", "web", ".turbo"])
                .exists()
        );

        let dist_after = repo_root.resolve(&dist_file).symlink_metadata()?;
        assert_eq!(dist_before.modified()?, dist_after.modified()?);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(dist_before.ino(), dist_after.ino());
        }

        let rewritten_raw: serde_json::Value =
            serde_json::from_str(&manifest_path.read_to_string()?)?;
        assert_eq!(rewritten_raw["version"], serde_json::json!(2));

        let rewritten = RestoreManifest::read(&manifest_path).expect("manifest exists");
        assert!(rewritten.validate_all(&repo_root, &remap).is_some());
        assert!(
            rewritten
                .validate_all(&repo_root, &ArchivePathRemap::none())
                .is_none()
        );
        let other_remap = ArchivePathRemap::single(
            AnchoredSystemPathBuf::from_raw(
                ".turbo/task-logs/turbo-other-build-0000000000000000.log",
            )?,
            log_archive.clone(),
        )?;
        assert!(rewritten.validate_all(&repo_root, &other_remap).is_none());

        Ok(())
    }

    #[tokio::test]
    async fn partial_restore_with_skipped_remapped_log_preserves_applied_remaps() -> Result<()> {
        let repo = tempdir()?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo.path())?;
        let cache_dir = tempdir()?;
        let cache_root = AbsoluteSystemPathBuf::try_from(cache_dir.path())?;

        let log_disk = AnchoredSystemPathBuf::from_raw(
            ".turbo/task-logs/turbo-web-build-deadbeef01234567.log",
        )?;
        let log_archive = AnchoredSystemPathBuf::from_raw("apps/web/.turbo/turbo-build.log")?;
        let dist_file = AnchoredSystemPathBuf::from_raw("apps/web/dist/index.js")?;
        let remap = ArchivePathRemap::single(log_disk.clone(), log_archive.clone())?;

        repo_root.resolve(&log_disk).ensure_dir()?;
        repo_root
            .resolve(&log_disk)
            .create_with_contents("same log\n")?;
        repo_root.resolve(&dist_file).ensure_dir()?;
        repo_root
            .resolve(&dist_file)
            .create_with_contents("original")?;

        let fs = Arc::new(FSCache::new(Utf8Path::new("cache"), &cache_root, None)?);
        let mux = CacheMultiplexer::from_stores(vec![StoreTier::new(
            fs.clone(),
            CacheActions::enabled(),
        )]);
        mux.put_with_remap(
            &repo_root,
            "partial_hash",
            &[log_disk.clone(), dist_file.clone()],
            &remap,
            25,
            None,
            None,
        )
        .await?;

        repo_root
            .resolve(&dist_file)
            .create_with_contents("dirty")?;
        let log_before = repo_root.resolve(&log_disk).symlink_metadata()?;

        mux.fetch_with_remap(&repo_root, "partial_hash", &remap)
            .await?
            .expect("cache hit");

        let log_after = repo_root.resolve(&log_disk).symlink_metadata()?;
        assert_eq!(log_before.modified()?, log_after.modified()?);

        assert!(matches!(
            fs.lookup(&repo_root, "partial_hash", u64::MAX, &remap)?,
            LocalLookup::Unchanged(_, _)
        ));
        assert!(matches!(
            fs.lookup(
                &repo_root,
                "partial_hash",
                u64::MAX,
                &ArchivePathRemap::none()
            )?,
            LocalLookup::Restore(_)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn manifest_too_large_fallback_still_applies_remap() -> Result<()> {
        let repo = tempdir()?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo.path())?;
        let cache_dir = tempdir()?;
        let cache_root = AbsoluteSystemPathBuf::try_from(cache_dir.path())?;

        let log_disk = AnchoredSystemPathBuf::from_raw(
            ".turbo/task-logs/turbo-web-build-deadbeef01234567.log",
        )?;
        let log_archive = AnchoredSystemPathBuf::from_raw("apps/web/.turbo/turbo-build.log")?;
        let remap = ArchivePathRemap::single(log_disk.clone(), log_archive.clone())?;

        repo_root.resolve(&log_disk).ensure_dir()?;
        repo_root
            .resolve(&log_disk)
            .create_with_contents("large manifest log\n")?;

        let fs = Arc::new(FSCache::new(Utf8Path::new("cache"), &cache_root, None)?);
        fs.put_with_remap(
            &repo_root,
            "huge_manifest",
            std::slice::from_ref(&log_disk),
            &remap,
            10,
            None,
            None,
        )?;

        let manifest_path = fs
            .cache_directory()
            .join_component("huge_manifest-manifest.json");
        manifest_path.create_with_contents(format!("{}{}", " ", " ".repeat(300 * 1024)))?;

        let fresh = tempdir()?;
        let fresh_root = AbsoluteSystemPathBuf::try_from(fresh.path())?;
        let mux = CacheMultiplexer::from_stores(vec![StoreTier::new(
            fs.clone(),
            CacheActions::enabled(),
        )]);
        let (_, restored) = mux
            .fetch_with_remap(&fresh_root, "huge_manifest", &remap)
            .await?
            .expect("cache hit");
        assert_eq!(restored, vec![log_disk.clone()]);
        assert_eq!(
            fresh_root.resolve(&log_disk).read_to_string()?,
            "large manifest log\n"
        );
        assert!(
            !fresh_root
                .join_components(&["apps", "web", ".turbo"])
                .exists()
        );
        Ok(())
    }

    #[test]
    fn duplicate_archive_path_and_mapped_non_regular_entry_are_rejected() -> Result<()> {
        let repo = tempdir()?;
        let repo_root = AbsoluteSystemPathBuf::try_from(repo.path())?;

        let log_disk = AnchoredSystemPathBuf::from_raw(
            ".turbo/task-logs/turbo-web-build-deadbeef01234567.log",
        )?;
        let log_archive = AnchoredSystemPathBuf::from_raw("apps/web/.turbo/turbo-build.log")?;
        let remap = ArchivePathRemap::single(log_disk.clone(), log_archive.clone())?;

        repo_root.resolve(&log_disk).ensure_dir()?;
        repo_root
            .resolve(&log_disk)
            .create_with_contents("centralized\n")?;
        repo_root.resolve(&log_archive).ensure_dir()?;
        repo_root
            .resolve(&log_archive)
            .create_with_contents("legacy\n")?;

        let mut buf = Vec::new();
        let mut writer = CacheWriter::from_writer(&mut buf, false)?;
        let err = writer
            .add_files_with_remap(&repo_root, &[log_disk.clone(), log_archive.clone()], &remap)
            .unwrap_err();
        assert!(matches!(
            err,
            cache_archive::Error::DuplicateArchivePath(..)
        ));

        #[cfg(unix)]
        {
            let target = repo_root.join_component("real.log");
            target.create_with_contents("real\n")?;
            let symlink_disk = repo_root.resolve(&log_disk);
            symlink_disk.remove_file()?;
            symlink_disk.symlink_to_file("../../real.log")?;

            let mut buf = Vec::new();
            let mut writer = CacheWriter::from_writer(&mut buf, false)?;
            let err = writer
                .add_files_with_remap(&repo_root, &[log_disk], &remap)
                .unwrap_err();
            assert!(matches!(
                err,
                cache_archive::Error::MappedNonRegularEntry(..)
            ));
        }

        Ok(())
    }

    #[test]
    fn conflicting_restore_destination_rejects_duplicate_and_symlink_collisions() -> Result<()> {
        let log_disk = AnchoredSystemPathBuf::from_raw(
            ".turbo/task-logs/turbo-web-build-deadbeef01234567.log",
        )?;
        let log_archive = AnchoredSystemPathBuf::from_raw("apps/web/.turbo/turbo-build.log")?;
        let remap = ArchivePathRemap::single(log_disk.clone(), log_archive.clone())?;

        let build_tar = |entries: Vec<(&str, tar::EntryType, Option<&str>, &[u8])>| -> Vec<u8> {
            let mut out = Vec::new();
            {
                let mut builder = tar::Builder::new(&mut out);
                for (path, ty, link_target, body) in entries {
                    let mut header = tar::Header::new_gnu();
                    header.set_entry_type(ty);
                    header.set_mode(0o644);
                    header.set_size(body.len() as u64);
                    if let Some(target) = link_target {
                        builder.append_link(&mut header, path, target).unwrap();
                    } else {
                        builder.append_data(&mut header, path, body).unwrap();
                    }
                }
                builder.into_inner().unwrap();
            }
            out
        };

        let tar_both_regular = build_tar(vec![
            (
                log_archive.to_unix().as_str(),
                tar::EntryType::Regular,
                None,
                b"from legacy",
            ),
            (
                log_disk.to_unix().as_str(),
                tar::EntryType::Regular,
                None,
                b"from literal",
            ),
        ]);
        let dst = tempdir()?;
        let dst_root = AbsoluteSystemPathBuf::try_from(dst.path())?;
        let err = CacheReader::from_reader(&tar_both_regular[..], false)?
            .restore_with_remap(&dst_root, None, &remap)
            .unwrap_err();
        assert!(matches!(
            err,
            cache_archive::Error::ConflictingRestoreDestination(..)
        ));

        let tar_symlink_then_legacy = build_tar(vec![
            (
                log_disk.to_unix().as_str(),
                tar::EntryType::Symlink,
                Some("missing-target"),
                b"",
            ),
            (
                log_archive.to_unix().as_str(),
                tar::EntryType::Regular,
                None,
                b"from legacy",
            ),
        ]);
        let dst2 = tempdir()?;
        let dst2_root = AbsoluteSystemPathBuf::try_from(dst2.path())?;
        let err = CacheReader::from_reader(&tar_symlink_then_legacy[..], false)?
            .restore_with_remap(&dst2_root, None, &remap)
            .unwrap_err();
        assert!(matches!(
            err,
            cache_archive::Error::ConflictingRestoreDestination(..)
        ));

        let tar_archive_symlink = build_tar(vec![
            (
                "apps/web/.turbo/real.log",
                tar::EntryType::Regular,
                None,
                b"real",
            ),
            (
                log_archive.to_unix().as_str(),
                tar::EntryType::Symlink,
                Some("real.log"),
                b"",
            ),
        ]);
        let dst3 = tempdir()?;
        let dst3_root = AbsoluteSystemPathBuf::try_from(dst3.path())?;
        let (restored, _) = CacheReader::from_reader(&tar_archive_symlink[..], false)?
            .restore_with_remap(&dst3_root, None, &remap)?;
        assert!(restored.contains(&log_archive));
        assert!(!dst3_root.resolve(&log_disk).exists());
        let mut content = String::new();
        dst3_root
            .resolve(&log_archive)
            .open()?
            .read_to_string(&mut content)?;
        assert_eq!(content, "real");

        Ok(())
    }
}
