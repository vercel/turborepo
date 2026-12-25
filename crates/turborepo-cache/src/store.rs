use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc};

use turbopath::{AbsoluteSystemPath, AnchoredSystemPathBuf};

use crate::{
    ArchivePathRemap, CacheActions, CacheError, CacheHitMetadata,
    artifact_body::{Artifact, ArtifactBody},
    cache_archive::RestoreManifest,
};

pub(crate) type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub(crate) type BatchExistsResult = Result<HashMap<String, Option<CacheHitMetadata>>, CacheError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoreAvailability {
    ReadWrite,
    ReadOnly,
    WriteOnly,
    Disabled,
}

impl StoreAvailability {
    pub(crate) fn can_read(self) -> bool {
        matches!(self, Self::ReadWrite | Self::ReadOnly)
    }

    pub(crate) fn can_write(self) -> bool {
        matches!(self, Self::ReadWrite | Self::WriteOnly)
    }

    pub(crate) fn intersect(self, configured: CacheActions) -> Self {
        match (
            self.can_read() && configured.read,
            self.can_write() && configured.write,
        ) {
            (true, true) => Self::ReadWrite,
            (true, false) => Self::ReadOnly,
            (false, true) => Self::WriteOnly,
            (false, false) => Self::Disabled,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteFailureDisposition {
    Report,
    Absorb,
    AbsorbIfOtherStoreSucceeded,
}

pub(crate) enum StoreGet {
    Restored {
        metadata: CacheHitMetadata,
        files: Vec<AnchoredSystemPathBuf>,
        artifact: Option<Arc<Artifact>>,
    },
    Archive {
        metadata: CacheHitMetadata,
        body: Arc<ArtifactBody>,
        previous_manifest: Option<RestoreManifest>,
    },
}

pub(crate) trait ArtifactStore: Send + Sync {
    fn name(&self) -> &'static str;

    fn availability(&self) -> StoreAvailability;

    fn exists<'a>(
        &'a self,
        key: &'a str,
    ) -> StoreFuture<'a, Result<Option<CacheHitMetadata>, CacheError>>;

    fn supports_batch_exists(&self) -> bool {
        false
    }

    fn batch_exists<'a>(
        &'a self,
        _keys: &'a [String],
    ) -> StoreFuture<'a, Option<BatchExistsResult>> {
        Box::pin(std::future::ready(None))
    }

    fn get<'a>(
        &'a self,
        anchor: &'a AbsoluteSystemPath,
        key: &'a str,
        remap: &'a ArchivePathRemap,
    ) -> StoreFuture<'a, Result<Option<StoreGet>, CacheError>>;

    fn on_archive_restored(&self, _key: &str, _artifact: &Artifact, _metadata: &CacheHitMetadata) {}

    /// Writes an already-built archive under `key`. `sha` and `dirty_hash` are
    /// the Git state the entry records as its provenance, and the caller
    /// supplies them as data: a store never reads one itself.
    fn put<'a>(
        &'a self,
        key: &'a str,
        artifact: &'a Arc<Artifact>,
        duration: u64,
        sha: Option<&'a str>,
        dirty_hash: Option<&'a str>,
    ) -> StoreFuture<'a, Result<(), CacheError>>;

    #[allow(clippy::too_many_arguments)]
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
        let anchor = anchor.to_owned();
        let files = files.to_vec();
        let remap = remap.clone();
        Box::pin(async move {
            let artifact = tokio::task::spawn_blocking(move || {
                Artifact::from_files_with_remap(&anchor, &files, &remap).map(Arc::new)
            })
            .await??;
            self.put(key, &artifact, duration, sha, dirty_hash).await
        })
    }

    fn classify_write_error(&self, _err: &CacheError) -> WriteFailureDisposition {
        WriteFailureDisposition::Report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn availability_intersect_combines_runtime_and_configured_permissions() {
        let cases = [
            (
                StoreAvailability::ReadWrite,
                CacheActions {
                    read: true,
                    write: true,
                },
                StoreAvailability::ReadWrite,
            ),
            (
                StoreAvailability::ReadWrite,
                CacheActions {
                    read: true,
                    write: false,
                },
                StoreAvailability::ReadOnly,
            ),
            (
                StoreAvailability::ReadWrite,
                CacheActions {
                    read: false,
                    write: true,
                },
                StoreAvailability::WriteOnly,
            ),
            (
                StoreAvailability::ReadOnly,
                CacheActions {
                    read: true,
                    write: true,
                },
                StoreAvailability::ReadOnly,
            ),
            (
                StoreAvailability::ReadOnly,
                CacheActions {
                    read: false,
                    write: true,
                },
                StoreAvailability::Disabled,
            ),
            (
                StoreAvailability::WriteOnly,
                CacheActions {
                    read: true,
                    write: false,
                },
                StoreAvailability::Disabled,
            ),
            (
                StoreAvailability::Disabled,
                CacheActions {
                    read: true,
                    write: true,
                },
                StoreAvailability::Disabled,
            ),
        ];

        for (runtime, configured, expected) in cases {
            assert_eq!(runtime.intersect(configured), expected);
        }
    }
}
