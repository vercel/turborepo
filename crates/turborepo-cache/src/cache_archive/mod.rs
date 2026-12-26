mod create;
mod restore;
mod restore_directory;
mod restore_manifest;
mod restore_regular;
mod restore_symlink;
mod zstd_sink;

use std::backtrace::Backtrace;

pub(crate) use create::CacheWriter;
pub(crate) use restore::CacheReader;
pub(crate) use restore_directory::validate_restore_path;
pub(crate) use restore_manifest::RestoreManifest;
use thiserror::Error;

/// Everything that can go wrong while reading or writing a cache archive: the
/// zstd and tar layers, the paths an archive names, and the restore manifest.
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
    #[error("cannot untar file to {0}")]
    InvalidFilePath(String, #[backtrace] Backtrace),
    #[error("links in the cache are cyclic")]
    CycleDetected(#[backtrace] Backtrace),
    #[error("Invalid file path, link target does not exist: {0}")]
    LinkTargetDoesNotExist(String, #[backtrace] Backtrace),
    #[error("Invalid tar, link target does not exist on header")]
    LinkTargetNotOnHeader(#[backtrace] Backtrace),
    #[error("attempted to restore unsupported file type: {0:?}")]
    RestoreUnsupportedFileType(tar::EntryType, #[backtrace] Backtrace),
    // We don't pass the `FileType` because there's no simple
    // way to display it nicely.
    #[error("attempted to create unsupported file type")]
    CreateUnsupportedFileType(#[backtrace] Backtrace),
    #[error("tar file is malformed")]
    MalformedTar(#[backtrace] Backtrace),
    #[error("file name is not Windows-safe: {0}")]
    WindowsUnsafeName(String, #[backtrace] Backtrace),
    #[error("tar attempts to write outside of directory: {0}")]
    LinkOutsideOfDirectory(String, #[backtrace] Backtrace),
    #[error("tar attempts to write Git metadata: {0}")]
    GitMetadataWrite(String, #[backtrace] Backtrace),
    #[error("Invalid restore manifest: {0}")]
    InvalidManifest(String),
    #[error("Invalid file path: {0}")]
    Path(#[from] turbopath::PathError, #[backtrace] Backtrace),
    #[error("invalid archive path remap: {0}")]
    InvalidRemapPath(String, #[backtrace] Backtrace),
    #[error("duplicate archive path in cache archive: {0}")]
    DuplicateArchivePath(String, #[backtrace] Backtrace),
    #[error("remapped archive entry must be a regular file: {0}")]
    MappedNonRegularEntry(String, #[backtrace] Backtrace),
    #[error("conflicting restore destination in cache archive: {0}")]
    ConflictingRestoreDestination(String, #[backtrace] Backtrace),
}
