use std::sync::{Arc, Mutex};

use futures::{StreamExt, future::join_all, stream};
use tracing::debug;
use turbopath::{AbsoluteSystemPath, AnchoredSystemPathBuf};
use turborepo_log::RunEventSender;

use crate::{
    ArchivePathRemap, CacheActions, CacheError, CacheHitMetadata, CacheOpts, RemoteCache,
    artifact_body::Artifact,
    fs::FSCache,
    http::{HTTPCache, UploadMap},
    store::{ArtifactStore, StoreAvailability, StoreGet, WriteFailureDisposition},
};

pub(crate) struct StoreTier {
    store: Arc<dyn ArtifactStore>,
    actions: CacheActions,
}

impl StoreTier {
    pub(crate) fn new(store: Arc<dyn ArtifactStore>, actions: CacheActions) -> Self {
        Self { store, actions }
    }

    fn availability(&self) -> StoreAvailability {
        self.store.availability().intersect(self.actions)
    }
}

pub(crate) struct CacheMultiplexer {
    stores: Vec<StoreTier>,
    local: Option<(Arc<FSCache>, CacheActions)>,
    remote: Option<(Arc<HTTPCache>, CacheActions)>,
}

impl CacheMultiplexer {
    #[tracing::instrument(skip_all)]
    pub(crate) fn new(
        opts: &CacheOpts,
        repo_root: &AbsoluteSystemPath,
        remote: Option<RemoteCache>,
        run_events: Option<RunEventSender>,
    ) -> Result<Self, CacheError> {
        let use_fs_cache = opts.cache.local.should_use();
        let use_http_cache = opts.cache.remote.should_use();

        // Since the above two flags are not mutually exclusive it is possible to
        // configure yourself out of having a cache. We should tell you about it
        // but we shouldn't fail your build for that reason.
        if !use_fs_cache && !use_http_cache {
            turborepo_log::warn(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Cache),
                "no caches are enabled",
            )
            .emit();
        }

        debug!(
            "CacheMultiplexer::new creating FSCache with cache_dir={}, repo_root={}",
            opts.cache_dir, repo_root
        );
        let fs_cache = use_fs_cache
            .then(|| FSCache::new(&opts.cache_dir, repo_root, run_events.clone()).map(Arc::new))
            .transpose()?;

        if (opts.cache_max_age.is_some() || opts.cache_max_size.is_some())
            && let Some(fs) = &fs_cache
        {
            let cache_dir = fs.cache_directory().to_owned();
            let max_age = opts.cache_max_age;
            let max_size = opts.cache_max_size;
            debug!(
                ?max_age,
                ?max_size,
                "cache eviction enabled, running in background"
            );
            std::thread::spawn(move || {
                crate::fs::evict_cache_dir(&cache_dir, max_age, max_size);
            });
        }

        let http_cache = if use_http_cache {
            remote
                .map(|remote| {
                    HTTPCache::new(remote.client, opts, remote.session, run_events.clone())
                        .map(Arc::new)
                })
                .transpose()?
        } else {
            None
        };

        let mut stores = Vec::with_capacity(2);
        if let Some(fs) = &fs_cache {
            stores.push(StoreTier::new(fs.clone(), opts.cache.local));
        }
        if let Some(http) = &http_cache {
            stores.push(StoreTier::new(http.clone(), opts.cache.remote));
        }

