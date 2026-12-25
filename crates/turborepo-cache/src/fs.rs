use std::{backtrace::Backtrace, sync::Arc, time::Duration};

use camino::Utf8Path;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::{debug, info};
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
use turborepo_analytics::AnalyticsSender;
use turborepo_api_client::{analytics, analytics::AnalyticsEvent};

use crate::{
    ArchivePathRemap, CacheError, CacheHitMetadata, CacheSource,
    artifact_body::{Artifact, ArtifactBody},
    cache_archive::{CacheReader, CacheWriter},
    format::{
        EntryFileKind, EntryPaths, generate_temp_path, is_temp_file_name, parse_entry_file_name,
    },
    store::{ArtifactStore, StoreAvailability, StoreFuture, StoreGet},
};

const MAX_IN_PLACE_MANIFEST_BYTES: u64 = 256 * 1024;

/// Everything that can go wrong in the local cache: its directory, the archive
/// it installs, and the `-meta.json` sidecar it writes beside each archive.
#[derive(Debug, Error)]
pub enum Error {
    #[error("IO error: {source}")]
    IO {
        operation: &'static str,
        #[source]
        source: std::io::Error,
        #[backtrace]
        backtrace: Backtrace,
    },
    #[error("Invalid cache metadata file")]
    InvalidMetadata(serde_json::Error, #[backtrace] Backtrace),
    #[error("Failed to write cache metadata file")]
    MetadataWriteFailure(serde_json::Error, #[backtrace] Backtrace),
    #[error("Invalid file path: {0}")]
    Path(#[from] turbopath::PathError, #[backtrace] Backtrace),
    #[error(transparent)]
    Archive(#[from] crate::cache_archive::Error),
}

#[derive(Clone)]
pub struct FSCache {
    cache_directory: Arc<AbsoluteSystemPathBuf>,
    analytics_recorder: Option<AnalyticsSender>,
}

/// Outcome of [`FSCache::lookup`].
pub(crate) enum LocalLookup {
    /// There is no archive for the hash.
    Miss,
    /// Every output recorded by the restore manifest is unchanged on disk, so
    /// the archive need not be opened.
    Unchanged(CacheHitMetadata, Vec<AnchoredSystemPathBuf>),
    /// The archive must be extracted with [`FSCache::restore`], passing the
    /// manifest so unchanged files can still be skipped.
    Restore(Option<crate::cache_archive::RestoreManifest>),
    /// The manifest is over the caller's size limit and was not read.
    ManifestTooLarge,
}

/// A local entry's `-meta.json` sidecar: the entry's hash, the task duration
/// that produced it, and the Git state the writer passed in, so an entry can be
/// traced back to the commit (and working-tree state) that produced it.
#[derive(Debug, Deserialize, Serialize)]
struct CacheMetadata {
    hash: String,
    duration: u64,
    #[serde(default)]
    sha: Option<String>,
    #[serde(default)]
    dirty_hash: Option<String>,
}

impl CacheMetadata {
    fn read(path: &AbsoluteSystemPath) -> Result<CacheMetadata, Error> {
        serde_json::from_str(
            &path
                .read_to_string_bounded(turbopath::MAX_CONFIG_FILE_BYTES)
                .map_err(|source| crate::fs::Error::IO {
                    operation: "read",
                    source,
                    backtrace: std::backtrace::Backtrace::capture(),
                })?,
        )
        .map_err(|e| Error::InvalidMetadata(e, Backtrace::capture()))
    }
}

impl FSCache {
    fn resolve_cache_dir(
        repo_root: &AbsoluteSystemPath,
        cache_dir: &Utf8Path,
    ) -> AbsoluteSystemPathBuf {
        AbsoluteSystemPathBuf::from_unknown(repo_root, cache_dir)
    }

    #[tracing::instrument(skip_all)]
    pub fn new(
        cache_dir: &Utf8Path,
        repo_root: &AbsoluteSystemPath,
        analytics_recorder: Option<AnalyticsSender>,
    ) -> Result<Self, Error> {
        debug!(
            "FSCache::new called with cache_dir={}, repo_root={}",
            cache_dir, repo_root
        );
        let cache_directory = Self::resolve_cache_dir(repo_root, cache_dir);
        debug!("FSCache resolved cache_directory={}", cache_directory);
        cache_directory
            .create_dir_all()
            .map_err(|source| crate::fs::Error::IO {
                operation: "new",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        Ok(FSCache {
            cache_directory: Arc::new(cache_directory),
            analytics_recorder,
        })
    }

    pub(crate) fn cache_directory(&self) -> &AbsoluteSystemPath {
        self.cache_directory.as_ref()
    }

    fn log_fetch(&self, event: analytics::CacheEvent, hash: &str, duration: u64) {
        // If analytics fails to record, it's not worth failing the cache
        if let Some(analytics_recorder) = &self.analytics_recorder {
            let analytics_event = AnalyticsEvent {
                session_id: None,
                source: analytics::CacheSource::Local,
                event,
                hash: hash.to_string(),
                duration,
            };

            let _ = analytics_recorder.send(analytics_event);
        }
    }

    #[cfg(test)]
    #[tracing::instrument(skip_all)]
    pub fn fetch(
        &self,
        anchor: &AbsoluteSystemPath,
        hash: &str,
    ) -> Result<Option<(CacheHitMetadata, Vec<AnchoredSystemPathBuf>)>, Error> {
        self.fetch_with_remap(anchor, hash, &ArchivePathRemap::none())
    }

    #[tracing::instrument(skip_all)]
    pub(crate) fn fetch_with_remap(
        &self,
        anchor: &AbsoluteSystemPath,
        hash: &str,
        remap: &ArchivePathRemap,
    ) -> Result<Option<(CacheHitMetadata, Vec<AnchoredSystemPathBuf>)>, Error> {
        match self.lookup(anchor, hash, u64::MAX, remap)? {
            LocalLookup::Miss => Ok(None),
            LocalLookup::Unchanged(metadata, files) => Ok(Some((metadata, files))),
            LocalLookup::Restore(previous_manifest) => {
                self.restore(anchor, hash, previous_manifest, remap)
            }
            // Unreachable with an unlimited manifest size, but restoring is
            // always correct.
            LocalLookup::ManifestTooLarge => self.restore(anchor, hash, None, remap),
        }
    }

    /// First step of [`Self::fetch`]. It only reads metadata: the archive's
    /// existence, the restore manifest, one stat per recorded output, and the
    /// archive's metadata sidecar. It never opens the archive.
    ///
    /// Returns [`LocalLookup::ManifestTooLarge`] without reading a manifest
    /// larger than `max_manifest_bytes`, so callers can bound how much
    /// checking they do in place.
    #[tracing::instrument(skip_all)]
    pub(crate) fn lookup(
        &self,
        anchor: &AbsoluteSystemPath,
        hash: &str,
        max_manifest_bytes: u64,
        remap: &ArchivePathRemap,
    ) -> Result<LocalLookup, Error> {
        let paths = EntryPaths::new(&self.cache_directory, hash);

        // Check if the archive exists before doing any work.
        if !paths.archive().as_path().exists() {
            self.log_fetch(analytics::CacheEvent::Miss, hash, 0);
            return Ok(LocalLookup::Miss);
        }

        let manifest_path = paths.manifest();

        let Ok(previous_manifest) =
            crate::cache_archive::RestoreManifest::read_at_most(&manifest_path, max_manifest_bytes)
        else {
            return Ok(LocalLookup::ManifestTooLarge);
        };

        // Fast path: if a manifest exists and ALL files on disk still match,
        // skip opening/decompressing the tar entirely.
        if let Some(ref manifest) = previous_manifest
            && let Some(file_list) = manifest.validate_all(anchor, remap)
        {
            let meta = CacheMetadata::read(&paths.meta())?;
            self.log_fetch(analytics::CacheEvent::Hit, hash, meta.duration);
            return Ok(LocalLookup::Unchanged(
                CacheHitMetadata {
                    time_saved: meta.duration,
                    source: CacheSource::Local,
                    sha: meta.sha,
                    dirty_hash: meta.dirty_hash,
                },
                file_list,
            ));
        }

        Ok(LocalLookup::Restore(previous_manifest))
    }

    /// Second step of [`Self::fetch`]: decompress and extract the archive.
    /// `previous_manifest` lets individual files that still match on disk be
    /// skipped, avoiding unnecessary writes and filesystem notifications.
    #[tracing::instrument(skip_all)]
    pub(crate) fn restore(
        &self,
        anchor: &AbsoluteSystemPath,
        hash: &str,
        previous_manifest: Option<crate::cache_archive::RestoreManifest>,
        remap: &ArchivePathRemap,
    ) -> Result<Option<(CacheHitMetadata, Vec<AnchoredSystemPathBuf>)>, Error> {
        let paths = EntryPaths::new(&self.cache_directory, hash);
        let cache_path = paths.archive();

        let mut cache_reader = match CacheReader::open(&cache_path) {
            Ok(reader) => reader,
            Err(crate::cache_archive::Error::IO { source: ref e, .. })
                if e.kind() == std::io::ErrorKind::NotFound =>
            {
                self.log_fetch(analytics::CacheEvent::Miss, hash, 0);
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };

        let (restored_files, new_manifest) =
            cache_reader.restore_with_remap(anchor, previous_manifest.as_ref(), remap)?;

        // Write the manifest before returning: a detached writer is lost when
        // the process exits first, and every later hit then restores again.
        let _ = new_manifest.write_atomic(&paths.manifest());

        let meta = CacheMetadata::read(&paths.meta())?;

        self.log_fetch(analytics::CacheEvent::Hit, hash, meta.duration);

        Ok(Some((
            CacheHitMetadata {
                time_saved: meta.duration,
                source: CacheSource::Local,
                sha: meta.sha,
                dirty_hash: meta.dirty_hash,
            },
            restored_files,
        )))
    }

    #[tracing::instrument(skip_all)]
    pub(crate) fn exists(&self, hash: &str) -> Result<Option<CacheHitMetadata>, Error> {
        let paths = EntryPaths::new(&self.cache_directory, hash);
        if !paths.archive().as_path().exists() {
            return Ok(None);
        }

        let meta = CacheMetadata::read(&paths.meta());

        let (duration, sha, dirty_hash) = match meta {
            Ok(m) => (m.duration, m.sha, m.dirty_hash),
            Err(_) => (0, None, None),
        };

        Ok(Some(CacheHitMetadata {
            time_saved: duration,
            source: CacheSource::Local,
            sha,
            dirty_hash,
        }))
    }

    /// Writes the `-manifest.json` and `-meta.json` sidecars for an installed
    /// archive.
    fn write_sidecars(
        &self,
        paths: EntryPaths<'_>,
        manifest: &crate::cache_archive::RestoreManifest,
        duration: u64,
        sha: Option<&str>,
        dirty_hash: Option<&str>,
    ) -> Result<(), Error> {
        // Write manifest alongside the archive so the first fetch() can
        // skip decompression when outputs are still on disk.
        let _ = manifest.write_atomic(&paths.manifest());

        // Write metadata file atomically using write-to-temp-then-rename pattern
        let metadata_path = paths.meta();

        let meta = CacheMetadata {
            hash: paths.hash().to_string(),
            duration,
            sha: sha.map(str::to_owned),
            dirty_hash: dirty_hash.map(str::to_owned),
        };

        let meta_json = serde_json::to_string(&meta)
            .map_err(|e| Error::MetadataWriteFailure(e, Backtrace::capture()))?;

        // Write to a temporary file then atomically rename, at a name nothing
        // could have prepared and created exclusively, so a link a restored
        // archive left behind is refused rather than followed.
        let temp_metadata_path = generate_temp_path(&metadata_path);

        let mut temp_metadata_file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temp_metadata_path.as_path())
            .map_err(|source| crate::fs::Error::IO {
                operation: "write_sidecars",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        std::io::Write::write_all(&mut temp_metadata_file, meta_json.as_bytes()).map_err(
            |source| crate::fs::Error::IO {
                operation: "write_sidecars",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            },
        )?;
        drop(temp_metadata_file);
        temp_metadata_path
            .rename(&metadata_path)
            .map_err(|source| crate::fs::Error::IO {
                operation: "write_sidecars",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        Ok(())
    }

    #[cfg(test)]
    #[tracing::instrument(skip_all)]
    pub fn put(
        &self,
        anchor: &AbsoluteSystemPath,
        hash: &str,
        files: &[AnchoredSystemPathBuf],
        duration: u64,
        sha: Option<&str>,
        dirty_hash: Option<&str>,
    ) -> Result<(), Error> {
        self.put_with_remap(
            anchor,
            hash,
            files,
            &ArchivePathRemap::none(),
            duration,
            sha,
            dirty_hash,
        )
    }

    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(skip_all)]
    pub(crate) fn put_with_remap(
        &self,
        anchor: &AbsoluteSystemPath,
        hash: &str,
        files: &[AnchoredSystemPathBuf],
        remap: &ArchivePathRemap,
        duration: u64,
        sha: Option<&str>,
        dirty_hash: Option<&str>,
    ) -> Result<(), Error> {
        let paths = EntryPaths::new(&self.cache_directory, hash);
        let cache_path = paths.archive();

        let mut cache_item = CacheWriter::create(&cache_path)?;
        let manifest = cache_item.add_files_with_remap(anchor, files, remap)?;

        // Finish the archive (performs atomic rename from temp to final path)
        cache_item.finish()?;

        self.write_sidecars(paths, &manifest, duration, sha, dirty_hash)?;

        Ok(())
    }

    /// Atomically installs an already-built compressed archive, avoiding a
    /// second read/compress pass when the same artifact has another
    /// destination (a remote write or a verified remote download).
    #[tracing::instrument(skip_all)]
    pub(crate) fn put_archive(
        &self,
        hash: &str,
        artifact: &crate::artifact_body::Artifact,
        duration: u64,
        sha: Option<&str>,
        dirty_hash: Option<&str>,
    ) -> Result<(), Error> {
        let paths = EntryPaths::new(&self.cache_directory, hash);
        let cache_path = paths.archive();

        // Write to a temporary sibling and atomically rename, matching the
        // publication semantics of CacheWriter::create.
        let temp_path = generate_temp_path(&cache_path);
        {
            let file = temp_path.create().map_err(|source| crate::fs::Error::IO {
                operation: "put_archive",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
            // Match the 1 MiB flush granularity of CacheWriter::create so the
            // copy does not turn into per-8-KiB write syscalls.
            let mut buffered = std::io::BufWriter::with_capacity(2usize.pow(20), file);
            artifact
                .body()
                .copy_to(&mut buffered)
                .map_err(|source| crate::fs::Error::IO {
                    operation: "put_archive",
                    source,
                    backtrace: std::backtrace::Backtrace::capture(),
                })?;
            // Flush explicitly; BufWriter's Drop would ignore the error.
            std::io::Write::flush(&mut buffered).map_err(|source| crate::fs::Error::IO {
                operation: "put_archive",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        }
        temp_path
            .rename(&cache_path)
            .map_err(|source| crate::fs::Error::IO {
                operation: "put_archive",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        self.write_sidecars(paths, artifact.manifest(), duration, sha, dirty_hash)?;

        Ok(())
    }

    #[cfg(test)]
    pub fn evict(&self, max_age: Option<Duration>, max_size: Option<u64>) -> (u64, u64) {
        evict_cache_dir(self.cache_directory.as_ref(), max_age, max_size)
    }
}

impl ArtifactStore for FSCache {
    fn name(&self) -> &'static str {
        "local"
    }

    fn availability(&self) -> StoreAvailability {
        StoreAvailability::ReadWrite
    }

    fn exists<'a>(
        &'a self,
        key: &'a str,
    ) -> StoreFuture<'a, Result<Option<CacheHitMetadata>, CacheError>> {
        Box::pin(std::future::ready(
            self.exists(key).map_err(CacheError::from),
        ))
    }

    fn get<'a>(
        &'a self,
        anchor: &'a AbsoluteSystemPath,
        key: &'a str,
        remap: &'a ArchivePathRemap,
    ) -> StoreFuture<'a, Result<Option<StoreGet>, CacheError>> {
        match self.lookup(anchor, key, MAX_IN_PLACE_MANIFEST_BYTES, remap) {
            Ok(LocalLookup::Miss) => Box::pin(std::future::ready(Ok(None))),
            Ok(LocalLookup::Unchanged(metadata, files)) => {
                Box::pin(std::future::ready(Ok(Some(StoreGet::Restored {
                    metadata,
                    files,
                    artifact: None,
                }))))
            }
            Ok(LocalLookup::Restore(previous_manifest)) => {
                let paths = EntryPaths::new(self.cache_directory.as_ref(), key);
                let file = match paths.archive().open() {
                    Ok(file) => file,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        self.log_fetch(analytics::CacheEvent::Miss, key, 0);
                        return Box::pin(std::future::ready(Ok(None)));
                    }
                    Err(err) => {
                        return Box::pin(std::future::ready(Err(CacheError::from(Error::IO {
                            operation: "open_cache_archive",
                            source: err,
                            backtrace: Backtrace::capture(),
                        }))));
                    }
                };
                let meta = match CacheMetadata::read(&paths.meta()) {
                    Ok(meta) => meta,
                    Err(err) => return Box::pin(std::future::ready(Err(err.into()))),
                };
                Box::pin(std::future::ready(Ok(Some(StoreGet::Archive {
                    metadata: CacheHitMetadata {
                        time_saved: meta.duration,
                        source: CacheSource::Local,
                        sha: meta.sha,
                        dirty_hash: meta.dirty_hash,
                    },
                    body: Arc::new(ArtifactBody::OnDisk(file)),
                    previous_manifest,
                }))))
            }
            Ok(LocalLookup::ManifestTooLarge) => {
                let fs = self.clone();
                let anchor = anchor.to_owned();
                let key = key.to_owned();
                let remap = remap.clone();
                Box::pin(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        fs.fetch_with_remap(&anchor, &key, &remap)
                    })
                    .await??;
                    Ok(result.map(|(metadata, files)| StoreGet::Restored {
                        metadata,
                        files,
                        artifact: None,
                    }))
                })
            }
            Err(err) => Box::pin(std::future::ready(Err(err.into()))),
        }
    }

    fn on_archive_restored(&self, key: &str, artifact: &Artifact, metadata: &CacheHitMetadata) {
        let paths = EntryPaths::new(self.cache_directory.as_ref(), key);
        let _ = artifact.manifest().write_atomic(&paths.manifest());
        self.log_fetch(analytics::CacheEvent::Hit, key, metadata.time_saved);
    }

    fn put<'a>(
        &'a self,
        key: &'a str,
        artifact: &'a Arc<Artifact>,
        duration: u64,
        sha: Option<&'a str>,
        dirty_hash: Option<&'a str>,
    ) -> StoreFuture<'a, Result<(), CacheError>> {
        let fs = self.clone();
        let key = key.to_owned();
        let artifact = Arc::clone(artifact);
        let sha = sha.map(str::to_owned);
        let dirty_hash = dirty_hash.map(str::to_owned);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                fs.put_archive(
                    &key,
                    &artifact,
                    duration,
                    sha.as_deref(),
                    dirty_hash.as_deref(),
                )
            })
            .await??;
            Ok(())
        })
    }

