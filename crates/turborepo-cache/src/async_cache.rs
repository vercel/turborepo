use std::sync::{Arc, Mutex, atomic::AtomicU8};

use futures::{StreamExt, stream::FuturesUnordered};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tracing::{Instrument, Level};
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
use turborepo_log::RunEventSender;

use crate::{
    ArchivePathRemap, CacheError, CacheHitMetadata, CacheOpts, RemoteCache, http::UploadMap,
    multiplexer::CacheMultiplexer,
};

const WARNING_CUTOFF: u8 = 4;

#[derive(Clone)]
pub struct AsyncCache {
    real_cache: Arc<CacheMultiplexer>,
    writer_sender: mpsc::Sender<WorkerRequest>,
    dry_run_sender: mpsc::UnboundedSender<(String, oneshot::Sender<Option<CacheHitMetadata>>)>,
}

struct WriteRequest {
    snapshot: Option<tempfile::TempDir>,
    anchor: AbsoluteSystemPathBuf,
    key: String,
    duration: u64,
    files: Vec<AnchoredSystemPathBuf>,
    remap: ArchivePathRemap,
    sha: Option<String>,
    dirty_hash: Option<String>,
}

enum WorkerRequest {
    WriteRequest(Box<WriteRequest>),
    Flush(oneshot::Sender<()>),
    /// Shutdown the cache. The first oneshot notifies when shutdown starts and
    /// allows the user to inspect the status of the uploads. The second
    /// oneshot notifies when the shutdown is complete.
    Shutdown(oneshot::Sender<Arc<Mutex<UploadMap>>>, oneshot::Sender<()>),
}

impl AsyncCache {
    pub fn new(
        opts: &CacheOpts,
        repo_root: &AbsoluteSystemPath,
        remote: Option<RemoteCache>,
        run_events: Option<RunEventSender>,
    ) -> Result<AsyncCache, CacheError> {
        let max_workers = usize::try_from(opts.workers).unwrap_or(usize::MAX);
        let real_cache = Arc::new(CacheMultiplexer::new(opts, repo_root, remote, run_events)?);
        // Buffer up to max_workers requests so that callers don't block
        // waiting for a semaphore permit inside the worker loop. The
        // semaphore already limits actual concurrency.
        let (writer_sender, mut write_consumer) = mpsc::channel(max_workers);

        // start a task to manage workers
        let worker_real_cache = real_cache.clone();
        tokio::spawn(async move {
            let semaphore = Arc::new(Semaphore::new(max_workers));
            let mut workers = FuturesUnordered::new();
            let real_cache = worker_real_cache;
            let warnings = Arc::new(AtomicU8::new(0));

            let mut shutdown_callback = None;
            while let Some(request) = write_consumer.recv().await {
                match request {
                    WorkerRequest::WriteRequest(box WriteRequest {
                        snapshot,
                        anchor,
                        key,
                        duration,
                        files,
                        remap,
                        sha,
                        dirty_hash,
                    }) => {
                        let Ok(permit) = semaphore.clone().acquire_owned().await else {
                            break;
                        };
                        let real_cache = real_cache.clone();
                        let warnings = warnings.clone();
                        let worker_span = tracing::span!(Level::TRACE, "cache worker: cache PUT");
                        workers.push(tokio::spawn(
                            async move {
                                if let Err(err) = real_cache
                                    .put_with_remap(
                                        &anchor,
                                        &key,
                                        &files,
                                        &remap,
                                        duration,
                                        sha.as_deref(),
                                        dirty_hash.as_deref(),
                                    )
                                    .await
                                {
                                    let num_warnings =
                                        warnings.load(std::sync::atomic::Ordering::Acquire);
                                    if num_warnings <= WARNING_CUTOFF {
                                        warnings.store(
                                            num_warnings + 1,
                                            std::sync::atomic::Ordering::Release,
                                        );
                                        turborepo_log::warn(
                                            turborepo_log::Source::turbo(
                                                turborepo_log::Subsystem::Cache,
                                            ),
                                            format!("{err}"),
                                        )
                                        .emit();
                                    }
                                }
                                drop(snapshot);
                                // Release permit once we're done with the write
                                drop(permit);
                            }
                            .instrument(worker_span),
                        ))
                    }
                    WorkerRequest::Flush(callback) => {
                        // Wait on all workers to finish writing
                        while let Some(worker) = workers.next().await {
                            let _ = worker;
                        }
                        drop(callback);
                    }
                    WorkerRequest::Shutdown(closing, done) => {
                        shutdown_callback = Some((closing, done));
                        break;
                    }
                };
            }
            // Drop write consumer to immediately notify callers that cache is shutting down
            drop(write_consumer);

            let shutdown_callback = if let Some((closing, done)) = shutdown_callback {
                closing.send(real_cache.requests().unwrap_or_default()).ok();
                Some(done)
            } else {
                None
            };

            // wait for all writers to finish
            while let Some(worker) = workers.next().await {
                let _ = worker;
            }

            if let Some(callback) = shutdown_callback {
                callback.send(()).ok();
            }
        });

        let (dry_run_sender, mut dry_run_receiver) =
            mpsc::unbounded_channel::<(String, oneshot::Sender<Option<CacheHitMetadata>>)>();
        let batch_cache = real_cache.clone();
        tokio::spawn(async move {
            while let Some(first) = dry_run_receiver.recv().await {
                let mut pending = vec![first];
                // Allow concurrently ready dry-run tasks to share a request.
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(5);
                while pending.len() < 100 {
                    match tokio::time::timeout_at(deadline, dry_run_receiver.recv()).await {
                        Ok(Some(next)) => pending.push(next),
                        _ => break,
                    }
                }
                let keys: Vec<_> = pending.iter().map(|(key, _)| key.clone()).collect();
                let hits = batch_cache.batch_exists(&keys).await;
                for ((_, sender), hit) in pending.into_iter().zip(hits) {
                    let _ = sender.send(hit);
                }
            }
        });

        Ok(AsyncCache {
            real_cache,
            writer_sender,
            dry_run_sender,
        })
    }