        Ok(CacheMultiplexer {
            stores,
            local: fs_cache.map(|fs| (fs, opts.cache.local)),
            remote: http_cache.map(|http| (http, opts.cache.remote)),
        })
    }

    #[cfg(test)]
    pub(crate) fn from_stores(stores: Vec<StoreTier>) -> Self {
        Self {
            stores,
            local: None,
            remote: None,
        }
    }

    /// Treats the remote cache as read-only for the rest of the run, as if
    /// `remote:r` had been configured. Reads are unaffected, and a run that
    /// already skips remote writes is left unchanged.
    pub(crate) fn disable_remote_writes(&self) {
        if let Some((http, actions)) = &self.remote
            && actions.write
        {
            http.disable_writes_read_only();
        }
    }

    pub(crate) fn requests(&self) -> Option<Arc<Mutex<UploadMap>>> {
        self.remote.as_ref().map(|(http, _)| http.requests())
    }

    /// Writes `key` to every store that can write. `sha` and `dirty_hash` are
    /// recorded with the entry as the caller supplied them; the cache does not
    /// resolve Git state itself.
    #[cfg(test)]
    #[tracing::instrument(skip_all)]
    pub(crate) async fn put(
        &self,
        anchor: &AbsoluteSystemPath,
        key: &str,
        files: &[AnchoredSystemPathBuf],
        duration: u64,
        sha: Option<&str>,
        dirty_hash: Option<&str>,
    ) -> Result<(), CacheError> {
        self.put_with_remap(
            anchor,
            key,
            files,
            &ArchivePathRemap::none(),
            duration,
            sha,
            dirty_hash,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(skip_all)]
    pub(crate) async fn put_with_remap(
        &self,
        anchor: &AbsoluteSystemPath,
        key: &str,
        files: &[AnchoredSystemPathBuf],
        remap: &ArchivePathRemap,
        duration: u64,
        sha: Option<&str>,
        dirty_hash: Option<&str>,
    ) -> Result<(), CacheError> {
        let targets: Vec<&StoreTier> = self
            .stores
            .iter()
            .filter(|tier| {
                if tier.availability().can_write() {
                    true
                } else {
                    if tier.store.availability().can_write() && !tier.actions.write {
                        debug!(
                            "{} cache is read-only, skipping write of {key}",
                            tier.store.name()
                        );
                    }
                    false
                }
            })
            .collect();

        if targets.is_empty() {
            return Ok(());
        }

        let results: Vec<(&StoreTier, Result<(), CacheError>)> = match targets.as_slice() {
            [only] => {
                let result = only
                    .store
                    .put_files(anchor, key, files, remap, duration, sha, dirty_hash)
                    .await;
                vec![(*only, result)]
            }
            many => {
                let artifact = {
                    let anchor = anchor.to_owned();
                    let files = files.to_vec();
                    let remap = remap.clone();
                    tokio::task::spawn_blocking(move || {
                        Artifact::from_files_with_remap(&anchor, &files, &remap).map(Arc::new)
                    })
                    .await??
                };
                join_all(many.iter().map(|tier| {
                    let artifact = &artifact;
                    async move {
                        (
                            *tier,
                            tier.store
                                .put(key, artifact, duration, sha, dirty_hash)
                                .await,
                        )
                    }
                }))
                .await
            }
        };

        triage_write_results(results)
    }

    #[cfg(test)]
    #[tracing::instrument(skip_all)]
    pub(crate) async fn fetch(
        &self,
        anchor: &AbsoluteSystemPath,
        key: &str,
    ) -> Result<Option<(CacheHitMetadata, Vec<AnchoredSystemPathBuf>)>, CacheError> {
        self.fetch_with_remap(anchor, key, &ArchivePathRemap::none())
            .await
    }

    #[tracing::instrument(skip_all)]
    pub(crate) async fn fetch_with_remap(
        &self,
        anchor: &AbsoluteSystemPath,
        key: &str,
        remap: &ArchivePathRemap,
    ) -> Result<Option<(CacheHitMetadata, Vec<AnchoredSystemPathBuf>)>, CacheError> {
        for (index, tier) in self.stores.iter().enumerate() {
            if !tier.availability().can_read() {
                continue;
            }

            let got = match tier.store.get(anchor, key, remap).await {
                Ok(Some(got)) => got,
                Ok(None) => continue,
                Err(err) => {
                    debug!(
                        "failed to fetch {key} from {} cache: {err:?}",
                        tier.store.name()
                    );
                    continue;
                }
            };

            let (metadata, files, backfill_artifact) = match got {
                StoreGet::Restored {
                    metadata,
                    files,
                    artifact,
                } => (metadata, files, artifact),
                StoreGet::Archive {
                    metadata,
                    body,
                    previous_manifest,
                } => {
                    let store = tier.store.clone();
                    let anchor = anchor.to_owned();
                    let key_owned = key.to_owned();
                    let hook_metadata = metadata.clone();
                    let remap = remap.clone();
                    let extracted = tokio::task::spawn_blocking(move || {
                        let (files, artifact) = body.restore_with_manifest(
                            &anchor,
                            previous_manifest.as_ref(),
                            &remap,
                        )?;
                        store.on_archive_restored(&key_owned, &artifact, &hook_metadata);
                        Ok::<_, crate::cache_archive::Error>((files, Arc::new(artifact)))
                    })
                    .await?;
                    match extracted {
                        Ok((files, artifact)) => (metadata, files, Some(artifact)),
                        Err(err) => {
                            debug!(
                                "failed to restore {key} from {} cache: {err:?}",
                                tier.store.name()
                            );
                            continue;
                        }
                    }
                }
            };

            if let Some(artifact) = backfill_artifact {
                // A backfilled entry records the Git state of the hit that
                // produced it, not the writing run's: the artifact belongs to
                // the commit the source store reported.
                for earlier in &self.stores[..index] {
                    if earlier.availability().can_write() {
                        let _ = earlier
                            .store
                            .put(
                                key,
                                &artifact,
                                metadata.time_saved,
                                metadata.sha.as_deref(),
                                metadata.dirty_hash.as_deref(),
                            )
                            .await;
                    }
                }
            }

            return Ok(Some((metadata, files)));
        }

        Ok(None)
    }

    /// Starts downloading the remote artifacts for `keys` (in order) ahead of
    /// the tasks that will fetch them, so remote round trips overlap instead
    /// of waiting for each task's dependencies. `keys` is only called when the
    /// remote cache is readable. Keys with a local cache entry are skipped,
    /// since `fetch` restores those locally.
    pub(crate) fn prefetch_remote(&self, keys: impl FnOnce() -> Vec<String>, concurrency: usize) {
        let Some((http, actions)) = &self.remote else {
            return;
        };
        if !http.availability().intersect(*actions).can_read() {
            return;
        }
        let fs = self
            .local
            .as_ref()
            .filter(|(_, local_actions)| local_actions.read)
            .map(|(fs, _)| fs.clone());
        http.prefetch(keys(), concurrency, move |key| {
            fs.as_ref()
                .is_some_and(|fs| matches!(fs.exists(key), Ok(Some(_))))
        });
    }

    pub(crate) fn has_batched_reader(&self) -> bool {
        self.stores
            .iter()
            .any(|tier| tier.availability().can_read() && tier.store.supports_batch_exists())
    }

    pub(crate) async fn batch_exists(&self, keys: &[String]) -> Vec<Option<CacheHitMetadata>> {
        let mut hits = vec![None; keys.len()];
        let mut remaining: Vec<(usize, String)> = keys
            .iter()
            .enumerate()
            .map(|(index, key)| (index, key.clone()))
            .collect();

        for tier in &self.stores {
            if remaining.is_empty() {
                break;
            }
            if !tier.availability().can_read() {
                continue;
            }

            let hashes: Vec<_> = remaining.iter().map(|(_, key)| key.clone()).collect();
            match tier.store.batch_exists(&hashes).await {
                Some(batch) => {
                    if !tier.availability().can_read() {
                        continue;
                    }
                    let batch = &batch;
                    let store = &tier.store;
                    let resolved = stream::iter(remaining.clone().into_iter().map(
                        |(index, key)| async move {
                            let hit = match batch {
                                Ok(entries) => match entries.get(&key) {
                                    Some(hit) => hit.clone(),
                                    None if tier.availability().can_read() => {
                                        store.exists(&key).await.ok().flatten()
                                    }
                                    None => None,
                                },
                                Err(_) if tier.availability().can_read() => {
                                    store.exists(&key).await.ok().flatten()
                                }
                                Err(_) => None,
                            };
                            (index, hit)
                        },
                    ))
                    .buffer_unordered(16)
                    .collect::<Vec<_>>()
                    .await;
                    for (index, hit) in resolved {
                        if hit.is_some() {
                            hits[index] = hit;
                        }
                    }
                }
                None => {
                    for (index, key) in &remaining {
                        if !tier.availability().can_read() {
                            break;
                        }
                        if let Ok(Some(hit)) = tier.store.exists(key).await {
                            hits[*index] = Some(hit);
                        }
                    }
                }
            }

            remaining.retain(|(index, _)| hits[*index].is_none());
        }

        hits
    }

    #[tracing::instrument(skip_all)]
    pub(crate) async fn exists(&self, key: &str) -> Result<Option<CacheHitMetadata>, CacheError> {
        for tier in &self.stores {
            if !tier.availability().can_read() {
                continue;
            }
            match tier.store.exists(key).await {
                Ok(Some(hit)) => return Ok(Some(hit)),
                Ok(None) => {}
                Err(err) => debug!("failed to check {} cache: {:?}", tier.store.name(), err),
            }
        }

        Ok(None)
    }
}