    fn put_files<'a>(
        &'a self,
        anchor: &'a AbsoluteSystemPath,
        key: &'a str,
        files: &'a [AnchoredSystemPathBuf],
        remap: &'a ArchivePathRemap,
        duration: u64,
        sha: Option<&'a str>,
        dirty_hash: Option<&'a str>,
    ) -> StoreFuture<'a, Result<(), CacheError>> {
        let fs = self.clone();
        let anchor = anchor.to_owned();
        let key = key.to_owned();
        let files = files.to_vec();
        let remap = remap.clone();
        let sha = sha.map(str::to_owned);
        let dirty_hash = dirty_hash.map(str::to_owned);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                fs.put_with_remap(
                    &anchor,
                    &key,
                    &files,
                    &remap,
                    duration,
                    sha.as_deref(),
                    dirty_hash.as_deref(),
                )
            })
            .await??;
            Ok(())
        })
    }
}

/// Evicts cache entries from the given directory based on age and/or
/// total size constraints.
///
/// Phase 1 (TTL): If `max_age` is `Some`, removes entries whose
/// `.tar.zst` archive mtime is older than the cutoff. Orphaned `.tmp`
/// files from crashed writes are cleaned up if older than 1 hour.
///
/// Phase 2 (LRU): If `max_size` is `Some` and the remaining cache
/// exceeds the limit, deletes the oldest entries first until the
/// total size is under the cap. Size includes sidecar files
/// (`-meta.json`, `-manifest.json`).
///
/// Returns the number of entries removed and bytes reclaimed.
/// Eviction is best-effort: individual file removal failures are
/// silently skipped.
pub(crate) fn evict_cache_dir(
    cache_directory: &AbsoluteSystemPath,
    max_age: Option<Duration>,
    max_size: Option<u64>,
) -> (u64, u64) {
    let now = std::time::SystemTime::now();

    let entries = match std::fs::read_dir(cache_directory.as_std_path()) {
        Ok(entries) => entries,
        Err(_) => return (0, 0),
    };

    let mut removed_count: u64 = 0;
    let mut reclaimed_bytes: u64 = 0;

    struct ArchiveEntry {
        hash: String,
        size: u64,
        mtime: std::time::SystemTime,
    }
    let mut remaining: Vec<ArchiveEntry> = Vec::new();

    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        if is_temp_file_name(&name_str) {
            // Only clean up orphaned .tmp files older than 1 hour to avoid
            // racing with in-progress writes from concurrent processes.
            if let Ok(meta) = entry.metadata() {
                let is_stale = meta
                    .modified()
                    .ok()
                    .and_then(|mtime| now.duration_since(mtime).ok())
                    .is_some_and(|age| age >= Duration::from_secs(3600));

                if is_stale {
                    reclaimed_bytes += meta.len();
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            continue;
        }

        let Some(entry_file) = parse_entry_file_name(&name_str) else {
            continue;
        };
        if entry_file.is_temp || entry_file.kind != EntryFileKind::Archive {
            continue;
        }

        let metadata = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };

        let mtime = match metadata.modified() {
            Ok(t) => t,
            Err(_) => continue,
        };

        let hash = entry_file.hash.to_owned();
        let paths = EntryPaths::new(cache_directory, &hash);
        let mut entry_size = metadata.len();

        // Include sidecar sizes for accurate budget tracking
        if let Ok(m) = std::fs::symlink_metadata(paths.meta().as_std_path()) {
            entry_size += m.len();
        }
        if let Ok(m) = std::fs::symlink_metadata(paths.manifest().as_std_path()) {
            entry_size += m.len();
        }

        // Phase 1: TTL eviction
        if let Some(max_age) = max_age {
            let cutoff = now.checked_sub(max_age).unwrap_or(std::time::UNIX_EPOCH);
            if mtime < cutoff {
                remove_cache_entry(paths, entry_size, &mut reclaimed_bytes);
                removed_count += 1;
                continue;
            }
        }

        remaining.push(ArchiveEntry {
            hash,
            size: entry_size,
            mtime,
        });
    }

    // Phase 2: LRU eviction by size
    if let Some(max_size) = max_size {
        let mut total_size: u64 = remaining.iter().map(|e| e.size).sum();

        if total_size > max_size {
            remaining.sort_by_key(|a| a.mtime);

            for entry in &remaining {
                if total_size <= max_size {
                    break;
                }
                remove_cache_entry(
                    EntryPaths::new(cache_directory, &entry.hash),
                    entry.size,
                    &mut reclaimed_bytes,
                );
                removed_count += 1;
                total_size = total_size.saturating_sub(entry.size);
            }
        }
    }

    if removed_count > 0 {
        info!(
            "cache eviction: removed {} entries, reclaimed {} bytes",
            removed_count, reclaimed_bytes
        );
    } else {
        debug!("cache eviction: no entries removed");
    }

    (removed_count, reclaimed_bytes)
}

