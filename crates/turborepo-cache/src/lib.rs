//! Cache management for task outputs
//! Provides local and remote caching capabilities and a "multiplexed" cache
//! which operates over both. When both are in use local is preferred and remote
//! writes are done asynchronously. Under the hood cache artifacts are stored a
//! gzipped tarballs.

#![feature(error_generic_member_access)]
#![feature(box_patterns)]
// miette's derive macro causes false positives for this lint
#![allow(unused_assignments)]
#![deny(clippy::all)]

/// A compressed artifact body shared between local and remote cache consumers
/// so archives are built exactly once.
pub(crate) mod artifact_body;
/// A wrapper for the cache that uses a worker pool to perform cache operations
mod async_cache;
/// The core cache creation and restoration logic.
mod cache_archive;
pub mod config;
/// Human-readable duration parsing (e.g. "7d", "24h")
pub mod duration;
/// On-disk file names for local cache entries.
mod format;
/// File system cache
mod fs;
/// Remote cache
mod http;
/// A wrapper that allows reads and writes from the file system and remote
/// cache.
mod multiplexer;
mod outage_breaker;
mod path_remap;
/// Cache signature authentication lets users provide a private key to sign
/// their cache payloads.
mod signature_authentication;
/// Human-readable byte size parsing (e.g. "10GB", "500MB")
pub mod size;
mod store;
#[cfg(test)]
mod test_cases;
mod upload_progress;

use std::{sync::Arc, time::Duration};

pub use async_cache::AsyncCache;
use camino::Utf8PathBuf;
pub use format::{EntryFile, EntryFileKind, EntryPaths, parse_entry_file_name};
pub use http::UploadMap;
pub use path_remap::ArchivePathRemap;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use turborepo_api_client::{APIAuth, APIClient, CredentialProvider};
pub use turborepo_log::CacheSource;

/// The API client, credentials, and recovery provider needed to talk to a
/// Remote Cache.
pub struct RemoteCache {
    pub client: APIClient,
    pub auth: APIAuth,
    pub credential_provider: Arc<dyn CredentialProvider>,
}

/// A cache failure, kept to the place it came from: the local store, the remote
/// store, the archive format, the cache configuration, or the cache's own
/// lifecycle. Each store names its own failures, so a caller that triages one
/// store cannot accidentally handle another's.
#[derive(Debug, Error)]
pub enum CacheError {
    #[error(transparent)]
    Local(#[from] fs::Error),
    #[error(transparent)]
    Remote(#[from] http::Error),
    #[error(transparent)]
    Archive(#[from] cache_archive::Error),
    #[error(transparent)]
    Config(#[from] config::Error),
    #[error("Unable to perform write as cache is shutting down")]
    CacheShuttingDown,
    #[error("blocking cache archive task failed to complete: {0}")]
    BlockingTask(#[from] tokio::task::JoinError),
}

#[derive(Debug, Clone, PartialEq)]
pub struct CacheHitMetadata {
    pub source: CacheSource,
    pub time_saved: u64,
    pub sha: Option<String>,
    pub dirty_hash: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize)]
pub struct CacheActions {
    pub read: bool,
    pub write: bool,
}

impl CacheActions {
    pub fn should_use(&self) -> bool {
        self.read || self.write
    }

    pub fn disabled() -> Self {
        Self {
            read: false,
            write: false,
        }
    }

    pub fn enabled() -> Self {
        Self {
            read: true,
            write: true,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Default, Serialize)]
pub struct CacheConfig {
    pub local: CacheActions,
    pub remote: CacheActions,
}

impl CacheConfig {
    pub fn skip_writes(&self) -> bool {
        !self.local.write && !self.remote.write
    }

    pub fn remote_only() -> Self {
        Self {
            local: CacheActions::disabled(),
            remote: CacheActions::enabled(),
        }
    }

    pub fn remote_read_only() -> Self {
        Self {
            local: CacheActions::disabled(),
            remote: CacheActions {
                read: true,
                write: false,
            },
        }
    }
}

impl Default for CacheActions {
    fn default() -> Self {
        Self {
            read: true,
            write: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CacheOpts {
    pub cache_dir: Utf8PathBuf,
    pub cache: CacheConfig,
    pub workers: u32,
    pub remote_cache_opts: Option<RemoteCacheOpts>,
    /// Maximum age of cache entries. Entries older than this are evicted
    /// at the start of a run. `None` or `Duration::ZERO` means no eviction.
    #[serde(skip)]
    pub cache_max_age: Option<Duration>,
    /// Maximum total size of cache entries in bytes. When exceeded, the
    /// oldest entries are evicted until the cache is under the limit.
    /// `None` or `0` means no size limit.
    #[serde(skip)]
    pub cache_max_size: Option<u64>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteCacheOpts {
    signature: bool,
    enforce_signature_key_length: bool,
}

impl RemoteCacheOpts {
    pub fn new(signature: bool, enforce_signature_key_length: bool) -> Self {
        Self {
            signature,
            enforce_signature_key_length,
        }
    }

    pub fn enforce_signature_key_length(&self) -> bool {
        self.enforce_signature_key_length
    }
}

#[cfg(test)]
mod tests {
    use std::backtrace::Backtrace;

    use super::*;

    #[test]
    fn every_cache_failure_keeps_the_message_users_see() {
        let json_error = serde_json::from_str::<u32>("not json").unwrap_err();
        let cases = [
            (
                CacheError::from(cache_archive::Error::MalformedTar(Backtrace::capture())),
                "tar file is malformed",
            ),
            (
                CacheError::from(http::Error::ArtifactTagMissing(Backtrace::capture())),
                "artifact verification failed: Downloaded artifact is missing required \
                 x-artifact-tag header",
            ),
            (
                CacheError::from(http::Error::ForbiddenRemoteCacheWrite),
                "Insufficient permissions to write to remote cache. Please verify that your role \
                 has write access for Remote Cache Artifact at \
                 https://vercel.com/docs/accounts/team-members-and-roles/access-roles/team-level-roles?resource=Remote+Cache+Artifact",
            ),
            (
                CacheError::from(fs::Error::IO {
                    operation: "display_error",
                    source: std::io::Error::new(std::io::ErrorKind::NotFound, "missing"),
                    backtrace: Backtrace::capture(),
                }),
                "IO error: missing",
            ),
            (
                CacheError::from(fs::Error::InvalidMetadata(
                    json_error,
                    Backtrace::capture(),
                )),
                "Invalid cache metadata file",
            ),
            (
                CacheError::CacheShuttingDown,
                "Unable to perform write as cache is shutting down",
            ),
        ];

        for (error, expected) in cases {
            assert_eq!(error.to_string(), expected);
        }
    }
}