    /// Queues a write. `sha` and `dirty_hash` are the Git state the entry
    /// records, which the caller resolves: a caller that wants provenance in
    /// an early write waits for it before queueing.
    #[tracing::instrument(skip_all)]
    pub async fn put(
        &self,
        anchor: AbsoluteSystemPathBuf,
        key: String,
        files: Vec<AnchoredSystemPathBuf>,
        duration: u64,
        sha: Option<String>,
        dirty_hash: Option<String>,
    ) -> Result<(), CacheError> {
        self.put_with_remap(
            anchor,
            key,
            files,
            ArchivePathRemap::none(),
            duration,
            sha,
            dirty_hash,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(skip_all)]
    pub async fn put_with_remap(
        &self,
        anchor: AbsoluteSystemPathBuf,
        key: String,
        files: Vec<AnchoredSystemPathBuf>,
        remap: ArchivePathRemap,
        duration: u64,
        sha: Option<String>,
        dirty_hash: Option<String>,
    ) -> Result<(), CacheError> {
        self.enqueue(WriteRequest {
            anchor,
            key,
            duration,
            files,
            remap,
            sha,
            dirty_hash,
            snapshot: None,
        })
        .await
    }

    /// Keep an isolated snapshot alive until all enabled stores finish reading
    /// it.
    pub async fn put_snapshot(
        &self,
        snapshot: tempfile::TempDir,
        key: String,
        files: Vec<AnchoredSystemPathBuf>,
    ) -> Result<(), CacheError> {
        let anchor = AbsoluteSystemPathBuf::try_from(snapshot.path())
            .map_err(crate::cache_archive::Error::from)?;
        self.enqueue(WriteRequest {
            anchor,
            key,
            duration: 0,
            files,
            remap: ArchivePathRemap::none(),
            sha: None,
            dirty_hash: None,
            snapshot: Some(snapshot),
        })
        .await
    }

    async fn enqueue(&self, request: WriteRequest) -> Result<(), CacheError> {
        if self
            .writer_sender
            .send(WorkerRequest::WriteRequest(Box::new(request)))
            .await
            .is_err()
        {
            Err(CacheError::CacheShuttingDown)
        } else {
            Ok(())
        }
    }

    /// See [`CacheMultiplexer::disable_remote_writes`].
    pub fn disable_remote_writes(&self) {
        self.real_cache.disable_remote_writes();
    }

    #[tracing::instrument(skip_all)]
    pub async fn exists(&self, key: &str) -> Result<Option<CacheHitMetadata>, CacheError> {
        self.real_cache.exists(key).await
    }

    /// Only dry runs use the query endpoint; ordinary cache reads retain their
    /// existing HEAD/GET behavior.
    pub async fn dry_run_exists(&self, key: &str) -> Result<Option<CacheHitMetadata>, CacheError> {
        // Batching only helps share a remote query. Without a remote cache the
        // batch is a sequence of local lookups, and joining it would only add
        // the batch collection window to every dry run.
        if !self.real_cache.has_batched_reader() {
            return self.real_cache.exists(key).await;
        }
        let (sender, receiver) = oneshot::channel();
        self.dry_run_sender
            .send((key.to_owned(), sender))
            .map_err(|_| CacheError::CacheShuttingDown)?;
        receiver.await.map_err(|_| CacheError::CacheShuttingDown)
    }

    /// Which of `keys` the cache holds, with one batched remote request where
    /// the server supports it (see [`CacheMultiplexer::batch_exists`]).
    #[tracing::instrument(skip_all)]
    pub async fn batch_exists(&self, keys: &[String]) -> Vec<Option<CacheHitMetadata>> {
        self.real_cache.batch_exists(keys).await
    }

    #[tracing::instrument(skip_all)]
    pub async fn fetch(
        &self,
        anchor: &AbsoluteSystemPath,
        key: &str,
    ) -> Result<Option<(CacheHitMetadata, Vec<AnchoredSystemPathBuf>)>, CacheError> {
        self.fetch_with_remap(anchor, key, &ArchivePathRemap::none())
            .await
    }

    #[tracing::instrument(skip_all)]
    pub async fn fetch_with_remap(
        &self,
        anchor: &AbsoluteSystemPath,
        key: &str,
        remap: &ArchivePathRemap,
    ) -> Result<Option<(CacheHitMetadata, Vec<AnchoredSystemPathBuf>)>, CacheError> {
        self.real_cache.fetch_with_remap(anchor, key, remap).await
    }

    /// See [`CacheMultiplexer::prefetch_remote`].
    pub fn prefetch_remote(&self, keys: impl FnOnce() -> Vec<String>, concurrency: usize) {
        self.real_cache.prefetch_remote(keys, concurrency);
    }

    // Used for testing to ensure that the workers resolve
    // before checking the cache.
    #[tracing::instrument(skip_all)]
    pub async fn wait(&self) -> Result<(), CacheError> {
        let (tx, rx) = oneshot::channel();
        self.writer_sender
            .send(WorkerRequest::Flush(tx))
            .await
            .map_err(|_| CacheError::CacheShuttingDown)?;
        // Wait until flush callback is finished
        rx.await.ok();
        Ok(())
    }

    /// Shut down the cache, waiting for all workers to finish writing.
    /// This function returns as soon as the shut down has started,
    /// returning a channel through which workers can report on their
    /// progress.
    #[tracing::instrument(skip_all)]
    pub async fn start_shutdown(
        &self,
    ) -> Result<(Arc<Mutex<UploadMap>>, oneshot::Receiver<()>), CacheError> {
        let (closing_tx, closing_rx) = oneshot::channel::<Arc<Mutex<UploadMap>>>();
        let (closed_tx, closed_rx) = oneshot::channel::<()>();
        self.writer_sender
            .send(WorkerRequest::Shutdown(closing_tx, closed_tx))
            .await
            .map_err(|_| CacheError::CacheShuttingDown)?;
        closing_rx
            .await
            .map(|status| (status, closed_rx))
            .map_err(|_| CacheError::CacheShuttingDown)
    }

    /// Shut down the cache, waiting for all workers to finish writing.
    /// This function returns only when the last worker is complete.
    /// It is a convenience wrapper around `start_shutdown`.
    #[tracing::instrument(skip_all)]
    pub async fn shutdown(&self) -> Result<(), CacheError> {
        let (_, closed_rx) = self.start_shutdown().await?;
        closed_rx.await.ok();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{assert_matches, sync::Arc, time::Duration};

    use anyhow::Result;
    use camino::Utf8PathBuf;
    use futures::future::try_join_all;
    use tempfile::tempdir;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_api_client::{APIAuth, APIClient, ApiSession, StaticCredentialProvider};
    use turborepo_secret::Credential;
    use turborepo_vercel_api_mock::start_test_server;

    use crate::{
        AsyncCache, CacheActions, CacheConfig, CacheHitMetadata, CacheOpts, CacheSource,
        RemoteCache, RemoteCacheOpts,
        test_cases::{TestCase, get_test_cases},
    };

    #[tokio::test]
    async fn dry_run_falls_back_to_head_when_batch_is_unsupported() -> Result<()> {
        let server = httpmock::MockServer::start_async().await;
        let query = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST).path("/v8/artifacts");
                then.status(404);
            })
            .await;
        let head = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::HEAD)
                    .path("/v8/artifacts/hit");
                then.status(200)
                    .header("x-artifact-duration", "42")
                    .header("x-artifact-sha", "head-sha")
                    .header("x-artifact-dirty-hash", "head-dirty");
            })
            .await;
        let root = tempdir()?;
        let root = AbsoluteSystemPathBuf::try_from(root.path())?;
        let opts = CacheOpts {
            cache_dir: ".turbo/cache".into(),
            cache: CacheConfig::remote_only(),
            workers: 1,
            remote_cache_opts: None,
            cache_max_age: None,
            cache_max_size: None,
        };
        let cache = AsyncCache::new(
            &opts,
            &root,
            Some(RemoteCache {
                client: APIClient::new(server.base_url(), None, None, "2.0.0", false)?,
                session: ApiSession::new(
                    APIAuth {
                        team_id: None,
                        team_slug: None,
                        token: Credential::from("test-token"),
                    },
                    Arc::new(StaticCredentialProvider),
                ),
            }),
            None,
        )?;
        assert_eq!(
            cache.dry_run_exists("hit").await?,
            Some(CacheHitMetadata {
                source: CacheSource::Remote,
                time_saved: 42,
                sha: Some("head-sha".into()),
                dirty_hash: Some("head-dirty".into()),
            })
        );
        query.assert_calls_async(1).await;
        head.assert_calls_async(1).await;
        Ok(())
    }

    #[tokio::test]
    async fn dry_run_fallback_does_not_serialize_remote_heads() -> Result<()> {
        let server = httpmock::MockServer::start_async().await;
        let query = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST).path("/v8/artifacts");
                then.status(404);
            })
            .await;
        // More keys than the concurrency limit exercises refilling the buffer.
        // Distinct metadata and staggered responses expose result reordering.
        let keys: Vec<_> = (0..40).map(|index| format!("key-{index}")).collect();
        let mut heads = Vec::new();
        for (index, key) in keys.iter().enumerate() {
            let head = server
                .mock_async(|when, then| {
                    when.method(httpmock::Method::HEAD)
                        .path(format!("/v8/artifacts/{key}"));
                    then.status(if index % 7 == 0 { 404 } else { 200 })
                        .header("x-artifact-duration", (index + 1).to_string())
                        .header("x-artifact-sha", format!("sha-{index}"))
                        .header("x-artifact-dirty-hash", format!("dirty-{index}"))
                        .delay(Duration::from_millis(20 * (16 - index % 16) as u64));
                })
                .await;
            heads.push(head);
        }
        let root = tempdir()?;
        let root = AbsoluteSystemPathBuf::try_from(root.path())?;
        let opts = CacheOpts {
            cache_dir: ".turbo/cache".into(),
            cache: CacheConfig::remote_only(),
            workers: 1,
            remote_cache_opts: None,
            cache_max_age: None,
            cache_max_size: None,
        };
        let cache = AsyncCache::new(
            &opts,
            &root,
            Some(RemoteCache {
                client: APIClient::new(server.base_url(), None, None, "2.0.0", false)?,
                session: ApiSession::new(
                    APIAuth {
                        team_id: None,
                        team_slug: None,
                        token: Credential::from("test-token"),
                    },
                    Arc::new(StaticCredentialProvider),
                ),
            }),
            None,
        )?;

        let hits = tokio::time::timeout(
            Duration::from_secs(3),
            try_join_all(keys.iter().map(|key| cache.dry_run_exists(key))),
        )
        .await??;
        assert_eq!(hits.len(), keys.len());
        for (index, hit) in hits.into_iter().enumerate() {
            let expected = (index % 7 != 0).then(|| CacheHitMetadata {
                source: CacheSource::Remote,
                time_saved: (index + 1) as u64,
                sha: Some(format!("sha-{index}")),
                dirty_hash: Some(format!("dirty-{index}")),
            });
            assert_eq!(hit, expected, "incorrect result for {}", keys[index]);
        }
        // Batch collection may split on a busy runner; every key must still
        // receive exactly one fallback HEAD.
        assert!(query.calls_async().await >= 1);
        for head in heads {
            head.assert_calls_async(1).await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn dry_run_batch_preserves_remote_metadata_and_misses() -> Result<()> {
        use turborepo_api_client::{Bytes, CacheClient};

        let port = turborepo_vercel_api_mock::request_open_port().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(start_test_server(port, Some(ready_tx)));
        tokio::time::timeout(Duration::from_secs(5), ready_rx).await??;
        let root = tempdir()?;
        let root = AbsoluteSystemPathBuf::try_from(root.path())?;
        let opts = CacheOpts {
            cache_dir: ".turbo/cache".into(),
            cache: CacheConfig::remote_only(),
            workers: 1,
            remote_cache_opts: None,
            cache_max_age: None,
            cache_max_size: None,
        };
        let client = APIClient::new(
            format!("http://localhost:{port}"),
            None,
            None,
            "2.0.0",
            false,
        )?;
        let token = Credential::from("test-token");
        client
            .put_artifact(
                "hit",
                tokio_stream::once(Ok(Bytes::from_static(b"data"))),
                4,
                123,
                None,
                &token,
                None,
                None,
                Some("abc"),
                Some("dirty"),
            )
            .await?;
        let cache = AsyncCache::new(
            &opts,
            &root,
            Some(RemoteCache {
                client,
                session: ApiSession::new(
                    APIAuth {
                        team_id: None,
                        team_slug: None,
                        token,
                    },
                    Arc::new(StaticCredentialProvider),
                ),
            }),
            None,
        )?;
        let (hit, miss) = tokio::join!(cache.dry_run_exists("hit"), cache.dry_run_exists("miss"));
        assert_eq!(
            hit?,
            Some(CacheHitMetadata {
                source: CacheSource::Remote,
                time_saved: 123,
                sha: Some("abc".into()),
                dirty_hash: Some("dirty".into()),
            })
        );
        assert_eq!(miss?, None);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn test_async_cache() -> Result<()> {
        let port = turborepo_vercel_api_mock::request_open_port().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(start_test_server(port, Some(ready_tx)));

        // Wait for server to be ready
        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .map_err(|_| anyhow::anyhow!("Test server failed to start"))??;

        try_join_all(get_test_cases().into_iter().map(|test_case| async move {
            round_trip_test_with_both_caches(&test_case, port).await?;
            round_trip_test_without_remote_cache(&test_case).await?;
            round_trip_test_without_fs(&test_case, port).await
        }))
        .await?;

        handle.abort();
        Ok(())
    }

    async fn round_trip_test_without_fs(test_case: &TestCase, port: u16) -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        test_case.initialize(&repo_root_path)?;

        let hash = format!("{}-no-fs", test_case.hash);

        let opts = CacheOpts {
            cache_dir: Utf8PathBuf::from(".turbo/cache"),
            cache: CacheConfig {
                local: CacheActions {
                    read: false,
                    write: false,
                },
                remote: CacheActions {
                    read: true,
                    write: true,
                },
            },
            workers: 10,
            remote_cache_opts: Some(RemoteCacheOpts {
                signature: false,
                enforce_signature_key_length: false,
            }),
            cache_max_age: None,
            cache_max_size: None,
        };

        let api_client = APIClient::new(
            format!("http://localhost:{port}"),
            Some(Duration::from_secs(200)),
            None,
            "2.0.0",
            true,
        )?;
        let api_auth = APIAuth {
            team_id: Some("my-team-id".to_string()),
            token: Credential::from("my-token".to_string()),
            team_slug: None,
        };
        let async_cache = AsyncCache::new(
            &opts,
            &repo_root_path,
            Some(RemoteCache {
                client: api_client,
                session: ApiSession::new(api_auth, Arc::new(StaticCredentialProvider)),
            }),
            None,
        )?;

        // Ensure that the cache is empty
        let response = async_cache.exists(&hash).await;

        assert_matches!(response, Ok(None));

        // Add test case
        async_cache
            .put(
                repo_root_path.clone(),
                hash.clone(),
                test_case
                    .files
                    .iter()
                    .map(|f| f.path().to_owned())
                    .collect(),
                test_case.duration,
                None,
                None,
            )
            .await
            .unwrap();

        // Wait for async cache to process
        async_cache.wait().await.unwrap();

        let fs_cache_path =
            repo_root_path.join_components(&[".turbo", "cache", &format!("{hash}.tar.zst")]);

        // Confirm that fs cache file does *not* exist
        assert!(!fs_cache_path.exists());

        let response = async_cache.exists(&hash).await?;

        // Confirm that we fetch from remote cache and not local.
        assert_eq!(
            response,
            Some(CacheHitMetadata {
                source: CacheSource::Remote,
                time_saved: test_case.duration,
                sha: None,
                dirty_hash: None,
            })
        );

        async_cache.shutdown().await.unwrap();
        assert!(
            async_cache.shutdown().await.is_err(),
            "second shutdown should error"
        );

        Ok(())
    }

    async fn round_trip_test_without_remote_cache(test_case: &TestCase) -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        test_case.initialize(&repo_root_path)?;

        let hash = format!("{}-no-remote", test_case.hash);

        let opts = CacheOpts {
            cache_dir: Utf8PathBuf::from(".turbo/cache"),
            cache: CacheConfig {
                local: CacheActions {
                    read: true,
                    write: true,
                },
                remote: CacheActions {
                    read: false,
                    write: false,
                },
            },
            workers: 10,
            remote_cache_opts: Some(RemoteCacheOpts {
                signature: false,
                enforce_signature_key_length: false,
            }),
            cache_max_age: None,
            cache_max_size: None,
        };

        let async_cache = AsyncCache::new(&opts, &repo_root_path, None, None)?;

        // Ensure that the cache is empty
        let response = async_cache.exists(&hash).await;

        assert_matches!(response, Ok(None));

        // Add test case
        async_cache
            .put(
                repo_root_path.clone(),
                hash.clone(),
                test_case
                    .files
                    .iter()
                    .map(|f| f.path().to_owned())
                    .collect(),
                test_case.duration,
                None,
                None,
            )
            .await
            .unwrap();

        // Wait for async cache to process
        async_cache.wait().await.unwrap();

        let fs_cache_path =
            repo_root_path.join_components(&[".turbo", "cache", &format!("{hash}.tar.zst")]);

        // Confirm that fs cache file exists
        assert!(fs_cache_path.exists());

        let response = async_cache.exists(&hash).await?;

        // Confirm that we fetch from local cache first.
        assert_eq!(
            response,
            Some(CacheHitMetadata {
                source: CacheSource::Local,
                time_saved: test_case.duration,
                sha: None,
                dirty_hash: None,
            })
        );

        // Remove fs cache file
        fs_cache_path.remove_file()?;

        let response = async_cache.exists(&hash).await?;

        // Confirm that we get a cache miss
        assert!(response.is_none());

        async_cache.shutdown().await.unwrap();
        assert!(
            async_cache.shutdown().await.is_err(),
            "second shutdown should error"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_local_only_cache_does_not_require_api_client() -> Result<()> {
        let test_case = get_test_cases().into_iter().next().unwrap();
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        test_case.initialize(&repo_root_path)?;

        let hash = format!("{}-local-only", test_case.hash);
        let opts = CacheOpts {
            cache_dir: Utf8PathBuf::from(".turbo/cache"),
            cache: CacheConfig {
                local: CacheActions {
                    read: true,
                    write: true,
                },
                remote: CacheActions {
                    read: false,
                    write: false,
                },
            },
            workers: 1,
            remote_cache_opts: Some(RemoteCacheOpts {
                signature: false,
                enforce_signature_key_length: false,
            }),
            cache_max_age: None,
            cache_max_size: None,
        };

        let async_cache = AsyncCache::new(&opts, &repo_root_path, None, None)?;

        assert_matches!(async_cache.exists(&hash).await, Ok(None));

        async_cache
            .put(
                repo_root_path.clone(),
                hash.clone(),
                test_case
                    .files
                    .iter()
                    .map(|f| f.path().to_owned())
                    .collect(),
                test_case.duration,
                None,
                None,
            )
            .await?;

        async_cache.wait().await?;

        assert_eq!(
            async_cache.exists(&hash).await?,
            Some(CacheHitMetadata {
                source: CacheSource::Local,
                time_saved: test_case.duration,
                sha: None,
                dirty_hash: None,
            })
        );

        async_cache.shutdown().await?;

        Ok(())
    }

    async fn round_trip_test_with_both_caches(test_case: &TestCase, port: u16) -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        test_case.initialize(&repo_root_path)?;

        let hash = format!("{}-both", test_case.hash);

        let opts = CacheOpts {
            cache_dir: Utf8PathBuf::from(".turbo/cache"),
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
            workers: 10,
            remote_cache_opts: Some(RemoteCacheOpts {
                signature: false,
                enforce_signature_key_length: false,
            }),
            cache_max_age: None,
            cache_max_size: None,
        };

        let api_client = APIClient::new(
            format!("http://localhost:{port}"),
            Some(Duration::from_secs(200)),
            None,
            "2.0.0",
            true,
        )?;
        let api_auth = APIAuth {
            team_id: Some("my-team-id".to_string()),
            token: Credential::from("my-token".to_string()),
            team_slug: None,
        };
        let async_cache = AsyncCache::new(
            &opts,
            &repo_root_path,
            Some(RemoteCache {
                client: api_client,
                session: ApiSession::new(api_auth, Arc::new(StaticCredentialProvider)),
            }),
            None,
        )?;

        // Ensure that the cache is empty
        let response = async_cache.exists(&hash).await;

        assert_matches!(response, Ok(None));

        // Add test case
        async_cache
            .put(
                repo_root_path.clone(),
                hash.clone(),
                test_case
                    .files
                    .iter()
                    .map(|f| f.path().to_owned())
                    .collect(),
                test_case.duration,
                None,
                None,
            )
            .await
            .unwrap();

        // Wait for async cache to process
        async_cache.wait().await.unwrap();

        let fs_cache_path =
            repo_root_path.join_components(&[".turbo", "cache", &format!("{hash}.tar.zst")]);

        // Confirm that fs cache file exists
        assert!(fs_cache_path.exists());

        let response = async_cache.exists(&hash).await?;

        // Confirm that we fetch from local cache first.
        assert_eq!(
            response,
            Some(CacheHitMetadata {
                source: CacheSource::Local,
                time_saved: test_case.duration,
                sha: None,
                dirty_hash: None,
            })
        );

        // Remove fs cache file
        fs_cache_path.remove_file()?;

        let response = async_cache.exists(&hash).await?;

        // Confirm that we still can fetch from remote cache
        assert_eq!(
            response,
            Some(CacheHitMetadata {
                source: CacheSource::Remote,
                time_saved: test_case.duration,
                sha: None,
                dirty_hash: None,
            })
        );

        async_cache.shutdown().await.unwrap();
        assert!(
            async_cache.shutdown().await.is_err(),
            "second shutdown should error"
        );

        Ok(())
    }
}