fn remove_cache_entry(paths: EntryPaths<'_>, entry_size: u64, reclaimed_bytes: &mut u64) {
    let _ = std::fs::remove_file(paths.archive().as_std_path());
    let _ = std::fs::remove_file(paths.meta().as_std_path());
    let _ = std::fs::remove_file(paths.manifest().as_std_path());

    *reclaimed_bytes += entry_size;
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use anyhow::Result;
    use futures::future::try_join_all;
    use tempfile::tempdir;
    use turbopath::AnchoredSystemPath;
    use turborepo_analytics::start_analytics;
    use turborepo_api_client::{APIAuth, APIClient};
    use turborepo_secret::Credential;
    use turborepo_vercel_api_mock::start_test_server;

    use super::*;
    use crate::test_cases::{TestCase, get_test_cases, validate_analytics};

    #[tokio::test]
    async fn test_fs_cache() -> Result<()> {
        let port = turborepo_vercel_api_mock::request_open_port().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(start_test_server(port, Some(ready_tx)));

        // Wait for server to be ready
        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .map_err(|_| anyhow::anyhow!("Test server failed to start"))??;

        let test_cases = get_test_cases();

        try_join_all(
            test_cases
                .iter()
                .map(|test_case| round_trip_test(test_case, port)),
        )
        .await?;

        validate_analytics(&test_cases, analytics::CacheSource::Local, port).await?;
        Ok(())
    }

    async fn round_trip_test(test_case: &TestCase, port: u16) -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        test_case.initialize(repo_root_path)?;

        let api_client = APIClient::new(
            format!("http://localhost:{port}"),
            Some(Duration::from_secs(200)),
            None,
            "2.0.0",
            true,
        )?;
        let api_auth = APIAuth {
            team_id: Some("my-team".to_string()),
            token: Credential::from("my-token".to_string()),
            team_slug: None,
        };
        let (analytics_sender, analytics_handle) =
            start_analytics(api_auth.clone(), api_client.clone());

        let cache = FSCache::new(
            Utf8Path::new(""),
            repo_root_path,
            Some(analytics_sender.clone()),
        )?;

        let expected_miss = cache.fetch(repo_root_path, test_case.hash)?;
        assert!(expected_miss.is_none());

        let files: Vec<_> = test_case
            .files
            .iter()
            .map(|f| f.path().to_owned())
            .collect();
        cache.put(
            repo_root_path,
            test_case.hash,
            &files,
            test_case.duration,
            None,
            None,
        )?;

        let (status, files) = cache.fetch(repo_root_path, test_case.hash)?.unwrap();

        assert_eq!(
            status,
            CacheHitMetadata {
                time_saved: test_case.duration,
                source: CacheSource::Local,
                sha: None,
                dirty_hash: None,
            }
        );

        assert_eq!(files.len(), test_case.files.len());
        for (expected, actual) in test_case.files.iter().zip(files.iter()) {
            let actual: &AnchoredSystemPath = actual;
            assert_eq!(expected.path(), actual);
            let actual_file = repo_root_path.resolve(actual);
            if let Some(contents) = expected.contents() {
                assert_eq!(contents, actual_file.read_to_string()?);
            } else {
                assert!(actual_file.exists());
            }
        }

        analytics_handle.close_with_timeout().await;
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn put_allows_file_through_internal_symlinked_parent() -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let app_dir = repo_root_path
            .join_component("packages")
            .join_component("app");
        app_dir.create_dir_all()?;

        let actual_dist = app_dir.join_component("actual-dist");
        actual_dist.create_dir_all()?;
        actual_dist
            .join_component("file.txt")
            .create_with_contents("hello")?;
        app_dir
            .join_component("dist")
            .symlink_to_dir("actual-dist")?;
        let log_dir = app_dir.join_component(".turbo");
        log_dir.create_dir_all()?;
        log_dir
            .join_component("turbo-build.log")
            .create_with_contents("log")?;

        let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        let files = vec![
            AnchoredSystemPathBuf::try_from("packages/app/.turbo/turbo-build.log")?,
            AnchoredSystemPathBuf::try_from("packages/app/dist")?,
            AnchoredSystemPathBuf::try_from("packages/app/dist/file.txt")?,
        ];

        cache.put(repo_root_path, "symlinked-parent", &files, 50, None, None)?;
        let result = cache.fetch(repo_root_path, "symlinked-parent")?;

        assert!(result.is_some());

        Ok(())
    }

    /// Test that multiple concurrent writes to the same hash don't corrupt the
    /// cache. This tests the atomic write pattern
    /// (write-to-temp-then-rename).
    #[tokio::test]
    async fn test_concurrent_writes_same_hash() -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;

        // Create test files
        let test_file = repo_root_path.join_component("test.txt");
        test_file.create_with_contents("test content")?;

        let files = vec![AnchoredSystemPathBuf::try_from("test.txt")?];
        let hash = "concurrent_write_test";
        let duration = 100;

        // Create multiple caches pointing to the same directory
        let cache1 = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        let cache2 = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        let cache3 = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;

        // Perform concurrent writes
        let handle1 = {
            let files = files.clone();
            let repo_root = repo_root_path.to_owned();
            tokio::spawn(async move { cache1.put(&repo_root, hash, &files, duration, None, None) })
        };
        let handle2 = {
            let files = files.clone();
            let repo_root = repo_root_path.to_owned();
            tokio::spawn(async move { cache2.put(&repo_root, hash, &files, duration, None, None) })
        };
        let handle3 = {
            let files = files.clone();
            let repo_root = repo_root_path.to_owned();
            tokio::spawn(async move { cache3.put(&repo_root, hash, &files, duration, None, None) })
        };

        // All writes should succeed (or at least not corrupt the cache)
        let _ = handle1.await?;
        let _ = handle2.await?;
        let _ = handle3.await?;

        // The cache should be readable
        let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        let result = cache.fetch(repo_root_path, hash)?;
        assert!(
            result.is_some(),
            "Cache should be readable after concurrent writes"
        );

        Ok(())
    }

    /// Test that reads during writes don't fail.
    /// A read should either return the old content, new content, or a miss -
    /// never corrupted data.
    #[tokio::test]
    async fn test_read_during_write() -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;

        // Create test files
        let test_file = repo_root_path.join_component("test.txt");
        test_file.create_with_contents("original content")?;

        let files = vec![AnchoredSystemPathBuf::try_from("test.txt")?];
        let hash = "read_during_write_test";
        let duration = 100;

        // First write to establish the cache
        let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        cache.put(repo_root_path, hash, &files, duration, None, None)?;

        // Update the source file
        test_file.create_with_contents("updated content")?;

        // Perform concurrent read and write
        let cache_write = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        let cache_read = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;

        let write_handle = {
            let files = files.clone();
            let repo_root = repo_root_path.to_owned();
            tokio::spawn(async move {
                cache_write.put(&repo_root, hash, &files, duration + 1, None, None)
            })
        };

        // Perform multiple reads while write is happening
        for _ in 0..10 {
            let result = cache_read.fetch(repo_root_path, hash);
            // Should either succeed with valid data or fail cleanly - no corruption
            if let Ok(Some((metadata, _))) = result {
                // Duration should be either old or new value
                assert!(
                    metadata.time_saved == duration || metadata.time_saved == duration + 1,
                    "Unexpected duration: {}",
                    metadata.time_saved
                );
            }
        }

        write_handle.await??;

        Ok(())
    }

    /// Test that multiple concurrent reads don't interfere with each other.
    #[tokio::test]
    async fn test_concurrent_reads() -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;

        // Create test files
        let test_file = repo_root_path.join_component("test.txt");
        test_file.create_with_contents("test content")?;

        let files = vec![AnchoredSystemPathBuf::try_from("test.txt")?];
        let hash = "concurrent_read_test";
        let duration = 100;

        // Write to cache first
        let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        cache.put(repo_root_path, hash, &files, duration, None, None)?;

        // Perform concurrent reads
        let mut handles = Vec::new();
        for _ in 0..10 {
            let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
            let repo_root = repo_root_path.to_owned();
            handles.push(tokio::spawn(async move { cache.fetch(&repo_root, hash) }));
        }

        // All reads should succeed
        for handle in handles {
            let result = handle.await??;
            assert!(result.is_some(), "Concurrent read should succeed");
            let (metadata, _) = result.unwrap();
            assert_eq!(metadata.time_saved, duration);
        }

        Ok(())
    }

    /// Test that temp files are cleaned up after concurrent writes.
    #[tokio::test]
    async fn test_concurrent_writes_cleanup_temp_files() -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;

        // Create test files
        let test_file = repo_root_path.join_component("test.txt");
        test_file.create_with_contents("test content")?;

        let files = vec![AnchoredSystemPathBuf::try_from("test.txt")?];
        let hash = "temp_cleanup_test";
        let duration = 100;

        // Perform concurrent writes
        let cache1 = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        let cache2 = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        let cache3 = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;

        let handle1 = {
            let files = files.clone();
            let repo_root = repo_root_path.to_owned();
            tokio::spawn(async move { cache1.put(&repo_root, hash, &files, duration, None, None) })
        };
        let handle2 = {
            let files = files.clone();
            let repo_root = repo_root_path.to_owned();
            tokio::spawn(async move { cache2.put(&repo_root, hash, &files, duration, None, None) })
        };
        let handle3 = {
            let files = files.clone();
            let repo_root = repo_root_path.to_owned();
            tokio::spawn(async move { cache3.put(&repo_root, hash, &files, duration, None, None) })
        };

        // Wait for all writes to complete
        let _ = handle1.await?;
        let _ = handle2.await?;
        let _ = handle3.await?;

        // Verify no orphaned temp files remain in cache directory
        let cache_dir = repo_root_path.join_component("cache");
        let temp_files: Vec<_> = std::fs::read_dir(cache_dir.as_std_path())?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            temp_files.is_empty(),
            "Orphaned temp files found after concurrent writes: {:?}",
            temp_files
        );

        // Verify exactly one archive file exists for the hash
        let archive_files: Vec<_> = std::fs::read_dir(cache_dir.as_std_path())?
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                name.contains(hash) && name.ends_with(".tar.zst")
            })
            .collect();
        assert_eq!(
            archive_files.len(),
            1,
            "Expected exactly one archive file, found: {:?}",
            archive_files
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_fs_cache_writes_scm_metadata() -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;

        let test_file = repo_root_path.join_component("test.txt");
        test_file.create_with_contents("content")?;

        let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        let files = vec![AnchoredSystemPathBuf::try_from("test.txt")?];
        cache.put(
            repo_root_path,
            "scm-test-hash",
            &files,
            42,
            Some("abc123def456"),
            Some("fedcba654321"),
        )?;

        let meta_path = repo_root_path
            .join_component("cache")
            .join_component("scm-test-hash-meta.json");
        let meta_json: serde_json::Value = serde_json::from_str(&meta_path.read_to_string()?)?;
        assert_eq!(meta_json["sha"], "abc123def456");
        assert_eq!(meta_json["dirty_hash"], "fedcba654321");
        assert_eq!(meta_json["duration"], 42);
        assert_eq!(meta_json["hash"], "scm-test-hash");

        Ok(())
    }

    #[tokio::test]
    async fn test_fs_cache_writes_null_scm_fields_when_none() -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;

        let test_file = repo_root_path.join_component("test.txt");
        test_file.create_with_contents("content")?;

        let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        let files = vec![AnchoredSystemPathBuf::try_from("test.txt")?];
        cache.put(repo_root_path, "no-scm-hash", &files, 10, None, None)?;

        let meta_path = repo_root_path
            .join_component("cache")
            .join_component("no-scm-hash-meta.json");
        let meta_json: serde_json::Value = serde_json::from_str(&meta_path.read_to_string()?)?;
        assert_eq!(meta_json["sha"], serde_json::Value::Null);
        assert_eq!(meta_json["dirty_hash"], serde_json::Value::Null);

        Ok(())
    }

    /// A local archive that cannot be read is the local store's failure, and it
    /// keeps the message it had before the store named its own errors.
    #[tokio::test]
    async fn test_corrupt_local_archive_reports_an_archive_failure() -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        repo_root_path
            .join_component("cache")
            .join_component("corrupt.tar.zst")
            .create_with_contents("not a zstd archive")?;

        let error = cache.fetch(repo_root_path, "corrupt").unwrap_err();
        assert!(matches!(error, Error::Archive(_)));
        assert!(
            error.to_string().starts_with("IO error: "),
            "an unreadable local archive keeps the archive reader's message: {error}"
        );

        Ok(())
    }

    #[test]
    fn test_cache_metadata_deserializes_without_scm_fields() {
        let old_json = r#"{"hash":"abc123","duration":100}"#;
        let meta: CacheMetadata = serde_json::from_str(old_json).unwrap();
        assert_eq!(meta.hash, "abc123");
        assert_eq!(meta.duration, 100);
        assert!(meta.sha.is_none());
        assert!(meta.dirty_hash.is_none());
    }

    #[test]
    fn test_cache_metadata_round_trips_with_scm_fields() {
        let meta = CacheMetadata {
            hash: "abc".to_string(),
            duration: 99,
            sha: Some("deadbeef".to_string()),
            dirty_hash: Some("cafebabe".to_string()),
        };
        let json = serde_json::to_string(&meta).unwrap();
        let deserialized: CacheMetadata = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.sha, Some("deadbeef".to_string()));
        assert_eq!(deserialized.dirty_hash, Some("cafebabe".to_string()));
        assert_eq!(deserialized.hash, "abc");
        assert_eq!(deserialized.duration, 99);
    }

    #[test]
    fn test_evict_removes_stale_entries() {
        let repo_root = tempdir().unwrap();
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path()).unwrap();
        let cache_dir = repo_root_path.join_component("cache");
        cache_dir.create_dir_all().unwrap();

        // Create "stale" entries: we backdate their mtime to 10 days ago
        let stale_hash = "stale_abc123";
        let stale_tar = cache_dir.join_component(&format!("{stale_hash}.tar.zst"));
        let stale_meta = cache_dir.join_component(&format!("{stale_hash}-meta.json"));
        let stale_manifest = cache_dir.join_component(&format!("{stale_hash}-manifest.json"));

        stale_tar
            .create_with_contents("stale archive data")
            .unwrap();
        stale_meta
            .create_with_contents(r#"{"hash":"stale_abc123","duration":100}"#)
            .unwrap();
        stale_manifest
            .create_with_contents(r#"{"files":{},"order":[]}"#)
            .unwrap();

        // Backdate mtime to 10 days ago
        let ten_days_ago = filetime::FileTime::from_system_time(
            std::time::SystemTime::now() - Duration::from_secs(86400 * 10),
        );
        filetime::set_file_mtime(stale_tar.as_std_path(), ten_days_ago).unwrap();
        filetime::set_file_mtime(stale_meta.as_std_path(), ten_days_ago).unwrap();
        filetime::set_file_mtime(stale_manifest.as_std_path(), ten_days_ago).unwrap();

        // Create "fresh" entry
        let fresh_hash = "fresh_def456";
        let fresh_tar = cache_dir.join_component(&format!("{fresh_hash}.tar.zst"));
        let fresh_meta = cache_dir.join_component(&format!("{fresh_hash}-meta.json"));
        fresh_tar
            .create_with_contents("fresh archive data")
            .unwrap();
        fresh_meta
            .create_with_contents(r#"{"hash":"fresh_def456","duration":50}"#)
            .unwrap();

        // Create an orphaned temp file and backdate it past the 1-hour threshold
        let tmp_file = cache_dir.join_component(".some_hash.tar.zst.12345.0.tmp");
        tmp_file.create_with_contents("orphaned temp").unwrap();
        let two_hours_ago = filetime::FileTime::from_system_time(
            std::time::SystemTime::now() - Duration::from_secs(7200),
        );
        filetime::set_file_mtime(tmp_file.as_std_path(), two_hours_ago).unwrap();

        let cache = FSCache::new(camino::Utf8Path::new("cache"), repo_root_path, None).unwrap();

        // Evict entries older than 7 days
        let (removed, reclaimed) = cache.evict(Some(Duration::from_secs(86400 * 7)), None);

        assert_eq!(removed, 1, "should remove exactly one stale entry");
        assert!(reclaimed > 0, "should reclaim some bytes");

        // Stale files should be gone
        assert!(!stale_tar.exists(), "stale archive should be removed");
        assert!(!stale_meta.exists(), "stale meta should be removed");
        assert!(!stale_manifest.exists(), "stale manifest should be removed");

        // Fresh files should remain
        assert!(fresh_tar.exists(), "fresh archive should remain");
        assert!(fresh_meta.exists(), "fresh meta should remain");

        // Temp file should be cleaned up
        assert!(!tmp_file.exists(), "orphaned temp file should be removed");
    }

    #[test]
    fn test_evict_keeps_everything_when_all_fresh() {
        let repo_root = tempdir().unwrap();
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path()).unwrap();
        let cache_dir = repo_root_path.join_component("cache");
        cache_dir.create_dir_all().unwrap();

        let hash = "all_fresh";
        let tar = cache_dir.join_component(&format!("{hash}.tar.zst"));
        let meta = cache_dir.join_component(&format!("{hash}-meta.json"));
        tar.create_with_contents("data").unwrap();
        meta.create_with_contents(r#"{"hash":"all_fresh","duration":10}"#)
            .unwrap();

        let cache = FSCache::new(camino::Utf8Path::new("cache"), repo_root_path, None).unwrap();

        let (removed, _) = cache.evict(Some(Duration::from_secs(86400 * 7)), None);
        assert_eq!(removed, 0);
        assert!(tar.exists());
        assert!(meta.exists());
    }

    #[test]
    fn test_evict_empty_cache() {
        let repo_root = tempdir().unwrap();
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path()).unwrap();

        let cache = FSCache::new(camino::Utf8Path::new("cache"), repo_root_path, None).unwrap();

        let (removed, reclaimed) = cache.evict(Some(Duration::from_secs(86400)), None);
        assert_eq!(removed, 0);
        assert_eq!(reclaimed, 0);
    }

    #[test]
    fn test_evict_by_size_removes_oldest_first() {
        let repo_root = tempdir().unwrap();
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path()).unwrap();
        let cache_dir = repo_root_path.join_component("cache");
        cache_dir.create_dir_all().unwrap();

        // Create 3 entries with known sizes and different mtimes.
        // Each archive is ~1000 bytes of content.
        let data = "x".repeat(1000);

        let old_hash = "oldest_entry";
        let old_tar = cache_dir.join_component(&format!("{old_hash}.tar.zst"));
        old_tar.create_with_contents(&data).unwrap();
        cache_dir
            .join_component(&format!("{old_hash}-meta.json"))
            .create_with_contents(r#"{"hash":"oldest_entry","duration":1}"#)
            .unwrap();

        let mid_hash = "middle_entry";
        let mid_tar = cache_dir.join_component(&format!("{mid_hash}.tar.zst"));
        mid_tar.create_with_contents(&data).unwrap();
        cache_dir
            .join_component(&format!("{mid_hash}-meta.json"))
            .create_with_contents(r#"{"hash":"middle_entry","duration":2}"#)
            .unwrap();

        let new_hash = "newest_entry";
        let new_tar = cache_dir.join_component(&format!("{new_hash}.tar.zst"));
        new_tar.create_with_contents(&data).unwrap();
        cache_dir
            .join_component(&format!("{new_hash}-meta.json"))
            .create_with_contents(r#"{"hash":"newest_entry","duration":3}"#)
            .unwrap();

        // Backdate mtimes to create a clear ordering
        let one_day = std::time::Duration::from_secs(86400);
        let now = std::time::SystemTime::now();
        filetime::set_file_mtime(
            old_tar.as_std_path(),
            filetime::FileTime::from_system_time(now - one_day * 3),
        )
        .unwrap();
        filetime::set_file_mtime(
            mid_tar.as_std_path(),
            filetime::FileTime::from_system_time(now - one_day * 2),
        )
        .unwrap();
        filetime::set_file_mtime(
            new_tar.as_std_path(),
            filetime::FileTime::from_system_time(now - one_day),
        )
        .unwrap();

        let cache = FSCache::new(camino::Utf8Path::new("cache"), repo_root_path, None).unwrap();

        // Set max size to ~1500 bytes — enough for 1 entry but not 2.
        // Total is ~3000 bytes, so we need to evict the 2 oldest.
        let (removed, _) = cache.evict(None, Some(1500));

        assert_eq!(removed, 2, "should evict the 2 oldest entries");
        assert!(!old_tar.exists(), "oldest should be removed");
        assert!(!mid_tar.exists(), "middle should be removed");
        assert!(new_tar.exists(), "newest should survive");
    }

    #[test]
    fn test_evict_size_noop_when_under_limit() {
        let repo_root = tempdir().unwrap();
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path()).unwrap();
        let cache_dir = repo_root_path.join_component("cache");
        cache_dir.create_dir_all().unwrap();

        let hash = "small_entry";
        let tar = cache_dir.join_component(&format!("{hash}.tar.zst"));
        tar.create_with_contents("tiny").unwrap();

        let cache = FSCache::new(camino::Utf8Path::new("cache"), repo_root_path, None).unwrap();

        // 10GB limit — way more than our tiny entry
        let (removed, _) = cache.evict(None, Some(10 * 1024 * 1024 * 1024));
        assert_eq!(removed, 0);
        assert!(tar.exists());
    }

    #[test]
    fn put_archive_restores_files_changed_before_install() -> Result<()> {
        for change in ["modify", "delete"] {
            let repo_root = tempdir()?;
            let anchor = AbsoluteSystemPath::from_std_path(repo_root.path())?;
            let output = anchor.join_component("output.txt");
            output.create_with_contents("archived")?;
            let files = vec![AnchoredSystemPathBuf::try_from("output.txt")?];
            let artifact = crate::artifact_body::Artifact::from_files(anchor, &files)?;
            match change {
                "modify" => output.create_with_contents("changed after archiving")?,
                _ => output.remove_file()?,
            }
            let cache = FSCache::new(Utf8Path::new("cache"), anchor, None)?;
            cache.put_archive("before-install", &artifact, 50, None, None)?;

            cache
                .fetch(anchor, "before-install")?
                .expect("cache should hit");
            assert_eq!(output.read_to_string()?, "archived", "{change}");
        }
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn put_archive_restores_symlinks_changed_before_install() -> Result<()> {
        for change in ["retarget", "delete"] {
            let repo_root = tempdir()?;
            let anchor = AbsoluteSystemPath::from_std_path(repo_root.path())?;
            let files = symlinked_outputs(anchor)?;
            let artifact = crate::artifact_body::Artifact::from_files(anchor, &files)?;
            let link = anchor.join_components(&["dist", "link"]);
            link.remove_file()?;
            if change == "retarget" {
                link.symlink_to_file("b.txt")?;
            }
            let cache = FSCache::new(Utf8Path::new("cache"), anchor, None)?;
            cache.put_archive("before-install", &artifact, 50, None, None)?;

            cache
                .fetch(anchor, "before-install")?
                .expect("cache should hit");
            assert_eq!(link.read_link()?.as_str(), "a.txt", "{change}");
        }
        Ok(())
    }

    #[test]
    fn put_archive_after_restore_restores_changed_files() -> Result<()> {
        for change in ["modify", "delete"] {
            let source = tempdir()?;
            let source_anchor = AbsoluteSystemPath::from_std_path(source.path())?;
            source_anchor
                .join_component("output.txt")
                .create_with_contents("archived")?;
            let files = vec![AnchoredSystemPathBuf::try_from("output.txt")?];
            let built = crate::artifact_body::Artifact::from_files(source_anchor, &files)?;

            let workspace = tempdir()?;
            let anchor = AbsoluteSystemPath::from_std_path(workspace.path())?;
            let (_restored, artifact) = built.body().restore(anchor)?;
            let output = anchor.join_component("output.txt");
            match change {
                "modify" => output.create_with_contents("changed after restore")?,
                _ => output.remove_file()?,
            }
            let cache = FSCache::new(Utf8Path::new("cache"), anchor, None)?;
            cache.put_archive("after-restore", &artifact, 50, None, None)?;

            cache
                .fetch(anchor, "after-restore")?
                .expect("cache should hit");
            assert_eq!(output.read_to_string()?, "archived", "{change}");
        }
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn put_archive_after_restore_restores_changed_symlinks() -> Result<()> {
        for change in ["retarget", "delete"] {
            let source = tempdir()?;
            let source_anchor = AbsoluteSystemPath::from_std_path(source.path())?;
            let files = symlinked_outputs(source_anchor)?;
            let built = crate::artifact_body::Artifact::from_files(source_anchor, &files)?;

            let workspace = tempdir()?;
            let anchor = AbsoluteSystemPath::from_std_path(workspace.path())?;
            let (_restored, artifact) = built.body().restore(anchor)?;
            let link = anchor.join_components(&["dist", "link"]);
            link.remove_file()?;
            if change == "retarget" {
                link.symlink_to_file("b.txt")?;
            }
            let cache = FSCache::new(Utf8Path::new("cache"), anchor, None)?;
            cache.put_archive("after-restore", &artifact, 50, None, None)?;

            cache
                .fetch(anchor, "after-restore")?
                .expect("cache should hit");
            assert_eq!(link.read_link()?.as_str(), "a.txt", "{change}");
        }
        Ok(())
    }

    /// Lays out `dist/` with files, an empty directory, and symlinks, and
    /// returns the paths a task caching `dist/**` would save. Restoring them
    /// into an empty `dist/` writes `link` as soon as it is read, and defers
    /// `dangling` and `early` (whose target comes later in the archive) until
    /// every other entry is restored.
    #[cfg(unix)]
    fn symlinked_outputs(repo_root: &AbsoluteSystemPath) -> Result<Vec<AnchoredSystemPathBuf>> {
        let dist = repo_root.join_component("dist");
        dist.join_component("empty").create_dir_all()?;
        dist.join_component("a.txt").create_with_contents("a")?;
        dist.join_component("b.txt").create_with_contents("b")?;
        dist.join_component("late.txt")
            .create_with_contents("late")?;
        dist.join_component("link").symlink_to_file("a.txt")?;
        dist.join_component("dangling").symlink_to_file("missing")?;
        dist.join_component("early").symlink_to_file("late.txt")?;
        [
            "dist",
            "dist/a.txt",
            "dist/b.txt",
            "dist/dangling",
            "dist/early",
            "dist/empty",
            "dist/late.txt",
            "dist/link",
        ]
        .into_iter()
        .map(|path| Ok(AnchoredSystemPathBuf::try_from(path)?))
        .collect()
    }

    /// A cache hit must leave every cached symlink in place: the manifest
    /// fast path may only skip the restore when symlinks match too. Both ways
    /// an archive is installed locally (saving outputs, and installing a
    /// remote hit) write the manifest the fast path trusts.
    #[test]
    #[cfg(unix)]
    fn fetch_restores_symlinks_changed_since_put() -> Result<()> {
        for (installer, change) in ["put", "put_archive"].into_iter().flat_map(|installer| {
            ["delete", "delete dangling", "retarget"].map(|change| (installer, change))
        }) {
            let repo_root = tempdir()?;
            let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;
            let files = symlinked_outputs(repo_root_path)?;
            let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
            if installer == "put" {
                cache.put(repo_root_path, "symlinks", &files, 50, None, None)?;
            } else {
                let artifact = crate::artifact_body::Artifact::from_files(repo_root_path, &files)?;
                cache.put_archive("symlinks", &artifact, 50, None, None)?;
            }

            let dist = repo_root_path.join_component("dist");
            match change {
                "delete" => dist.join_component("link").remove_file()?,
                "delete dangling" => dist.join_component("dangling").remove_file()?,
                _ => {
                    dist.join_component("link").remove_file()?;
                    dist.join_component("link").symlink_to_file("b.txt")?;
                }
            }

            let (_, restored) = cache
                .fetch(repo_root_path, "symlinks")?
                .expect("cache should hit");
            assert_eq!(
                dist.join_component("link").read_link()?.as_str(),
                "a.txt",
                "{installer}, {change}: symlink should be restored"
            );
            assert_eq!(
                dist.join_component("dangling").read_link()?.as_str(),
                "missing",
                "{installer}, {change}: dangling symlink should be restored"
            );
            assert!(restored.contains(&AnchoredSystemPathBuf::try_from("dist/link")?));
        }
        Ok(())
    }

    /// The manifest written after a restore records the same entries as the
    /// one written at save time, including directories and symlinks.
    #[test]
    #[cfg(unix)]
    fn restore_manifest_records_directories_and_symlinks() -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let files = symlinked_outputs(repo_root_path)?;
        let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        cache.put(repo_root_path, "restored", &files, 50, None, None)?;

        let dist = repo_root_path.join_component("dist");
        dist.remove_dir_all()?;
        let archive = cache.cache_directory().join_component("restored.tar.zst");
        let (restored, manifest) = CacheReader::open(&archive)?.restore(repo_root_path, None)?;
        let no_remap = ArchivePathRemap::none();
        assert_eq!(
            manifest.validate_all(repo_root_path, &no_remap),
            Some(restored),
            "the fast path should report what the restore did"
        );

        dist.join_component("empty").remove_dir()?;
        assert!(
            manifest.validate_all(repo_root_path, &no_remap).is_none(),
            "a deleted directory must invalidate the manifest"
        );
        dist.join_component("empty").create_dir_all()?;
        assert!(manifest.validate_all(repo_root_path, &no_remap).is_some());

        // `link` is restored as soon as it is read; `dangling` and `early`
        // only once every other entry is restored.
        for link in ["link", "dangling", "early"] {
            let link = dist.join_component(link);
            let target = link.read_link()?;
            link.remove_file()?;
            assert!(
                manifest.validate_all(repo_root_path, &no_remap).is_none(),
                "deleting {link} must invalidate the manifest"
            );
            link.symlink_to_file("b.txt")?;
            assert!(
                manifest.validate_all(repo_root_path, &no_remap).is_none(),
                "retargeting {link} must invalidate the manifest"
            );
            link.remove_file()?;
            link.symlink_to_file(target.as_str())?;
            assert!(manifest.validate_all(repo_root_path, &no_remap).is_some());
        }

        // A restore that skips unchanged files still records them.
        dist.join_component("link").remove_file()?;
        let (restored, manifest) =
            CacheReader::open(&archive)?.restore(repo_root_path, Some(&manifest))?;
        assert_eq!(
            manifest.validate_all(repo_root_path, &no_remap),
            Some(restored)
        );
        Ok(())
    }

    /// Manifests written before symlinks were recorded cannot vouch for
    /// them, so they must not short-circuit a restore, but their regular
    /// files still spare unchanged outputs from being rewritten.
    #[test]
    #[cfg(unix)]
    fn fetch_ignores_manifest_without_version() -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let files = symlinked_outputs(repo_root_path)?;
        let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        cache.put(repo_root_path, "legacy", &files, 50, None, None)?;

        // Rewrite the manifest the way an older turbo wrote it: no version
        // and no symlink entries.
        let manifest_path = cache
            .cache_directory()
            .join_component("legacy-manifest.json");
        let mut manifest: serde_json::Value =
            serde_json::from_str(&manifest_path.read_to_string()?)?;
        let manifest = manifest.as_object_mut().unwrap();
        manifest.remove("version");
        let links = manifest.remove("link_targets").unwrap_or_default();
        let links = links.as_object().cloned().unwrap_or_default();
        let entries = manifest["files"].as_object_mut().unwrap();
        entries.retain(|path, _| !links.contains_key(path));
        let kept = entries
            .keys()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        manifest["order"]
            .as_array_mut()
            .unwrap()
            .retain(|path| kept.contains(path.as_str().unwrap()));
        manifest_path.create_with_contents(serde_json::to_string(&manifest)?)?;

        let dist = repo_root_path.join_component("dist");
        let unchanged = dist.join_component("a.txt");
        let unchanged_mtime = unchanged.symlink_metadata()?.modified()?;
        std::thread::sleep(Duration::from_millis(50));
        let link = dist.join_component("link");
        link.remove_file()?;
        cache
            .fetch(repo_root_path, "legacy")?
            .expect("cache should hit");
        assert_eq!(link.read_link()?.as_str(), "a.txt");
        assert_eq!(
            unchanged.symlink_metadata()?.modified()?,
            unchanged_mtime,
            "unchanged file should not be rewritten"
        );
        Ok(())
    }

    /// When the manifest fast path fails because one file changed, the slow
    /// path should still skip writing files that haven't changed. This
    /// prevents unnecessary filesystem notifications (inotify/fsevents) for
    /// unchanged outputs. See https://github.com/vercel/turborepo/issues/10875
    #[tokio::test]
    async fn test_slow_path_skips_unchanged_files() -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;

        let stable_file = repo_root_path.join_component("stable.txt");
        stable_file.create_with_contents("unchanged content")?;

        let changing_file = repo_root_path.join_component("changing.txt");
        changing_file.create_with_contents("original")?;

        let files = vec![
            AnchoredSystemPathBuf::try_from("stable.txt")?,
            AnchoredSystemPathBuf::try_from("changing.txt")?,
        ];
        let hash = "partial_change_test";

        let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        cache.put(repo_root_path, hash, &files, 50, None, None)?;

        let stable_mtime_before = stable_file.symlink_metadata()?.modified()?;

        // Ensure a measurable mtime gap so the overwrite (if any) is detectable.
        std::thread::sleep(Duration::from_millis(50));

        // Modify the changing file so the manifest fast-path fails.
        changing_file.create_with_contents("modified")?;

        // Fetch should hit the slow path (manifest validation fails because
        // changing.txt has a different mtime) but pass the manifest through
        // so stable.txt is skipped.
        let result = cache.fetch(repo_root_path, hash)?;
        assert!(result.is_some(), "Cache should still hit");

        // stable.txt should NOT have been rewritten — its mtime must be
        // identical to what it was before the fetch.
        let stable_mtime_after = stable_file.symlink_metadata()?.modified()?;
        assert_eq!(
            stable_mtime_before, stable_mtime_after,
            "Unchanged file should not be rewritten during slow-path restore"
        );

        // changing.txt should be restored to its original cached content.
        assert_eq!(changing_file.read_to_string()?, "original");

        Ok(())
    }

    #[test]
    fn lookup_reports_each_outcome() -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let output = repo_root_path.join_component("output.txt");
        output.create_with_contents("cached")?;
        let files = vec![AnchoredSystemPathBuf::try_from("output.txt")?];
        let hash = "lookup_outcomes";

        let no_remap = ArchivePathRemap::none();
        let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        assert!(matches!(
            cache.lookup(repo_root_path, hash, u64::MAX, &no_remap)?,
            LocalLookup::Miss
        ));

        cache.put(repo_root_path, hash, &files, 50, None, None)?;
        match cache.lookup(repo_root_path, hash, u64::MAX, &no_remap)? {
            LocalLookup::Unchanged(metadata, restored) => {
                assert_eq!(metadata.time_saved, 50);
                assert_eq!(restored, files);
            }
            _ => panic!("unchanged outputs should not need a restore"),
        }
        assert!(matches!(
            cache.lookup(repo_root_path, hash, 1, &no_remap)?,
            LocalLookup::ManifestTooLarge
        ));

        // A changed output (different size) needs a restore, which keeps the
        // manifest so unchanged files can still be skipped.
        output.create_with_contents("changed")?;
        let LocalLookup::Restore(Some(previous_manifest)) =
            cache.lookup(repo_root_path, hash, u64::MAX, &no_remap)?
        else {
            panic!("a changed output should need a restore with the manifest");
        };
        let (metadata, restored) = cache
            .restore(repo_root_path, hash, Some(previous_manifest), &no_remap)?
            .expect("the archive exists");
        assert_eq!(metadata.time_saved, 50);
        assert_eq!(restored, files);
        assert_eq!(output.read_to_string()?, "cached");

        Ok(())
    }

    /// The manifest of a restore must be on disk when `fetch` returns: turbo
    /// can exit right after the last restore, and a manifest written later is
    /// lost, so every following hit would restore every file again.
    #[test]
    fn fetch_writes_restore_manifest_before_returning() -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let dist = repo_root_path.join_component("dist");
        dist.create_dir_all()?;
        let mut files = vec![AnchoredSystemPathBuf::try_from("dist")?];
        for i in 0..2000 {
            let name = format!("f{i}.js");
            dist.join_component(&name)
                .create_with_contents(format!("export const v = {i};\n"))?;
            files.push(AnchoredSystemPathBuf::try_from(format!("dist/{name}"))?);
        }
        let hash = "manifest_written_before_return";

        let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        cache.put(repo_root_path, hash, &files, 50, None, None)?;

        // Outputs are gone, as after a branch switch or a clean: every file
        // is restored and gets a new mtime.
        dist.remove_dir_all()?;
        let (_, restored) = cache.fetch(repo_root_path, hash)?.expect("cache hit");
        assert_eq!(restored.len(), files.len());

        // Nothing changed since the restore, so the next lookup must take the
        // fast path instead of restoring every file again.
        assert!(
            matches!(
                cache.lookup(repo_root_path, hash, u64::MAX, &ArchivePathRemap::none())?,
                LocalLookup::Unchanged(..)
            ),
            "the restore manifest must describe the restored files"
        );
        let tmp = repo_root_path.join_components(&["cache", &format!("{hash}-manifest.json.tmp")]);
        assert!(!tmp.exists(), "no partial manifest should be left behind");

        Ok(())
    }

    /// A restored archive refuses to write Git metadata but still restores a
    /// link naming it, so one can be waiting in the cache directory. The
    /// sidecars written after the restore must not write through it.
    #[cfg(unix)]
    #[test]
    fn fetch_does_not_write_sidecars_through_a_restored_link() -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        repo_root_path.join_component(".git").create_dir_all()?;
        let git_config = repo_root_path.join_components(&[".git", "config"]);
        git_config.create_with_contents("[core]\n")?;

        let dist = repo_root_path.join_component("dist");
        dist.create_dir_all()?;
        dist.join_component("a.js").create_with_contents("a\n")?;
        let files = vec![AnchoredSystemPathBuf::try_from("dist")?];
        let hash = "restored_link_sidecar";

        let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;
        cache.put(repo_root_path, hash, &files, 50, None, None)?;

        dist.remove_dir_all()?;
        cache
            .cache_directory()
            .join_component(&format!("{hash}-manifest.json.tmp"))
            .symlink_to_file("../.git/config")?;

        let (_, restored) = cache.fetch(repo_root_path, hash)?.expect("cache hit");
        assert_eq!(restored.len(), files.len());

        assert_eq!(git_config.read_to_string()?, "[core]\n");
        let manifest_path = cache
            .cache_directory()
            .join_component(&format!("{hash}-manifest.json"));
        assert!(manifest_path.symlink_metadata()?.is_file());
        assert!(crate::cache_archive::RestoreManifest::read(&manifest_path).is_some());

        Ok(())
    }

    /// Eviction parses archive names once instead of trimming `.tar.zst`
    /// repeatedly, so a bare `.tar.zst` file or a double-suffixed name cannot
    /// touch another entry's sidecars.
    #[test]
    fn test_evict_ignores_empty_hash_and_keeps_unrelated_sidecars() {
        let repo_root = tempdir().unwrap();
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path()).unwrap();
        let cache_dir = repo_root_path.join_component("cache");
        cache_dir.create_dir_all().unwrap();

        let ten_days_ago = filetime::FileTime::from_system_time(
            std::time::SystemTime::now() - Duration::from_secs(86400 * 10),
        );

        let bare_archive = cache_dir.join_component(".tar.zst");
        bare_archive.create_with_contents("bare").unwrap();
        filetime::set_file_mtime(bare_archive.as_std_path(), ten_days_ago).unwrap();

        let bare_meta = cache_dir.join_component("-meta.json");
        bare_meta.create_with_contents("{}").unwrap();

        let fresh_archive = cache_dir.join_component("keep.tar.zst");
        fresh_archive.create_with_contents("fresh").unwrap();
        let fresh_meta = cache_dir.join_component("keep-meta.json");
        fresh_meta
            .create_with_contents(r#"{"hash":"keep","duration":10}"#)
            .unwrap();

        let double_suffix = cache_dir.join_component("keep.tar.zst.tar.zst");
        double_suffix.create_with_contents("stale double").unwrap();
        filetime::set_file_mtime(double_suffix.as_std_path(), ten_days_ago).unwrap();

        let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None).unwrap();
        let (removed, _) = cache.evict(Some(Duration::from_secs(86400 * 7)), None);

        assert_eq!(removed, 1);
        assert!(bare_archive.exists());
        assert!(bare_meta.exists());
        assert!(!double_suffix.exists());
        assert!(fresh_archive.exists());
        assert!(fresh_meta.exists());
    }

    #[test]
    fn test_put_and_put_archive_write_expected_files_and_exists_reads_them() -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let output = repo_root_path.join_component("output.txt");
        output.create_with_contents("hello")?;
        let files = vec![AnchoredSystemPathBuf::try_from("output.txt")?];

        let cache = FSCache::new(Utf8Path::new("cache"), repo_root_path, None)?;

        assert_eq!(cache.exists("0123456789abcdef")?, None);
        cache.put(repo_root_path, "0123456789abcdef", &files, 123, None, None)?;
        assert_eq!(
            cache.exists("0123456789abcdef")?,
            Some(CacheHitMetadata {
                source: CacheSource::Local,
                time_saved: 123,
                sha: None,
                dirty_hash: None,
            })
        );

        let artifact = crate::artifact_body::Artifact::from_files(repo_root_path, &files)?;
        cache.put_archive("fedcba9876543210", &artifact, 456, None, None)?;
        assert_eq!(
            cache.exists("fedcba9876543210")?,
            Some(CacheHitMetadata {
                source: CacheSource::Local,
                time_saved: 456,
                sha: None,
                dirty_hash: None,
            })
        );

        let cache_dir = cache.cache_directory();
        for hash in ["0123456789abcdef", "fedcba9876543210"] {
            assert!(
                cache_dir
                    .join_component(&format!("{hash}.tar.zst"))
                    .exists()
            );
            assert!(
                cache_dir
                    .join_component(&format!("{hash}-meta.json"))
                    .exists()
            );
            assert!(
                cache_dir
                    .join_component(&format!("{hash}-manifest.json"))
                    .exists()
            );
        }

        let left_over_temps: Vec<_> = std::fs::read_dir(cache_dir.as_std_path())?
            .filter_map(|e| e.ok())
            .filter(|e| is_temp_file_name(&e.file_name().to_string_lossy()))
            .collect();
        assert!(left_over_temps.is_empty(), "{left_over_temps:?}");

        Ok(())
    }
}