fn triage_write_results(
    results: Vec<(&StoreTier, Result<(), CacheError>)>,
) -> Result<(), CacheError> {
    let any_succeeded = results.iter().any(|(_, result)| result.is_ok());
    let mut first_error = None;

    for (tier, result) in results {
        let Err(err) = result else {
            continue;
        };
        let absorb = match tier.store.classify_write_error(&err) {
            WriteFailureDisposition::Absorb => true,
            WriteFailureDisposition::AbsorbIfOtherStoreSucceeded => any_succeeded,
            WriteFailureDisposition::Report => false,
        };
        if !absorb && first_error.is_none() {
            first_error = Some(err);
        }
    }

    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use anyhow::Result;
    use tempfile::tempdir;
    use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
    use turborepo_analytics::{AnalyticsSink, start_analytics};
    use turborepo_api_client::{APIAuth, APIClient, ApiSession, StaticCredentialProvider};
    use turborepo_log::{Logger, RunEventSender};
    use turborepo_secret::Credential;
    use turborepo_vercel_api_mock::start_test_server;

    use super::*;
    use crate::{CacheActions, CacheConfig, CacheSource, RemoteCacheOpts, http};

    fn both_write_opts() -> CacheOpts {
        CacheOpts {
            cache_dir: ".turbo/cache".into(),
            cache: CacheConfig {
                local: CacheActions {
                    read: true,
                    write: true,
                },
                remote: CacheActions {
                    read: true,
                    write: true,
                },
            },
            workers: 0,
            remote_cache_opts: Some(RemoteCacheOpts {
                signature: false,
                enforce_signature_key_length: false,
            }),
            cache_max_age: None,
            cache_max_size: None,
        }
    }

    fn test_multiplexer(
        opts: &CacheOpts,
        repo_root: &AbsoluteSystemPathBuf,
        port: u16,
    ) -> CacheMultiplexer {
        CacheMultiplexer::new(
            opts,
            repo_root,
            Some(RemoteCache {
                client: APIClient::new(
                    format!("http://localhost:{port}"),
                    Some(Duration::from_secs(200)),
                    None,
                    "2.0.0",
                    true,
                )
                .unwrap(),
                session: ApiSession::new(
                    APIAuth {
                        team_id: Some("my-team".to_string()),
                        token: Credential::from("my-token".to_string()),
                        team_slug: None,
                    },
                    Arc::new(StaticCredentialProvider),
                ),
            }),
            None,
        )
        .unwrap()
    }

    async fn start_mock() -> (u16, tokio::task::JoinHandle<Result<()>>) {
        let port = turborepo_vercel_api_mock::request_open_port().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(start_test_server(port, Some(ready_tx)));
        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("test server start timed out")
            .expect("test server failed to start");
        (port, handle)
    }

    async fn remote_bytes(port: u16, hash: &str) -> Vec<u8> {
        reqwest::get(format!("http://localhost:{port}/v8/artifacts/{hash}"))
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .to_vec()
    }

    #[tokio::test]
    async fn batch_exists_prefers_local_hit_without_querying_remote() -> Result<()> {
        let server = httpmock::MockServer::start_async().await;
        let query = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST).path("/v8/artifacts");
                then.status(500);
            })
            .await;
        let root = tempdir()?;
        let root = AbsoluteSystemPathBuf::try_from(root.path())?;
        let file = AnchoredSystemPathBuf::try_from("output.txt")?;
        std::fs::write(root.resolve(&file), "local content")?;
        let cache = CacheMultiplexer::new(
            &both_write_opts(),
            &root,
            Some(RemoteCache {
                client: APIClient::new(server.base_url(), None, None, "2.0.0", false)?,
                session: ApiSession::new(
                    APIAuth {
                        team_id: None,
                        team_slug: None,
                        token: Credential::from("token"),
                    },
                    Arc::new(StaticCredentialProvider),
                ),
            }),
            None,
        )?;
        cache
            .local
            .as_ref()
            .unwrap()
            .0
            .put(&root, "local", &[file], 17, None, None)?;
        let hits = cache.batch_exists(&["local".into()]).await;
        assert_eq!(
            hits,
            vec![Some(CacheHitMetadata {
                source: CacheSource::Local,
                time_saved: 17,
                sha: None,
                dirty_hash: None,
            })]
        );
        query.assert_calls_async(0).await;
        Ok(())
    }

    fn mock_server_multiplexer(
        opts: &CacheOpts,
        root: &AbsoluteSystemPathBuf,
        server: &httpmock::MockServer,
    ) -> Result<CacheMultiplexer> {
        Ok(CacheMultiplexer::new(
            opts,
            root,
            Some(RemoteCache {
                client: APIClient::new(server.base_url(), None, None, "2.0.0", false)?,
                session: ApiSession::new(
                    APIAuth {
                        team_id: None,
                        team_slug: None,
                        token: Credential::from("token"),
                    },
                    Arc::new(StaticCredentialProvider),
                ),
            }),
            None,
        )?)
    }

    async fn mock_remote_hit(server: &httpmock::MockServer) -> httpmock::Mock<'_> {
        server
            .mock_async(|when, then| {
                when.method(httpmock::Method::HEAD)
                    .path("/v8/artifacts/remote-hit");
                then.status(200).header("x-artifact-duration", "7");
            })
            .await
    }

    #[tokio::test]
    async fn disable_remote_writes_skips_uploads_and_respects_read_only_config() -> Result<()> {
        let server = httpmock::MockServer::start_async().await;
        let put = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PUT);
                then.status(202);
            })
            .await;
        let remote_hit = mock_remote_hit(&server).await;

        let root = tempdir()?;
        let root = AbsoluteSystemPathBuf::try_from(root.path())?;
        let file = AnchoredSystemPathBuf::try_from("output.txt")?;
        std::fs::write(root.resolve(&file), "content")?;
        let cache = mock_server_multiplexer(&both_write_opts(), &root, &server)?;
        cache.disable_remote_writes();
        cache
            .put(
                &root,
                "status-read-only",
                std::slice::from_ref(&file),
                1,
                None,
                None,
            )
            .await?;
        put.assert_calls_async(0).await;
        assert_eq!(
            cache.exists("remote-hit").await?.unwrap().source,
            CacheSource::Remote
        );
        remote_hit.assert_calls_async(1).await;

        // An explicit `remote:r` is already read-only and stays untouched.
        let mut read_only_opts = both_write_opts();
        read_only_opts.cache.remote.write = false;
        let cache = mock_server_multiplexer(&read_only_opts, &root, &server)?;
        cache.disable_remote_writes();
        assert!(!cache.remote.as_ref().unwrap().0.uploads_disabled());
        Ok(())
    }

    #[tokio::test]
    async fn test_disabled_remote_cache_preserves_local_reads_and_writes() -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        let file = AnchoredSystemPathBuf::try_from("out/output.txt")?;
        std::fs::create_dir_all(repo_root_path.resolve(&file).parent().unwrap())?;
        std::fs::write(repo_root_path.resolve(&file), "local fallback")?;

        // A failed 403 recovery disables the HTTP cache, even though remote
        // reads and writes remain enabled in the original configuration.
        let cache = test_multiplexer(&both_write_opts(), &repo_root_path, 1);
        cache.remote.as_ref().unwrap().0.disable_after_forbidden();
        assert_eq!(
            cache.remote.as_ref().unwrap().0.availability(),
            StoreAvailability::Disabled
        );

        cache
            .put(
                &repo_root_path,
                "local-only",
                std::slice::from_ref(&file),
                42,
                None,
                None,
            )
            .await?;
        assert_eq!(
            cache.exists("local-only").await?.unwrap().source,
            CacheSource::Local
        );
        std::fs::remove_file(repo_root_path.resolve(&file))?;
        assert_eq!(
            cache
                .fetch(&repo_root_path, "local-only")
                .await?
                .unwrap()
                .0
                .source,
            CacheSource::Local
        );
        assert_eq!(
            std::fs::read(repo_root_path.resolve(&file))?,
            b"local fallback"
        );
        assert!(cache.exists("remote-only").await?.is_none());
        assert_eq!(
            cache.batch_exists(&["remote-only".into()]).await,
            vec![None]
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_outage_preserves_local_but_remote_only_write_reports_failure() -> Result<()> {
        let repo_root = tempdir()?;
        let root = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        let file = AnchoredSystemPathBuf::try_from("out/output.txt")?;
        std::fs::create_dir_all(root.resolve(&file).parent().unwrap())?;
        std::fs::write(root.resolve(&file), "local fallback")?;

        let cache = test_multiplexer(&both_write_opts(), &root, 1);
        cache.remote.as_ref().unwrap().0.trip_outage_for_test();
        cache
            .put(
                &root,
                "local-fallback",
                std::slice::from_ref(&file),
                42,
                None,
                None,
            )
            .await?;
        assert_eq!(
            cache.exists("local-fallback").await?.unwrap().source,
            CacheSource::Local
        );
        std::fs::remove_file(root.resolve(&file))?;
        assert_eq!(
            cache
                .fetch(&root, "local-fallback")
                .await?
                .unwrap()
                .0
                .source,
            CacheSource::Local
        );

        let mut remote_opts = both_write_opts();
        remote_opts.cache.local = CacheActions {
            read: false,
            write: false,
        };
        let remote_only = test_multiplexer(&remote_opts, &root, 1);
        remote_only
            .remote
            .as_ref()
            .unwrap()
            .0
            .trip_outage_for_test();
        assert!(matches!(
            remote_only
                .put(&root, "remote-only", &[], 42, None, None)
                .await,
            Err(CacheError::Remote(http::Error::RemoteCacheUnavailable))
        ));
        Ok(())
    }

    /// With local and remote writes both enabled, one canonical archive must
    /// be built: the bytes installed locally are exactly the bytes uploaded.
    /// A rejected upload is the remote store's failure, and the run answers it
    /// by policy. The entry stays in the local cache, uploads stop for the rest
    /// of the run, and a later write does not repeat the rejected request.
    #[tokio::test]
    async fn test_rejected_upload_keeps_the_local_entry_and_stops_uploads() -> Result<()> {
        let server = httpmock::MockServer::start_async().await;
        let put = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PUT);
                then.status(403).json_body(serde_json::json!({
                    "error": { "code": "forbidden", "message": "no write access" },
                }));
            })
            .await;

        let repo_root = tempdir()?;
        let root = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        let file = AnchoredSystemPathBuf::try_from("out/output.txt")?;
        std::fs::create_dir_all(root.resolve(&file).parent().unwrap())?;
        std::fs::write(root.resolve(&file), "local fallback")?;
        let cache = mock_server_multiplexer(&both_write_opts(), &root, &server)?;

        cache
            .put(
                &root,
                "rejected",
                std::slice::from_ref(&file),
                42,
                None,
                None,
            )
            .await?;
        assert!(
            cache.remote.as_ref().unwrap().0.uploads_disabled(),
            "a rejected upload disables the rest of the run's uploads"
        );
        assert_eq!(
            cache.exists("rejected").await?.unwrap().source,
            CacheSource::Local
        );
        put.assert_calls_async(1).await;

        cache
            .put(
                &root,
                "after-rejection",
                std::slice::from_ref(&file),
                42,
                None,
                None,
            )
            .await?;
        put.assert_calls_async(1).await;
        Ok(())
    }

    #[tokio::test]
    async fn test_put_builds_one_archive_for_local_and_remote() -> Result<()> {
        let (port, handle) = start_mock().await;

        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        let file = AnchoredSystemPathBuf::try_from("out/output.txt")?;
        std::fs::create_dir_all(repo_root_path.resolve(&file).parent().unwrap())?;
        std::fs::write(repo_root_path.resolve(&file), "shared archive contents")?;

        let hash = "shared-put-hash";
        let cache = test_multiplexer(&both_write_opts(), &repo_root_path, port);
        cache
            .put(
                &repo_root_path,
                hash,
                std::slice::from_ref(&file),
                42,
                None,
                None,
            )
            .await?;

        let local_bytes = std::fs::read(repo_root_path.join_components(&[
            ".turbo",
            "cache",
            &format!("{hash}.tar.zst"),
        ]))?;
        let uploaded = remote_bytes(port, hash).await;

        assert!(!uploaded.is_empty());
        assert_eq!(
            local_bytes, uploaded,
            "local and remote destinations must contain the same archive bytes"
        );

        handle.abort();
        Ok(())
    }

    /// A remote hit with local writes enabled installs the verified remote
    /// archive bytes locally instead of re-encoding restored files.
    #[tokio::test]
    async fn test_fetch_installs_remote_archive_bytes() -> Result<()> {
        let (port, handle) = start_mock().await;

        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        let file = AnchoredSystemPathBuf::try_from("out/output.txt")?;
        std::fs::create_dir_all(repo_root_path.resolve(&file).parent().unwrap())?;
        std::fs::write(repo_root_path.resolve(&file), "fetch install contents")?;

        let hash = "shared-fetch-hash";
        let cache = test_multiplexer(&both_write_opts(), &repo_root_path, port);
        cache
            .put(
                &repo_root_path,
                hash,
                std::slice::from_ref(&file),
                42,
                None,
                None,
            )
            .await?;

        let uploaded = remote_bytes(port, hash).await;

        // Remove the local archive and the outputs so the fetch must be a
        // remote hit that restores and re-installs.
        std::fs::remove_file(repo_root_path.join_components(&[
            ".turbo",
            "cache",
            &format!("{hash}.tar.zst"),
        ]))?;
        std::fs::remove_file(repo_root_path.resolve(&file))?;

        let (metadata, files) = cache
            .fetch(&repo_root_path, hash)
            .await?
            .expect("remote hit expected");
        assert_eq!(metadata.source, CacheSource::Remote);
        assert_eq!(files, vec![file.clone()]);
        assert_eq!(
            std::fs::read(repo_root_path.resolve(&file))?,
            b"fetch install contents"
        );

        let local_bytes = std::fs::read(repo_root_path.join_components(&[
            ".turbo",
            "cache",
            &format!("{hash}.tar.zst"),
        ]))?;
        assert_eq!(
            local_bytes, uploaded,
            "locally installed archive must be the downloaded bytes, not a re-encode"
        );

        handle.abort();
        Ok(())
    }

    /// A remote hit is restored below the anchor the caller names, as a local
    /// hit is, and not below the repository root when the two differ: with
    /// and without the local cache taking the downloaded archive.
    #[tokio::test]
    async fn test_remote_fetch_restores_below_the_anchor() -> Result<()> {
        let (port, handle) = start_mock().await;

        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        let anchor = repo_root_path.join_components(&["nested", "dir"]);
        let file = AnchoredSystemPathBuf::try_from("output.txt")?;
        std::fs::create_dir_all(anchor.as_std_path())?;

        let mut remote_only = both_write_opts();
        remote_only.cache.local.read = false;
        remote_only.cache.local.write = false;
        for (hash, opts) in [
            ("anchored-fetch-both", both_write_opts()),
            ("anchored-fetch-remote", remote_only),
        ] {
            std::fs::write(anchor.resolve(&file), "anchored contents")?;
            let cache = test_multiplexer(&opts, &repo_root_path, port);
            cache
                .put(&anchor, hash, std::slice::from_ref(&file), 42, None, None)
                .await?;
            // The fetch must be a remote hit that restores the file.
            let _ = std::fs::remove_file(repo_root_path.join_components(&[
                ".turbo",
                "cache",
                &format!("{hash}.tar.zst"),
            ]));
            std::fs::remove_file(anchor.resolve(&file))?;

            let (metadata, files) = cache
                .fetch(&anchor, hash)
                .await?
                .expect("remote hit expected");
            assert_eq!(metadata.source, CacheSource::Remote);
            assert_eq!(files, vec![file.clone()]);
            assert!(
                !repo_root_path.resolve(&file).exists(),
                "{hash}: restored below the repository root"
            );
            assert_eq!(
                std::fs::read(anchor.resolve(&file))?,
                b"anchored contents",
                "{hash}"
            );
        }

        handle.abort();
        Ok(())
    }

    type PutFailure = (WriteFailureDisposition, fn() -> CacheError);

    /// What a fake store holds for one key: the archive bytes, the task
    /// duration, and the provenance the writer recorded with it.
    struct Entry {
        bytes: bytes::Bytes,
        duration: u64,
        sha: Option<String>,
        dirty_hash: Option<String>,
    }

    struct MemoryStore {
        name: &'static str,
        source: CacheSource,
        availability: Mutex<StoreAvailability>,
        entries: Mutex<std::collections::HashMap<String, Entry>>,
        get_calls: std::sync::atomic::AtomicUsize,
        put_calls: std::sync::atomic::AtomicUsize,
        after_restore_calls: std::sync::atomic::AtomicUsize,
        fail_put: Mutex<Option<PutFailure>>,
    }

    impl MemoryStore {
        fn new(name: &'static str, source: CacheSource) -> Arc<Self> {
            Arc::new(Self {
                name,
                source,
                availability: Mutex::new(StoreAvailability::ReadWrite),
                entries: Mutex::new(std::collections::HashMap::new()),
                get_calls: std::sync::atomic::AtomicUsize::new(0),
                put_calls: std::sync::atomic::AtomicUsize::new(0),
                after_restore_calls: std::sync::atomic::AtomicUsize::new(0),
                fail_put: Mutex::new(None),
            })
        }

        fn with_put_error(
            self: Arc<Self>,
            disposition: WriteFailureDisposition,
            make_error: fn() -> CacheError,
        ) -> Arc<Self> {
            *self.fail_put.lock().unwrap() = Some((disposition, make_error));
            self
        }

        fn stored_bytes(&self, key: &str) -> Option<Vec<u8>> {
            self.entries
                .lock()
                .unwrap()
                .get(key)
                .map(|entry| entry.bytes.to_vec())
        }

        fn stored_provenance(&self, key: &str) -> Option<(Option<String>, Option<String>)> {
            self.entries
                .lock()
                .unwrap()
                .get(key)
                .map(|entry| (entry.sha.clone(), entry.dirty_hash.clone()))
        }

        fn insert_bytes(
            &self,
            key: &str,
            bytes: Vec<u8>,
            duration: u64,
            sha: Option<&str>,
            dirty_hash: Option<&str>,
        ) {
            self.entries.lock().unwrap().insert(
                key.to_owned(),
                Entry {
                    bytes: bytes::Bytes::from(bytes),
                    duration,
                    sha: sha.map(str::to_owned),
                    dirty_hash: dirty_hash.map(str::to_owned),
                },
            );
        }

        fn get_calls(&self) -> usize {
            self.get_calls.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn put_calls(&self) -> usize {
            self.put_calls.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn after_restore_calls(&self) -> usize {
            self.after_restore_calls
                .load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl ArtifactStore for MemoryStore {
        fn name(&self) -> &'static str {
            self.name
        }

        fn availability(&self) -> StoreAvailability {
            *self.availability.lock().unwrap()
        }

        fn exists<'a>(
            &'a self,
            key: &'a str,
        ) -> crate::store::StoreFuture<'a, Result<Option<CacheHitMetadata>, CacheError>> {
            let hit = self
                .entries
                .lock()
                .unwrap()
                .get(key)
                .map(|entry| CacheHitMetadata {
                    source: self.source,
                    time_saved: entry.duration,
                    sha: entry.sha.clone(),
                    dirty_hash: entry.dirty_hash.clone(),
                });
            Box::pin(std::future::ready(Ok(hit)))
        }

        fn get<'a>(
            &'a self,
            _anchor: &'a AbsoluteSystemPath,
            key: &'a str,
            _remap: &'a ArchivePathRemap,
        ) -> crate::store::StoreFuture<'a, Result<Option<StoreGet>, CacheError>> {
            self.get_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let got = self
                .entries
                .lock()
                .unwrap()
                .get(key)
                .map(|entry| StoreGet::Archive {
                    metadata: CacheHitMetadata {
                        source: self.source,
                        time_saved: entry.duration,
                        sha: entry.sha.clone(),
                        dirty_hash: entry.dirty_hash.clone(),
                    },
                    body: Arc::new(crate::artifact_body::ArtifactBody::InMemory(
                        entry.bytes.clone(),
                    )),
                    previous_manifest: None,
                });
            Box::pin(std::future::ready(Ok(got)))
        }

        fn on_archive_restored(
            &self,
            _key: &str,
            _artifact: &Artifact,
            _metadata: &CacheHitMetadata,
        ) {
            self.after_restore_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        fn put<'a>(
            &'a self,
            key: &'a str,
            artifact: &'a Arc<Artifact>,
            duration: u64,
            sha: Option<&'a str>,
            dirty_hash: Option<&'a str>,
        ) -> crate::store::StoreFuture<'a, Result<(), CacheError>> {
            self.put_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some((_, make_error)) = *self.fail_put.lock().unwrap() {
                return Box::pin(std::future::ready(Err(make_error())));
            }
            let mut bytes = Vec::new();
            let result = artifact
                .body()
                .copy_to(&mut bytes)
                .map(|()| {
                    self.entries.lock().unwrap().insert(
                        key.to_owned(),
                        Entry {
                            bytes: bytes::Bytes::from(bytes),
                            duration,
                            sha: sha.map(str::to_owned),
                            dirty_hash: dirty_hash.map(str::to_owned),
                        },
                    );
                })
                .map_err(|err| {
                    CacheError::Local(crate::fs::Error::IO {
                        operation: "put",
                        source: err,
                        backtrace: std::backtrace::Backtrace::capture(),
                    })
                });
            Box::pin(std::future::ready(result))
        }

        fn classify_write_error(&self, _err: &CacheError) -> WriteFailureDisposition {
            self.fail_put
                .lock()
                .unwrap()
                .map(|(disposition, _)| disposition)
                .unwrap_or(WriteFailureDisposition::Report)
        }
    }

    #[tokio::test]
    async fn put_and_fetch_operate_over_three_stores_with_single_extract_and_selective_backfill()
    -> Result<()> {
        let root = tempdir()?;
        let root_path = AbsoluteSystemPathBuf::try_from(root.path())?;
        let file = AnchoredSystemPathBuf::try_from("dist/out.txt")?;
        std::fs::create_dir_all(root_path.resolve(&file).parent().unwrap())?;
        std::fs::write(root_path.resolve(&file), "tiered payload")?;

        let tier0 = MemoryStore::new("tier0", CacheSource::Local);
        let tier1 = MemoryStore::new("tier1", CacheSource::Remote);
        let tier2 = MemoryStore::new("tier2", CacheSource::Remote);

        let cache = CacheMultiplexer::from_stores(vec![
            StoreTier::new(tier0.clone(), CacheActions::enabled()),
            StoreTier::new(
                tier1.clone(),
                CacheActions {
                    read: true,
                    write: false,
                },
            ),
            StoreTier::new(tier2.clone(), CacheActions::enabled()),
        ]);

        cache
            .put(
                &root_path,
                "shared",
                std::slice::from_ref(&file),
                99,
                Some("run-sha"),
                Some("run-dirty"),
            )
            .await?;
        assert_eq!(tier0.put_calls(), 1);
        assert_eq!(tier1.put_calls(), 0, "read-only tier must not be written");
        assert_eq!(tier2.put_calls(), 1);
        let bytes0 = tier0.stored_bytes("shared").expect("tier0 written");
        let bytes2 = tier2.stored_bytes("shared").expect("tier2 written");
        assert_eq!(bytes0, bytes2, "all writable tiers receive identical bytes");
        assert_eq!(
            tier0.stored_provenance("shared"),
            Some((Some("run-sha".to_string()), Some("run-dirty".to_string()))),
            "one write records the same provenance in every writable tier"
        );
        assert_eq!(
            tier2.stored_provenance("shared"),
            tier0.stored_provenance("shared")
        );

        tier2.insert_bytes(
            "tier2-only",
            bytes2.clone(),
            55,
            Some("remote-sha"),
            Some("remote-dirty"),
        );
        std::fs::remove_file(root_path.resolve(&file))?;

        let (metadata, files) = cache
            .fetch(&root_path, "tier2-only")
            .await?
            .expect("tier2 hit");
        assert_eq!(metadata.source, CacheSource::Remote);
        assert_eq!(metadata.time_saved, 55);
        assert_eq!(files, vec![file.clone()]);
        assert_eq!(std::fs::read(root_path.resolve(&file))?, b"tiered payload");
        assert_eq!(tier0.get_calls(), 1);
        assert_eq!(tier1.get_calls(), 1);
        assert_eq!(tier2.get_calls(), 1);
        assert_eq!(tier0.after_restore_calls(), 0);
        assert_eq!(tier1.after_restore_calls(), 0);
        assert_eq!(tier2.after_restore_calls(), 1);
        assert_eq!(
            tier0.stored_bytes("tier2-only"),
            Some(bytes2),
            "higher-priority writable tier receives exact backfill bytes"
        );
        assert_eq!(
            tier0.stored_provenance("tier2-only"),
            Some((
                Some("remote-sha".to_string()),
                Some("remote-dirty".to_string())
            )),
            "a backfilled entry keeps the provenance of the hit it copied"
        );
        assert!(tier1.stored_bytes("tier2-only").is_none());

        std::fs::remove_file(root_path.resolve(&file))?;
        let (metadata, _) = cache
            .fetch(&root_path, "tier2-only")
            .await?
            .expect("backfilled tier0 hit");
        assert_eq!(metadata.source, CacheSource::Local);
        assert_eq!(tier0.get_calls(), 2);
        assert_eq!(tier1.get_calls(), 1);
        assert_eq!(tier2.get_calls(), 1);
        assert_eq!(tier0.after_restore_calls(), 1);
        assert_eq!(tier2.after_restore_calls(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn write_triage_applies_one_shared_policy_across_stores() -> Result<()> {
        let root = tempdir()?;
        let root_path = AbsoluteSystemPathBuf::try_from(root.path())?;
        let file = AnchoredSystemPathBuf::try_from("out.txt")?;
        std::fs::write(root_path.resolve(&file), "data")?;

        let ok_store = MemoryStore::new("ok", CacheSource::Local);
        let outage_store = MemoryStore::new("outage", CacheSource::Remote)
            .with_put_error(WriteFailureDisposition::AbsorbIfOtherStoreSucceeded, || {
                CacheError::Remote(http::Error::RemoteCacheUnavailable)
            });
        let both = CacheMultiplexer::from_stores(vec![
            StoreTier::new(ok_store.clone(), CacheActions::enabled()),
            StoreTier::new(outage_store.clone(), CacheActions::enabled()),
        ]);
        both.put(&root_path, "k1", std::slice::from_ref(&file), 1, None, None)
            .await?;

        let outage_only = CacheMultiplexer::from_stores(vec![StoreTier::new(
            outage_store,
            CacheActions::enabled(),
        )]);
        assert!(matches!(
            outage_only
                .put(&root_path, "k2", std::slice::from_ref(&file), 1, None, None)
                .await,
            Err(CacheError::Remote(http::Error::RemoteCacheUnavailable))
        ));

        let absorbed = MemoryStore::new("absorbed", CacheSource::Remote)
            .with_put_error(WriteFailureDisposition::Absorb, || {
                CacheError::Remote(http::Error::ForbiddenRemoteCacheWrite)
            });
        let absorbed_only =
            CacheMultiplexer::from_stores(vec![StoreTier::new(absorbed, CacheActions::enabled())]);
        absorbed_only
            .put(&root_path, "k3", std::slice::from_ref(&file), 1, None, None)
            .await?;

        let hard_fail = MemoryStore::new("hard-fail", CacheSource::Local)
            .with_put_error(WriteFailureDisposition::Report, || {
                CacheError::CacheShuttingDown
            });
        let mixed = CacheMultiplexer::from_stores(vec![
            StoreTier::new(hard_fail, CacheActions::enabled()),
            StoreTier::new(ok_store, CacheActions::enabled()),
        ]);
        assert!(matches!(
            mixed
                .put(&root_path, "k4", std::slice::from_ref(&file), 1, None, None)
                .await,
            Err(CacheError::CacheShuttingDown)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn cache_disabled_on_fetch_disables_remote_for_reads_and_writes() -> Result<()> {
        let server = httpmock::MockServer::start_async().await;
        let disabled_body = serde_json::json!({
            "error": {
                "code": "remote_caching_disabled",
                "message": "Remote caching is disabled for this team",
            },
        });
        let get = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET);
                then.status(403).json_body(disabled_body.clone());
            })
            .await;
        let head = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::HEAD);
                then.status(403).json_body(disabled_body.clone());
            })
            .await;
        let post = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST).path("/v8/artifacts");
                then.status(403).json_body(disabled_body.clone());
            })
            .await;
        let put = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PUT);
                then.status(403).json_body(disabled_body.clone());
            })
            .await;

        let root = tempdir()?;
        let root_path = AbsoluteSystemPathBuf::try_from(root.path())?;
        let file = AnchoredSystemPathBuf::try_from("output.txt")?;
        std::fs::write(root_path.resolve(&file), "local content")?;

        let cache = mock_server_multiplexer(&both_write_opts(), &root_path, &server)?;
        assert!(cache.has_batched_reader());

        assert!(cache.fetch(&root_path, "first").await?.is_none());
        assert_eq!(
            cache.remote.as_ref().unwrap().0.availability(),
            StoreAvailability::Disabled
        );
        assert!(!cache.has_batched_reader());
        get.assert_calls_async(1).await;

        assert!(cache.fetch(&root_path, "second").await?.is_none());
        assert!(cache.exists("third").await?.is_none());
        assert_eq!(
            cache.batch_exists(&["fourth".into(), "fifth".into()]).await,
            vec![None, None]
        );
        cache
            .put(
                &root_path,
                "local-write",
                std::slice::from_ref(&file),
                12,
                None,
                None,
            )
            .await?;

        get.assert_calls_async(1).await;
        head.assert_calls_async(0).await;
        post.assert_calls_async(0).await;
        put.assert_calls_async(0).await;
        assert_eq!(
            cache.exists("local-write").await?.unwrap().source,
            CacheSource::Local
        );
        Ok(())
    }

    #[tokio::test]
    async fn batch_exists_does_not_fallback_to_head_after_cache_disabled() -> Result<()> {
        let server = httpmock::MockServer::start_async().await;
        let disabled_body = serde_json::json!({
            "error": {
                "code": "remote_caching_disabled",
                "message": "Remote caching is disabled",
            },
        });
        let post = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST).path("/v8/artifacts");
                then.status(403).json_body(disabled_body.clone());
            })
            .await;
        let head = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::HEAD);
                then.status(403).json_body(disabled_body.clone());
            })
            .await;

        let root = tempdir()?;
        let root_path = AbsoluteSystemPathBuf::try_from(root.path())?;
        let mut opts = both_write_opts();
        opts.cache.local = CacheActions::disabled();
        let cache = mock_server_multiplexer(&opts, &root_path, &server)?;

        assert_eq!(
            cache.batch_exists(&["a".into(), "b".into()]).await,
            vec![None, None]
        );
        post.assert_calls_async(1).await;
        head.assert_calls_async(0).await;
        assert_eq!(
            cache.remote.as_ref().unwrap().0.availability(),
            StoreAvailability::Disabled
        );

        assert_eq!(cache.batch_exists(&["c".into()]).await, vec![None]);
        post.assert_calls_async(1).await;
        head.assert_calls_async(0).await;
        Ok(())
    }

    #[tokio::test]
    async fn cache_disabled_on_put_absorbs_and_disables_remote() -> Result<()> {
        let server = httpmock::MockServer::start_async().await;
        let disabled_body = serde_json::json!({
            "error": {
                "code": "remote_caching_disabled",
                "message": "Remote caching is disabled",
            },
        });
        let put = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PUT);
                then.status(403).json_body(disabled_body.clone());
            })
            .await;
        let head = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::HEAD);
                then.status(200);
            })
            .await;

        let root = tempdir()?;
        let root_path = AbsoluteSystemPathBuf::try_from(root.path())?;
        let file = AnchoredSystemPathBuf::try_from("output.txt")?;
        std::fs::write(root_path.resolve(&file), "content")?;

        let both = mock_server_multiplexer(&both_write_opts(), &root_path, &server)?;
        both.put(
            &root_path,
            "k-both",
            std::slice::from_ref(&file),
            10,
            None,
            None,
        )
        .await?;
        assert_eq!(
            both.remote.as_ref().unwrap().0.availability(),
            StoreAvailability::Disabled
        );
        assert_eq!(
            both.exists("k-both").await?.unwrap().source,
            CacheSource::Local
        );
        both.put(
            &root_path,
            "k-both-2",
            std::slice::from_ref(&file),
            10,
            None,
            None,
        )
        .await?;
        assert!(both.exists("missing").await?.is_none());
        put.assert_calls_async(1).await;
        head.assert_calls_async(0).await;

        let mut remote_only_opts = both_write_opts();
        remote_only_opts.cache.local = CacheActions::disabled();
        let remote_only = mock_server_multiplexer(&remote_only_opts, &root_path, &server)?;
        remote_only
            .put(
                &root_path,
                "k-remote",
                std::slice::from_ref(&file),
                10,
                None,
                None,
            )
            .await?;
        assert_eq!(
            remote_only.remote.as_ref().unwrap().0.availability(),
            StoreAvailability::Disabled
        );
        remote_only
            .put(
                &root_path,
                "k-remote-2",
                std::slice::from_ref(&file),
                10,
                None,
                None,
            )
            .await?;
        put.assert_calls_async(2).await;
        head.assert_calls_async(0).await;
        Ok(())
    }

    #[tokio::test]
    async fn corrupt_local_archive_falls_through_to_remote_and_backfills_local() -> Result<()> {
        let (port, handle) = start_mock().await;

        let repo_root = tempdir()?;
        let root = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        let file = AnchoredSystemPathBuf::try_from("out/output.txt")?;
        std::fs::create_dir_all(root.resolve(&file).parent().unwrap())?;
        std::fs::write(root.resolve(&file), "good contents")?;

        let hash = "corrupt-fallback";
        let cache = test_multiplexer(&both_write_opts(), &root, port);
        cache
            .put(&root, hash, std::slice::from_ref(&file), 25, None, None)
            .await?;
        let good_remote_bytes = remote_bytes(port, hash).await;

        let local_archive = root.join_components(&[".turbo", "cache", &format!("{hash}.tar.zst")]);
        let local_manifest =
            root.join_components(&[".turbo", "cache", &format!("{hash}-manifest.json")]);
        std::fs::write(&local_archive, b"not a zstd archive")?;
        let _ = std::fs::remove_file(&local_manifest);
        std::fs::remove_file(root.resolve(&file))?;

        let (metadata, files) = cache
            .fetch(&root, hash)
            .await?
            .expect("remote fallback hit");
        assert_eq!(metadata.source, CacheSource::Remote);
        assert_eq!(files, vec![file.clone()]);
        assert_eq!(std::fs::read(root.resolve(&file))?, b"good contents");
        assert_eq!(std::fs::read(&local_archive)?, good_remote_bytes);

        let (metadata, _) = cache.fetch(&root, hash).await?.expect("repaired local hit");
        assert_eq!(metadata.source, CacheSource::Local);

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn fetch_emits_each_analytics_event_once_without_duplicates() -> Result<()> {
        let (port, handle) = start_mock().await;
        let repo_root = tempdir()?;
        let root = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        let file = AnchoredSystemPathBuf::try_from("out.txt")?;
        std::fs::write(root.resolve(&file), "analytics payload")?;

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
        let logger = Arc::new(Logger::new(vec![Box::new(AnalyticsSink::new(
            analytics_sender,
        ))]));
        let run_events = RunEventSender::new(logger);

        let cache = CacheMultiplexer::new(
            &both_write_opts(),
            &root,
            Some(RemoteCache {
                client: api_client,
                session: ApiSession::new(api_auth, Arc::new(StaticCredentialProvider)),
            }),
            Some(run_events),
        )?;

        assert!(cache.fetch(&root, "missing-key").await?.is_none());

        cache
            .put(
                &root,
                "local-slow",
                std::slice::from_ref(&file),
                11,
                None,
                None,
            )
            .await?;
        std::fs::remove_file(root.resolve(&file))?;
        let _ = std::fs::remove_file(root.join_components(&[
            ".turbo",
            "cache",
            "local-slow-manifest.json",
        ]));
        let (meta, _) = cache.fetch(&root, "local-slow").await?.expect("local hit");
        assert_eq!(meta.source, CacheSource::Local);

        let (meta, _) = cache
            .fetch(&root, "local-slow")
            .await?
            .expect("local unchanged hit");
        assert_eq!(meta.source, CacheSource::Local);

        std::fs::remove_file(root.join_components(&[".turbo", "cache", "local-slow.tar.zst"]))?;
        std::fs::remove_file(root.resolve(&file))?;
        let (meta, _) = cache.fetch(&root, "local-slow").await?.expect("remote hit");
        assert_eq!(meta.source, CacheSource::Remote);

        drop(cache);
        analytics_handle.close_with_timeout().await;

        let events: Vec<turborepo_api_client::analytics::AnalyticsEvent> =
            reqwest::get(format!("http://localhost:{port}/v8/artifacts/events"))
                .await?
                .json()
                .await?;

        let count = |source: turborepo_api_client::analytics::CacheSource,
                     event: turborepo_api_client::analytics::CacheEvent,
                     hash: &str| {
            events
                .iter()
                .filter(|e| e.source == source && e.event == event && e.hash == hash)
                .count()
        };

        assert_eq!(
            count(
                turborepo_api_client::analytics::CacheSource::Local,
                turborepo_api_client::analytics::CacheEvent::Miss,
                "missing-key",
            ),
            1
        );
        assert_eq!(
            count(
                turborepo_api_client::analytics::CacheSource::Remote,
                turborepo_api_client::analytics::CacheEvent::Miss,
                "missing-key",
            ),
            1
        );
        assert_eq!(
            count(
                turborepo_api_client::analytics::CacheSource::Local,
                turborepo_api_client::analytics::CacheEvent::Hit,
                "local-slow",
            ),
            2,
            "one slow-path restore hit plus one unchanged fast-path hit"
        );
        assert_eq!(
            count(
                turborepo_api_client::analytics::CacheSource::Local,
                turborepo_api_client::analytics::CacheEvent::Miss,
                "local-slow",
            ),
            1
        );
        assert_eq!(
            count(
                turborepo_api_client::analytics::CacheSource::Remote,
                turborepo_api_client::analytics::CacheEvent::Hit,
                "local-slow",
            ),
            1
        );

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn remote_fetch_backfill_records_the_provenance_of_the_hit_it_copies() -> Result<()> {
        let (port, handle) = start_mock().await;

        let repo_root = tempdir()?;
        let root = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        let file = AnchoredSystemPathBuf::try_from("out/config.json")?;
        std::fs::create_dir_all(root.resolve(&file).parent().unwrap())?;
        std::fs::write(root.resolve(&file), r#"{"tasks":{}}"#)?;

        let hash = "backfill-provenance";
        let seeder = test_multiplexer(&both_write_opts(), &root, port);
        seeder
            .put(
                &root,
                hash,
                std::slice::from_ref(&file),
                15,
                Some("artifact-sha"),
                Some("artifact-dirty"),
            )
            .await?;

        // Drop the local entry and its output, so the fetch is a remote hit
        // that the cache backfills into the local store.
        std::fs::remove_file(root.join_components(&[
            ".turbo",
            "cache",
            &format!("{hash}.tar.zst"),
        ]))?;
        std::fs::remove_file(root.resolve(&file))?;

        let cache = test_multiplexer(&both_write_opts(), &root, port);
        let (metadata, files) = cache
            .fetch(&root, hash)
            .await?
            .expect("remote hit expected");
        assert_eq!(metadata.source, CacheSource::Remote);
        assert_eq!(metadata.sha.as_deref(), Some("artifact-sha"));
        assert_eq!(files, vec![file.clone()]);
        assert_eq!(std::fs::read(root.resolve(&file))?, br#"{"tasks":{}}"#);

        // The backfilled entry belongs to the commit the remote reported, not
        // to the run that copied it.
        let meta_path = root.join_components(&[".turbo", "cache", &format!("{hash}-meta.json")]);
        let meta: serde_json::Value = serde_json::from_str(&meta_path.read_to_string()?)?;
        assert_eq!(meta["sha"], "artifact-sha");
        assert_eq!(meta["dirty_hash"], "artifact-dirty");

        handle.abort();
        Ok(())
    }
}
