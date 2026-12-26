#![allow(clippy::disallowed_methods)]

use std::{
    backtrace::Backtrace,
    collections::HashMap,
    io::{Seek, SeekFrom, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
};

use thiserror::Error;
use tracing::debug;
use turbopath::AbsoluteSystemPath;
#[cfg(test)]
use turbopath::AnchoredSystemPathBuf;
use turborepo_api_client::{APIAuth, APIClient, CacheClient, CredentialProvider, Response};
use turborepo_log::{CacheOutcome, RunEvent, RunEventSender};
use turborepo_secret::Credential;
use turborepo_vercel_api::ArtifactHeaders;

use crate::{
    CacheError, CacheHitMetadata, CacheOpts, CacheSource,
    artifact_body::{ARTIFACT_MEMORY_THRESHOLD, Artifact, ArtifactBody},
    cache_archive,
    signature_authentication::{ArtifactSignatureAuthenticator, SignatureError},
    store::{
        ArtifactStore, BatchExistsResult, StoreAvailability, StoreFuture, StoreGet,
        WriteFailureDisposition,
    },
    upload_progress::{UploadProgress, UploadProgressQuery},
};

/// Everything that can go wrong while talking to the remote cache: the request
/// itself, the response it answers with, the signature on the artifact, and the
/// archive that arrives in it.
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
    #[error("failed to contact remote cache: {0}")]
    ApiClient(Box<turborepo_api_client::Error>, #[backtrace] Backtrace),
    #[error(
        "artifact verification failed: Downloaded artifact is missing required {} header",
        ArtifactHeaders::TAG
    )]
    ArtifactTagMissing(#[backtrace] Backtrace),
    #[error("invalid artifact verification tag")]
    InvalidTag(#[backtrace] Backtrace),
    #[error("the cache artifact for {0} was too large to upload within the timeout")]
    Timeout(String),
    #[error("could not connect to the cache")]
    Connect,
    #[error("artifact signature error")]
    Signature(#[from] SignatureError, #[backtrace] Backtrace),
    #[error("invalid duration")]
    InvalidDuration(#[backtrace] Backtrace),
    #[error("Insufficient permissions to write to remote cache. Please verify that your role has write access for Remote Cache Artifact at https://vercel.com/docs/accounts/team-members-and-roles/access-roles/team-level-roles?resource=Remote+Cache+Artifact")]
    ForbiddenRemoteCacheWrite,
    #[error("Remote artifact cache is temporarily unavailable; retry after the outage cooldown")]
    RemoteCacheUnavailable,
    #[error("blocking cache archive task failed to complete: {0}")]
    BlockingTask(#[from] tokio::task::JoinError),
    #[error(transparent)]
    Archive(#[from] cache_archive::Error),
}

impl Error {
    /// Whether the remote cache itself is unavailable, as opposed to refusing
    /// this particular request. The outage breaker opens only on these.
    ///
    /// Exhaustive on purpose: a new failure has to be classified here.
    pub(crate) fn is_outage(&self) -> bool {
        match self {
            Error::Connect | Error::Timeout(_) => true,
            Error::ApiClient(err, _) => err.is_outage(),
            Error::IO { .. }
            | Error::ArtifactTagMissing(_)
            | Error::InvalidTag(_)
            | Error::Signature(_, _)
            | Error::InvalidDuration(_)
            | Error::ForbiddenRemoteCacheWrite
            | Error::RemoteCacheUnavailable
            | Error::BlockingTask(_)
            | Error::Archive(_) => false,
        }
    }
}

impl From<turborepo_api_client::Error> for Error {
    fn from(value: turborepo_api_client::Error) -> Self {
        Error::ApiClient(Box::new(value), Backtrace::capture())
    }
}

pub type UploadMap = HashMap<String, UploadProgressQuery<10, 100>>;

const WRITE_FORBIDDEN_MESSAGE: &str = "Remote cache rejected an upload with 403 and write access \
                                       could not be restored; skipping uploads for this run \
                                       (remote cache reads remain enabled)";

/// Why uploads were disabled for the rest of the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WritesDisabledReason {
    /// The status endpoint reported a read-only token. This is the intended
    /// experience for such tokens, so it is not a warning.
    ReadOnly,
    /// An upload was still forbidden after token recovery.
    Forbidden,
}

impl WritesDisabledReason {
    fn warning(self) -> Option<&'static str> {
        match self {
            WritesDisabledReason::ReadOnly => None,
            WritesDisabledReason::Forbidden => Some(WRITE_FORBIDDEN_MESSAGE),
        }
    }

    fn state_code(self) -> u8 {
        match self {
            WritesDisabledReason::ReadOnly => RemoteAvailability::READ_ONLY_TOKEN,
            WritesDisabledReason::Forbidden => RemoteAvailability::READ_ONLY_FORBIDDEN,
        }
    }
}

struct RemoteAvailability(AtomicU8);

impl RemoteAvailability {
    const READ_WRITE: u8 = 0;
    const READ_ONLY_TOKEN: u8 = 1;
    const READ_ONLY_FORBIDDEN: u8 = 2;
    const DISABLED: u8 = 3;

    fn new() -> Self {
        Self(AtomicU8::new(Self::READ_WRITE))
    }

    fn get(&self) -> StoreAvailability {
        match self.0.load(Ordering::Acquire) {
            Self::READ_WRITE => StoreAvailability::ReadWrite,
            Self::READ_ONLY_TOKEN | Self::READ_ONLY_FORBIDDEN => StoreAvailability::ReadOnly,
            _ => StoreAvailability::Disabled,
        }
    }

    fn disable_writes(&self, reason: WritesDisabledReason) -> bool {
        self.0
            .compare_exchange(
                Self::READ_WRITE,
                reason.state_code(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn disable_all(&self) -> bool {
        self.0.swap(Self::DISABLED, Ordering::AcqRel) != Self::DISABLED
    }

    #[cfg(test)]
    fn writes_disabled_reason(&self) -> Option<WritesDisabledReason> {
        match self.0.load(Ordering::Acquire) {
            Self::READ_ONLY_TOKEN => Some(WritesDisabledReason::ReadOnly),
            Self::READ_ONLY_FORBIDDEN => Some(WritesDisabledReason::Forbidden),
            _ => None,
        }
    }
}

/// Whether a remote cache operation reads or writes artifacts. A 403 that
/// survives token recovery disables only the matching access for the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoteAccess {
    Read,
    Write,
}

/// A downloaded artifact whose signature (if any) has been verified but which
/// has not been restored yet.
struct DownloadedArtifact {
    duration: u64,
    sha: Option<String>,
    dirty_hash: Option<String>,
    body: ArtifactBody,
}

type DownloadResult = Result<Option<DownloadedArtifact>, Error>;

/// The largest compressed artifact body a download stores. Bodies arrive
/// unverified, so this bounds how much temporary storage a cache responder can
/// consume. Past the limit the download is a cache miss.
const MAX_ARTIFACT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// A download queued ahead of the task that will restore it.
struct PrefetchSlot {
    // Claimed by whichever side starts the download first: the prefetcher or
    // the task's own fetch. The other side never requests the artifact.
    claimed: Arc<AtomicBool>,
    // The permit travels with the result so a finished download keeps
    // counting against the prefetch limit until its task takes it.
    result: tokio::sync::oneshot::Receiver<(DownloadResult, tokio::sync::OwnedSemaphorePermit)>,
}

fn replace_api_auth_token(api_auth: &mut APIAuth, token: Credential) -> bool {
    if api_auth.token == token {
        return false;
    }

    api_auth.token = token;
    true
}

pub(crate) struct HTTPCache {
    client: APIClient,
    signer_verifier: Option<ArtifactSignatureAuthenticator>,
    api_auth: Arc<Mutex<APIAuth>>,
    credential_provider: Arc<dyn CredentialProvider>,
    recovery_lock: tokio::sync::Mutex<()>,
    availability: RemoteAvailability,
    outage_breaker: crate::outage_breaker::OutageBreaker,
    run_events: Option<RunEventSender>,
    uploads: Arc<Mutex<UploadMap>>,
    prefetched: Mutex<HashMap<String, PrefetchSlot>>,
}

impl HTTPCache {
    #[tracing::instrument(skip_all)]
    pub(crate) fn new(
        client: APIClient,
        opts: &CacheOpts,
        api_auth: APIAuth,
        credential_provider: Arc<dyn CredentialProvider>,
        run_events: Option<RunEventSender>,
    ) -> Result<HTTPCache, Error> {
        let remote_cache_opts = opts.remote_cache_opts.as_ref();
        let wants_signature = remote_cache_opts.is_some_and(|o| o.signature);
        let enforce_key_length =
            remote_cache_opts.is_some_and(|o| o.enforce_signature_key_length());

        let signer_verifier = if wants_signature {
            let authenticator = ArtifactSignatureAuthenticator::from_env(
                api_auth
                    .team_id
                    .as_deref()
                    .unwrap_or_default()
                    .as_bytes()
                    .to_vec(),
            );

            if let Err(e) = authenticator.validate_key_length()
                && matches!(e, SignatureError::SignatureKeyTooShort { .. })
            {
                if enforce_key_length {
                    return Err(e.into());
                }
                turborepo_log::warn(
                    turborepo_log::Source::turbo(turborepo_log::Subsystem::Cache),
                    format!(
                        "{e} This will become a fatal error in the next major version of \
                         Turborepo. Enable `futureFlags.longerSignatureKey` in turbo.json to \
                         enforce this now."
                    ),
                )
                .emit();
            }

            Some(authenticator)
        } else {
            None
        };

        Ok(HTTPCache {
            client,
            signer_verifier,
            uploads: Arc::new(Mutex::new(HashMap::new())),
            api_auth: Arc::new(Mutex::new(api_auth)),
            credential_provider,
            recovery_lock: tokio::sync::Mutex::new(()),
            availability: RemoteAvailability::new(),
            outage_breaker: Default::default(),
            run_events,
            prefetched: Mutex::new(HashMap::new()),
        })
    }

    #[cfg(test)]
    pub(crate) fn trip_outage_for_test(&self) {
        for _ in 0..3 {
            self.outage_breaker
                .enter()
                .unwrap()
                .finish(&Err(&Error::Connect));
        }
    }

    pub(crate) fn availability(&self) -> StoreAvailability {
        self.availability.get()
    }

    pub(crate) fn is_disabled(&self) -> bool {
        self.availability() == StoreAvailability::Disabled
    }

    pub(crate) fn disable_after_forbidden(&self) -> bool {
        let first = self.availability.disable_all();
        if first {
            turborepo_log::warn(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Cache),
                "Remote cache returned 403 for a read and access could not be restored; disabling \
                 remote cache reads and uploads for this run",
            )
            .emit();
        }
        first
    }

    fn disable_after_cache_disabled(&self) -> bool {
        let first = self.availability.disable_all();
        if first {
            turborepo_log::warn(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Cache),
                "remote cache is disabled; skipping remote cache for this run",
            )
            .emit();
        }
        first
    }

    /// Whether uploads are skipped, either because the whole remote cache is
    /// disabled or because only writes are.
    pub(crate) fn uploads_disabled(&self) -> bool {
        !self.availability().can_write()
    }

    /// Silently skips uploads for the rest of the run while keeping remote
    /// reads, because the token is read-only.
    pub(crate) fn disable_writes_read_only(&self) -> bool {
        self.disable_writes(WritesDisabledReason::ReadOnly)
    }

    fn disable_writes(&self, reason: WritesDisabledReason) -> bool {
        let first = self.availability.disable_writes(reason);
        if first {
            debug!("skipping remote cache uploads for this run: {reason:?}");
            if let Some(warning) = reason.warning() {
                turborepo_log::warn(
                    turborepo_log::Source::turbo(turborepo_log::Subsystem::Cache),
                    warning,
                )
                .emit();
            }
        }
        first
    }

    fn disable_after_forbidden_for(&self, access: RemoteAccess) {
        match access {
            RemoteAccess::Read => {
                self.disable_after_forbidden();
            }
            RemoteAccess::Write => {
                self.disable_writes(WritesDisabledReason::Forbidden);
            }
        }
    }

    fn is_disabled_for(&self, access: RemoteAccess) -> bool {
        match access {
            RemoteAccess::Read => self.is_disabled(),
            RemoteAccess::Write => self.uploads_disabled(),
        }
    }

    /// Only one operation may recover a rejected token. Waiters whose request
    /// used that token retry with the replacement instead of recovering again.
    async fn try_refresh_token(&self, access: RemoteAccess, rejected_token: &Credential) -> bool {
        let _recovery_guard = self.recovery_lock.lock().await;
        if self.is_disabled_for(access) {
            return false;
        }

        // Drop the std mutex guard before awaiting recovery.
        let current_token = {
            self.api_auth
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .token
                .clone()
        };
        if current_token != *rejected_token {
            return true;
        }

        let recovered = match self
            .credential_provider
            .recover_after_forbidden(&current_token)
            .await
        {
            Ok(Some(new_token)) => {
                let mut auth = self
                    .api_auth
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if replace_api_auth_token(&mut auth, new_token) {
                    debug!("Successfully recovered auth token for cache operations");
                    true
                } else {
                    debug!("Recovered auth token matched the current token; skipping retry");
                    false
                }
            }
            Ok(None) => {
                debug!("No replacement token available after forbidden response");
                false
            }
            Err(e) => {
                debug!("Failed to recover token after forbidden response: {e:?}");
                false
            }
        };
        if !recovered {
            self.disable_after_forbidden_for(access);
        }
        recovered
    }

    /// Helper method to execute a cache operation with automatic token refresh
    /// on 403 errors.
    async fn execute_with_token_refresh<T, F, Fut>(
        &self,
        access: RemoteAccess,
        hash: &str,
        operation: F,
    ) -> Result<T, Error>
    where
        F: Fn(APIAuth) -> Fut,
        Fut: std::future::Future<Output = Result<T, turborepo_api_client::Error>>,
    {
        if self.is_disabled_for(access) {
            return Err(Error::ForbiddenRemoteCacheWrite);
        }
        let permit = self
            .outage_breaker
            .enter()
            .ok_or(Error::RemoteCacheUnavailable)?;
        let result = self
            .execute_with_token_refresh_inner(access, hash, operation)
            .await;
        permit.finish(&result.as_ref().map(|_| ()));
        result
    }

    async fn execute_with_token_refresh_inner<T, F, Fut>(
        &self,
        access: RemoteAccess,
        hash: &str,
        operation: F,
    ) -> Result<T, Error>
    where
        F: Fn(APIAuth) -> Fut,
        Fut: std::future::Future<Output = Result<T, turborepo_api_client::Error>>,
    {
        if self.is_disabled_for(access) {
            return Err(Error::ForbiddenRemoteCacheWrite);
        }
        let api_auth = self
            .api_auth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let rejected_token = api_auth.token.clone();
        match operation(api_auth).await {
            Ok(result) => Ok(result),
            Err(err) if err.is_auth_rejection() => {
                if self.try_refresh_token(access, &rejected_token).await {
                    let refreshed_auth = self
                        .api_auth
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone();
                    match operation(refreshed_auth).await {
                        Err(err) if err.is_auth_rejection() => {
                            self.disable_after_forbidden_for(access);
                            Err(Error::ForbiddenRemoteCacheWrite)
                        }
                        Err(err @ turborepo_api_client::Error::CacheDisabled { .. }) => {
                            self.disable_after_cache_disabled();
                            Err(Self::convert_api_error(hash, err))
                        }
                        result => result.map_err(|err| Self::convert_api_error(hash, err)),
                    }
                } else {
                    self.disable_after_forbidden_for(access);
                    Err(Error::ForbiddenRemoteCacheWrite)
                }
            }
            Err(err @ turborepo_api_client::Error::CacheDisabled { .. }) => {
                self.disable_after_cache_disabled();
                Err(Self::convert_api_error(hash, err))
            }
            Err(e) => Err(Self::convert_api_error(hash, e)),
        }
    }

    #[cfg(test)]
    #[tracing::instrument(skip_all)]
    pub(crate) async fn put(
        &self,
        anchor: &AbsoluteSystemPath,
        hash: &str,
        files: &[AnchoredSystemPathBuf],
        duration: u64,
        sha: Option<&str>,
        dirty_hash: Option<&str>,
    ) -> Result<(), Error> {
        // Spool the compressed artifact: small artifacts stay in memory while
        // large ones roll to an anonymous temporary file, so retained memory
        // is bounded regardless of artifact size. Building it reads and
        // compresses every output file, so it runs on the blocking pool
        // rather than occupying a Tokio runtime worker.
        let anchor = anchor.to_owned();
        let files = files.to_vec();
        let artifact =
            tokio::task::spawn_blocking(move || Artifact::from_files(&anchor, &files)).await??;
        self.put_body(hash, artifact.body().clone(), duration, sha, dirty_hash)
            .await
    }

    /// Uploads an already-built archive. Shared with the local cache so a
    /// combined local+remote write builds and compresses the artifact exactly
    /// once.
    ///
    /// `sha` and `dirty_hash` are the Git state the entry records as its
    /// provenance, sent as the `x-artifact-*` headers. They arrive as data
    /// from the caller, which decides when they are worth waiting for.
    #[tracing::instrument(skip_all)]
    pub(crate) async fn put_body(
        &self,
        hash: &str,
        body: Arc<ArtifactBody>,
        duration: u64,
        sha: Option<&str>,
        dirty_hash: Option<&str>,
    ) -> Result<(), Error> {
        let body_len = body.len();

        let tag = self
            .signer_verifier
            .as_ref()
            .map(|signer| body.generate_tag(signer, hash))
            .transpose()?;

        let sha = sha.map(str::to_owned);
        let dirty_hash = dirty_hash.map(str::to_owned);

        tracing::debug!("uploading {}", hash);

        let tag_clone = tag.clone();
        let uploads_clone = self.uploads.clone();
        let sha_clone = sha.clone();
        let dirty_hash_clone = dirty_hash.clone();

        self.execute_with_token_refresh(RemoteAccess::Write, hash, |api_auth| {
            let client = &self.client;
            let tag_ref = tag_clone.as_deref();
            let body_ref = body.clone();
            let uploads_ref = uploads_clone.clone();
            let sha_ref = sha_clone.clone();
            let dirty_hash_ref = dirty_hash_clone.clone();

            async move {
                // Each attempt gets a fresh bounded stream over the same
                // spooled bytes, so retries send identical content.
                let stream = body_ref.stream()?;

                let (progress, query) = UploadProgress::<10, 100, _>::new(stream, Some(body_len));

                {
                    let mut uploads = uploads_ref
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    uploads.insert(hash.to_string(), query);
                }

                client
                    .put_artifact(
                        hash,
                        progress,
                        body_len,
                        duration,
                        tag_ref,
                        &api_auth.token,
                        api_auth.team_id.as_deref(),
                        api_auth.team_slug.as_deref(),
                        sha_ref.as_deref(),
                        dirty_hash_ref.as_deref(),
                    )
                    .await
            }
        })
        .await?;

        tracing::debug!("uploaded {}", hash);
        Ok(())
    }

    /// Query remote hits in one request; missing or invalid entries are left to
    /// the caller to resolve with the single-artifact endpoint.
    pub(crate) async fn batch_exists(
        &self,
        hashes: &[String],
    ) -> Result<HashMap<String, Option<CacheHitMetadata>>, Error> {
        let response = self
            .execute_with_token_refresh(RemoteAccess::Read, "batch", |api_auth| {
                let client = &self.client;
                async move {
                    client
                        .query_artifacts(
                            hashes,
                            &api_auth.token,
                            api_auth.team_id.as_deref(),
                            api_auth.team_slug.as_deref(),
                        )
                        .await
                }
            })
            .await?;
        Ok(response
            .into_iter()
            .map(|(hash, hit)| {
                let metadata = hit.map(|hit| CacheHitMetadata {
                    source: CacheSource::Remote,
                    time_saved: hit.task_duration_ms,
                    sha: hit.sha,
                    dirty_hash: hit.dirty_hash,
                });
                (hash, metadata)
            })
            .collect())
    }

    #[tracing::instrument(skip_all)]
    pub(crate) async fn exists(&self, hash: &str) -> Result<Option<CacheHitMetadata>, Error> {
        let response = self
            .execute_with_token_refresh(RemoteAccess::Read, hash, |api_auth| {
                let client = &self.client;
                async move {
                    client
                        .artifact_exists(
                            hash,
                            &api_auth.token,
                            api_auth.team_id.as_deref(),
                            api_auth.team_slug.as_deref(),
                        )
                        .await
                }
            })
            .await?;

        let Some(response) = response else {
            return Ok(None);
        };

        let duration = Self::get_duration_from_response(&response)?;
        let sha = Self::get_header_string(&response, ArtifactHeaders::SHA);
        let dirty_hash = Self::get_header_string(&response, ArtifactHeaders::DIRTY_HASH);

        Ok(Some(CacheHitMetadata {
            source: CacheSource::Remote,
            time_saved: duration,
            sha,
            dirty_hash,
        }))
    }

    fn get_header_string(response: &Response, name: &str) -> Option<String> {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
    }

    fn get_duration_from_response(response: &Response) -> Result<u64, Error> {
        if let Some(duration_value) = response.headers().get(ArtifactHeaders::DURATION_MS) {
            let duration = duration_value
                .to_str()
                .map_err(|_| Error::InvalidDuration(Backtrace::capture()))?;

            duration
                .parse::<u64>()
                .map_err(|_| Error::InvalidDuration(Backtrace::capture()))
        } else {
            Ok(0)
        }
    }

    fn emit_lookup(&self, outcome: CacheOutcome, hash: &str, duration: u64) {
        if let Some(run_events) = &self.run_events {
            run_events.emit(RunEvent::CacheLookup {
                hash: hash.to_string(),
                source: CacheSource::Remote,
                outcome,
                duration,
            });
        }
    }

    /// Fetches the artifact and restores its files below `anchor`.
    #[cfg(test)]
    #[tracing::instrument(skip_all)]
    pub(crate) async fn fetch(
        &self,
        anchor: &AbsoluteSystemPath,
        hash: &str,
    ) -> Result<Option<(CacheHitMetadata, Vec<AnchoredSystemPathBuf>)>, Error> {
        let Some(DownloadedArtifact {
            duration,
            sha,
            dirty_hash,
            body,
        }) = self.take_or_download(hash).await?
        else {
            self.emit_lookup(CacheOutcome::Miss, hash, 0);
            return Ok(None);
        };

        let body = Arc::new(body);
        let anchor = anchor.to_owned();
        let (files, _artifact) =
            tokio::task::spawn_blocking(move || body.restore(&anchor)).await??;

        self.emit_lookup(CacheOutcome::Hit, hash, duration);
        Ok(Some((
            CacheHitMetadata {
                source: CacheSource::Remote,
                time_saved: duration,
                sha,
                dirty_hash,
            },
            files,
        )))
    }

    /// Starts downloading `hashes` in the background, in order, skipping those
    /// for which `skip` returns true. At most `concurrency` downloads are in
    /// flight, the same as tasks fetching for themselves, and at most
    /// `2 * concurrency` are in flight or finished but not yet taken by their
    /// task, which bounds how far ahead (and how much memory) the prefetch
    /// runs. Nothing is restored or recorded here: each artifact is still
    /// restored, and its hit or miss logged, only when its task fetches it, so
    /// this just moves the network round trip ahead of the task. Each hash is
    /// requested at most once; if a task fetches before its download has
    /// started, the task downloads it itself and the prefetcher skips it.
    pub(crate) fn prefetch(
        self: &Arc<Self>,
        hashes: Vec<String>,
        concurrency: usize,
        skip: impl Fn(&str) -> bool + Send + 'static,
    ) {
        let mut queued = Vec::with_capacity(hashes.len());
        {
            let mut slots = self
                .prefetched
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for hash in hashes {
                if slots.contains_key(&hash) {
                    continue;
                }
                let (sender, result) = tokio::sync::oneshot::channel();
                let claimed = Arc::new(AtomicBool::new(false));
                slots.insert(
                    hash.clone(),
                    PrefetchSlot {
                        claimed: claimed.clone(),
                        result,
                    },
                );
                queued.push((hash, claimed, sender));
            }
        }
        if queued.is_empty() {
            return;
        }

        let cache = self.clone();
        tokio::spawn(async move {
            let concurrency = concurrency.max(1);
            let lookahead = Arc::new(tokio::sync::Semaphore::new(concurrency * 2));
            let in_flight = Arc::new(tokio::sync::Semaphore::new(concurrency));
            for (hash, claimed, sender) in queued {
                let Ok(permit) = lookahead.clone().acquire_owned().await else {
                    return;
                };
                let Ok(in_flight_permit) = in_flight.clone().acquire_owned().await else {
                    return;
                };
                // Dropping a sender without claiming its slot makes the
                // task's own fetch download the artifact, as if there were no
                // prefetch.
                if cache.is_disabled() {
                    return;
                }
                if skip(&hash) || claimed.swap(true, Ordering::AcqRel) {
                    continue;
                }
                let cache = cache.clone();
                tokio::spawn(async move {
                    let downloaded = cache.download(&hash, MAX_ARTIFACT_BYTES).await;
                    drop(in_flight_permit);
                    let _ = sender.send((downloaded, permit));
                });
            }
        });
    }

    /// Returns this hash's prefetched download, waiting for it if it is in
    /// flight, or downloads it now if no prefetch has started it.
    async fn take_or_download(&self, hash: &str) -> DownloadResult {
        let slot = self
            .prefetched
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(hash);
        if let Some(PrefetchSlot { claimed, result }) = slot
            && claimed.swap(true, Ordering::AcqRel)
            && let Ok((downloaded, _permit)) = result.await
        {
            return downloaded;
        }
        // Boxed so this doesn't deepen the (already deep) future type of the
        // task executor that awaits it.
        Box::pin(self.download(hash, MAX_ARTIFACT_BYTES)).await
    }

    /// Downloads an artifact into a spool and verifies its signature, without
    /// restoring it. Returns `Ok(None)` when the remote cache doesn't have it,
    /// or when the body is larger than `max_artifact_bytes`.
    #[tracing::instrument(skip_all)]
    async fn download(&self, hash: &str, max_artifact_bytes: u64) -> DownloadResult {
        let response = self
            .execute_with_token_refresh(RemoteAccess::Read, hash, |api_auth| {
                let client = &self.client;
                async move {
                    client
                        .fetch_artifact(
                            hash,
                            &api_auth.token,
                            api_auth.team_id.as_deref(),
                            api_auth.team_slug.as_deref(),
                        )
                        .await
                }
            })
            .await?;

        let Some(response) = response else {
            return Ok(None);
        };

        let duration = Self::get_duration_from_response(&response)?;
        let sha = Self::get_header_string(&response, ArtifactHeaders::SHA);
        let dirty_hash = Self::get_header_string(&response, ArtifactHeaders::DIRTY_HASH);

        let expected_tag = if self.signer_verifier.is_some() {
            let tag = response
                .headers()
                .get(ArtifactHeaders::TAG)
                .ok_or(Error::ArtifactTagMissing(Backtrace::capture()))?;

            Some(
                tag.to_str()
                    .map_err(|_| Error::InvalidTag(Backtrace::capture()))?
                    .to_string(),
            )
        } else {
            None
        };

        // Stream the response into a spool instead of collecting the whole
        // body in memory. Small artifacts stay in memory; large ones roll to
        // an anonymous temporary file that is cleaned up on drop. When the
        // Content-Length is known (the common case) the signature is computed
        // incrementally as chunks arrive.
        let declared_len = response.content_length();
        if let Some(len) = declared_len
            && len > max_artifact_bytes
        {
            return Self::oversized_artifact_miss(hash, max_artifact_bytes);
        }
        let mut streaming_tag = match (&self.signer_verifier, declared_len) {
            (Some(signer), Some(len)) => Some(signer.start_streaming_tag(hash.as_bytes(), len)?),
            _ => None,
        };
        let mut spool = tempfile::spooled_tempfile(ARTIFACT_MEMORY_THRESHOLD);
        let mut body_len: u64 = 0;
        {
            use tokio_stream::StreamExt;
            let mut body_stream = response.bytes_stream();
            while let Some(chunk) = body_stream.next().await {
                let chunk = chunk.map_err(|e| {
                    Error::ApiClient(
                        Box::new(turborepo_api_client::Error::ReqwestError(e)),
                        Backtrace::capture(),
                    )
                })?;
                body_len = body_len.saturating_add(chunk.len() as u64);
                if body_len > max_artifact_bytes {
                    return Self::oversized_artifact_miss(hash, max_artifact_bytes);
                }
                if let Some(tag) = &mut streaming_tag {
                    tag.update(&chunk);
                }
                spool
                    .write_all(&chunk)
                    .map_err(|source| crate::http::Error::IO {
                        operation: "download",
                        source,
                        backtrace: std::backtrace::Backtrace::capture(),
                    })?;
            }
        }

        // Verify the signature before any extraction; a rejected artifact is
        // dropped with the spool and nothing is restored.
        if let (Some(signer_verifier), Some(expected_tag)) = (&self.signer_verifier, &expected_tag)
        {
            let is_valid = match streaming_tag {
                Some(tag) => tag.verify(expected_tag)?,
                // The body length was not known up front, so verify from the
                // spooled bytes now that the total is known.
                None => {
                    spool
                        .seek(SeekFrom::Start(0))
                        .map_err(|source| crate::http::Error::IO {
                            operation: "download",
                            source,
                            backtrace: std::backtrace::Backtrace::capture(),
                        })?;
                    signer_verifier.validate_reader(
                        hash.as_bytes(),
                        &mut spool,
                        body_len,
                        expected_tag,
                    )?
                }
            };

            if !is_valid {
                return Err(Error::InvalidTag(Backtrace::capture()));
            }
        }

        spool
            .seek(SeekFrom::Start(0))
            .map_err(|source| crate::http::Error::IO {
                operation: "download",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        let body = ArtifactBody::from_spool(spool).map_err(|source| crate::http::Error::IO {
            operation: "download",
            source,
            backtrace: std::backtrace::Backtrace::capture(),
        })?;
        Ok(Some(DownloadedArtifact {
            duration,
            sha,
            dirty_hash,
            body,
        }))
    }

    fn oversized_artifact_miss(hash: &str, max_artifact_bytes: u64) -> DownloadResult {
        turborepo_log::warn(
            turborepo_log::Source::turbo(turborepo_log::Subsystem::Cache),
            format!(
                "Remote cache offered an artifact over the {max_artifact_bytes} byte limit for \
                 {hash}; treating it as a cache miss"
            ),
        )
        .emit();
        Ok(None)
    }

    pub(crate) fn requests(&self) -> Arc<Mutex<UploadMap>> {
        self.uploads.clone()
    }

    fn convert_api_error(hash: &str, err: turborepo_api_client::Error) -> Error {
        match err {
            turborepo_api_client::Error::ReqwestError(e) if e.is_timeout() => {
                Error::Timeout(hash.to_string())
            }
            turborepo_api_client::Error::ReqwestError(e) if e.is_connect() => Error::Connect,
            err if err.is_auth_rejection() => Error::ForbiddenRemoteCacheWrite,
            e => e.into(),
        }
    }
}

impl ArtifactStore for HTTPCache {
    fn name(&self) -> &'static str {
        "remote"
    }

    fn availability(&self) -> StoreAvailability {
        self.availability()
    }

    fn exists<'a>(
        &'a self,
        key: &'a str,
    ) -> StoreFuture<'a, Result<Option<CacheHitMetadata>, CacheError>> {
        Box::pin(async move { self.exists(key).await.map_err(CacheError::from) })
    }

    fn supports_batch_exists(&self) -> bool {
        true
    }

    fn batch_exists<'a>(
        &'a self,
        keys: &'a [String],
    ) -> StoreFuture<'a, Option<BatchExistsResult>> {
        Box::pin(async move { Some(self.batch_exists(keys).await.map_err(CacheError::from)) })
    }

    fn get<'a>(
        &'a self,
        _anchor: &'a AbsoluteSystemPath,
        key: &'a str,
        _remap: &'a crate::ArchivePathRemap,
    ) -> StoreFuture<'a, Result<Option<StoreGet>, CacheError>> {
        Box::pin(async move {
            let Some(DownloadedArtifact {
                duration,
                sha,
                dirty_hash,
                body,
            }) = self.take_or_download(key).await?
            else {
                self.emit_lookup(CacheOutcome::Miss, key, 0);
                return Ok(None);
            };
            Ok(Some(StoreGet::Archive {
                metadata: CacheHitMetadata {
                    source: CacheSource::Remote,
                    time_saved: duration,
                    sha,
                    dirty_hash,
                },
                body: Arc::new(body),
                previous_manifest: None,
            }))
        })
    }

    fn on_archive_restored(&self, key: &str, _artifact: &Artifact, metadata: &CacheHitMetadata) {
        self.emit_lookup(CacheOutcome::Hit, key, metadata.time_saved);
    }

    fn put<'a>(
        &'a self,
        key: &'a str,
        artifact: &'a Arc<Artifact>,
        duration: u64,
        sha: Option<&'a str>,
        dirty_hash: Option<&'a str>,
    ) -> StoreFuture<'a, Result<(), CacheError>> {
        let body = artifact.body().clone();
        Box::pin(async move {
            self.put_body(key, body, duration, sha, dirty_hash)
                .await
                .map_err(CacheError::from)
        })
    }

    fn classify_write_error(&self, err: &CacheError) -> WriteFailureDisposition {
        match err {
            CacheError::Remote(Error::ApiClient(
                box turborepo_api_client::Error::CacheDisabled { .. },
                ..,
            )) => WriteFailureDisposition::Absorb,
            CacheError::Remote(Error::ForbiddenRemoteCacheWrite)
                if !self.availability().can_write() =>
            {
                WriteFailureDisposition::Absorb
            }
            CacheError::Remote(Error::RemoteCacheUnavailable) => {
                WriteFailureDisposition::AbsorbIfOtherStoreSucceeded
            }
            _ => WriteFailureDisposition::Report,
        }
    }
}

#[cfg(test)]
mod test {
    use std::{backtrace::Backtrace, sync::Arc, time::Duration};

    use anyhow::Result;
    use futures::future::try_join_all;
    use insta::assert_snapshot;
    use tempfile::tempdir;
    use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
    use turborepo_analytics::{AnalyticsSink, start_analytics};
    use turborepo_api_client::{
        APIClient, CredentialProvider, CredentialRecoveryFuture, StaticCredentialProvider,
        analytics,
    };
    use turborepo_log::{Logger, RunEventSender};
    use turborepo_secret::Credential;
    use turborepo_vercel_api_mock::start_test_server;

    use crate::{
        CacheOpts, CacheSource,
        http::{APIAuth, HTTPCache},
        signature_authentication::{ArtifactSignatureAuthenticator, SignatureError},
        test_cases::{TestCase, get_test_cases, validate_analytics},
    };

    fn log_collector() -> &'static std::sync::Arc<turborepo_log::sinks::collector::CollectorSink> {
        use std::sync::OnceLock;

        use turborepo_log::sinks::collector::CollectorSink;

        static COLLECTOR: OnceLock<std::sync::Arc<CollectorSink>> = OnceLock::new();
        COLLECTOR.get_or_init(|| {
            let collector = std::sync::Arc::new(CollectorSink::new());
            let _ = turborepo_log::init(turborepo_log::Logger::new(vec![Box::new(
                collector.clone(),
            )]));
            collector
        })
    }

    #[test]
    fn test_disabled_remote_cache_warning_is_emitted_once() {
        let collector = log_collector();
        let cache = cache_with_token("token");

        assert!(cache.disable_after_cache_disabled());
        assert!(!cache.disable_after_cache_disabled());

        let events = collector.events();
        let warnings: Vec<_> = events
            .iter()
            .filter(|event| {
                event.message() == "remote cache is disabled; skipping remote cache for this run"
            })
            .collect();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].level(), turborepo_log::Level::Warn);
        assert_eq!(
            warnings[0].source(),
            &turborepo_log::Source::turbo(turborepo_log::Subsystem::Cache)
        );
    }

    struct FnCredentialProvider<F>(F);

    impl<F, Fut> CredentialProvider for FnCredentialProvider<F>
    where
        F: Fn(Credential) -> Fut + Send + Sync,
        Fut: std::future::Future<
                Output = Result<Option<Credential>, Box<dyn std::error::Error + Send + Sync>>,
            > + Send
            + 'static,
    {
        fn recover_after_forbidden<'a>(
            &'a self,
            rejected: &'a Credential,
        ) -> CredentialRecoveryFuture<'a> {
            Box::pin((self.0)(rejected.clone()))
        }
    }

    fn static_credentials() -> Arc<dyn CredentialProvider> {
        Arc::new(StaticCredentialProvider)
    }

    fn provider_fn<F, Fut>(f: F) -> Arc<dyn CredentialProvider>
    where
        F: Fn(Credential) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<
                Output = Result<Option<Credential>, Box<dyn std::error::Error + Send + Sync>>,
            > + Send
            + 'static,
    {
        Arc::new(FnCredentialProvider(f))
    }

    fn cache_with_token_and_provider(
        token: &str,
        credential_provider: Arc<dyn CredentialProvider>,
    ) -> HTTPCache {
        let api_client = APIClient::new(
            "http://localhost:8000",
            Some(Duration::from_secs(200)),
            None,
            "2.0.0",
            false,
        )
        .unwrap();
        let opts = CacheOpts {
            cache_dir: ".turbo/cache".into(),
            cache: Default::default(),
            workers: 0,
            remote_cache_opts: None,
            cache_max_age: None,
            cache_max_size: None,
        };
        let api_auth = APIAuth {
            team_id: Some("my-team".to_string()),
            token: Credential::from(token.to_string()),
            team_slug: None,
        };

        HTTPCache::new(api_client, &opts, api_auth, credential_provider, None).unwrap()
    }

    fn cache_with_token(token: &str) -> HTTPCache {
        cache_with_token_and_provider(token, static_credentials())
    }

    /// A compressed archive containing one file, `name`, with `contents`.
    fn archive_bytes(name: &str, contents: &str) -> Result<Vec<u8>> {
        let source = tempdir()?;
        let source_path = AbsoluteSystemPathBuf::try_from(source.path())?;
        let file = AnchoredSystemPathBuf::try_from(name)?;
        source_path.resolve(&file).create_with_contents(contents)?;
        let mut bytes = Vec::new();
        {
            let mut writer = crate::cache_archive::CacheWriter::from_writer(&mut bytes, true)?;
            writer.add_files(&source_path, &[file])?;
            writer.finish()?;
        }
        Ok(bytes)
    }

    fn cache_at(base_url: &str) -> HTTPCache {
        let opts = CacheOpts {
            cache_dir: ".turbo/cache".into(),
            cache: Default::default(),
            workers: 0,
            remote_cache_opts: None,
            cache_max_age: None,
            cache_max_size: None,
        };
        let api_auth = APIAuth {
            team_id: Some("my-team".to_string()),
            token: Credential::from("my-token".to_string()),
            team_slug: None,
        };
        HTTPCache::new(
            APIClient::new(base_url, None, None, "2.0.0", false).unwrap(),
            &opts,
            api_auth,
            static_credentials(),
            None,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn download_refuses_a_declared_body_over_the_limit() -> Result<()> {
        let server = httpmock::MockServer::start_async().await;
        let artifact = archive_bytes("out.txt", "small")?;
        server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/v8/artifacts/small");
                then.status(200).body(artifact.clone());
            })
            .await;
        server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/v8/artifacts/huge");
                then.status(200).body(vec![0x5a; 4096]);
            })
            .await;

        let cache = cache_at(&server.base_url());
        let limit = 1024;

        let small = cache
            .download("small", limit)
            .await?
            .expect("an artifact under the limit downloads");
        assert_eq!(small.body.len(), artifact.len());
        assert!(
            cache.download("huge", limit).await?.is_none(),
            "an artifact over the limit is a miss"
        );
        Ok(())
    }

    #[tokio::test]
    async fn download_stops_a_chunked_body_at_the_limit() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                assert_ne!(socket.read(&mut byte).await.unwrap(), 0);
                request.push(byte[0]);
                assert!(request.len() < 8192);
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .await
                .unwrap();
            // The client hangs up once it rejects the body, so a failed write
            // just ends this server.
            let chunk = [0x5au8; 512];
            for _ in 0..64 {
                let header = format!("{:x}\r\n", chunk.len());
                if socket.write_all(header.as_bytes()).await.is_err()
                    || socket.write_all(&chunk).await.is_err()
                    || socket.write_all(b"\r\n").await.is_err()
                {
                    return;
                }
            }
            let _ = socket.write_all(b"0\r\n\r\n").await;
            let _ = socket.shutdown().await;
        });

        let cache = cache_at(&base_url);
        assert!(
            cache.download("chunked", 1024).await?.is_none(),
            "a chunked body over the limit is a miss"
        );
        server.await?;
        Ok(())
    }

    enum PrefetchAccess {
        Writable,
        ReadOnly,
        ForbiddenUpload { replace_token: bool },
    }

    #[test_case::test_case(PrefetchAccess::Writable ; "writable")]
    #[test_case::test_case(PrefetchAccess::ReadOnly ; "status read only")]
    #[test_case::test_case(PrefetchAccess::ForbiddenUpload { replace_token: false } ; "upload forbidden without replacement")]
    #[test_case::test_case(PrefetchAccess::ForbiddenUpload { replace_token: true } ; "upload forbidden after replacement")]
    #[tokio::test]
    async fn prefetched_artifacts_are_requested_once_and_restored_on_fetch(
        access: PrefetchAccess,
    ) -> Result<()> {
        let server = httpmock::MockServer::start_async().await;
        let artifact = archive_bytes("out.txt", "prefetched")?;
        let hit = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET).path("/v8/artifacts/hit");
                then.status(200)
                    .header("x-artifact-duration", "42")
                    .body(artifact.clone());
            })
            .await;
        let miss = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/v8/artifacts/miss");
                then.status(404);
            })
            .await;
        let skipped = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/v8/artifacts/skipped");
                then.status(200)
                    .header("x-artifact-duration", "7")
                    .body(artifact.clone());
            })
            .await;

        let replace_token_on_upload = matches!(
            access,
            PrefetchAccess::ForbiddenUpload {
                replace_token: true
            }
        );
        let credential_provider = provider_fn(move |rejected| async move {
            if replace_token_on_upload && rejected.expose() == "my-token" {
                Ok(Some(Credential::from("replacement")))
            } else {
                Ok(None)
            }
        });
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        let cache = std::sync::Arc::new(HTTPCache::new(
            APIClient::new(server.base_url(), None, None, "2.0.0", false)?,
            &CacheOpts {
                cache_dir: ".turbo/cache".into(),
                cache: Default::default(),
                workers: 0,
                remote_cache_opts: None,
                cache_max_age: None,
                cache_max_size: None,
            },
            APIAuth {
                team_id: Some("my-team".to_string()),
                token: Credential::from("my-token".to_string()),
                team_slug: None,
            },
            credential_provider,
            None,
        )?);

        let put = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PUT);
                then.status(403).json_body(
                    serde_json::json!({"error": {"code": "forbidden", "message": "read only"}}),
                );
            })
            .await;
        match access {
            PrefetchAccess::Writable => {}
            PrefetchAccess::ReadOnly => {
                cache.disable_writes_read_only();
            }
            PrefetchAccess::ForbiddenUpload { replace_token } => {
                let result = cache
                    .put(&repo_root_path, "upload", &[], 1, None, None)
                    .await;
                assert!(matches!(
                    result,
                    Err(crate::http::Error::ForbiddenRemoteCacheWrite)
                ));
                put.assert_calls_async(if replace_token { 2 } else { 1 })
                    .await;
            }
        }
        if !matches!(access, PrefetchAccess::Writable) {
            assert!(cache.uploads_disabled());
            assert!(!cache.is_disabled());
            assert!(!cache.disable_writes_read_only());
            assert!(matches!(
                cache
                    .put(&repo_root_path, "later-upload", &[], 1, None, None)
                    .await,
                Err(crate::http::Error::ForbiddenRemoteCacheWrite)
            ));
        }

        cache.prefetch(
            vec!["hit".into(), "miss".into(), "skipped".into()],
            2,
            |hash| hash == "skipped",
        );
        // Wait until the prefetcher has started both downloads, so the fetches
        // below take its results instead of downloading themselves.
        let claimed_by_prefetch = |hash: &str| {
            cache
                .prefetched
                .lock()
                .unwrap()
                .get(hash)
                .is_some_and(|slot| slot.claimed.load(std::sync::atomic::Ordering::Acquire))
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while !(claimed_by_prefetch("hit") && claimed_by_prefetch("miss")) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;

        let (metadata, files) = cache
            .fetch(&repo_root_path, "hit")
            .await?
            .expect("remote hit");
        assert_eq!(metadata.time_saved, 42);
        assert_eq!(files, vec![AnchoredSystemPathBuf::try_from("out.txt")?]);
        assert_eq!(
            std::fs::read_to_string(repo_root_path.join_component("out.txt").as_std_path())?,
            "prefetched"
        );
        assert!(cache.fetch(&repo_root_path, "miss").await?.is_none());
        // The prefetcher skipped this one, so the fetch downloads it itself.
        assert!(cache.fetch(&repo_root_path, "skipped").await?.is_some());

        let denied = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET).path("/v8/artifacts/denied");
                then.status(403)
                    .json_body(serde_json::json!({"error": {"code": "forbidden", "message": "no read access"}}));
            })
            .await;
        let result = cache.fetch(&repo_root_path, "denied").await;
        assert!(matches!(
            result,
            Err(crate::http::Error::ForbiddenRemoteCacheWrite)
        ));
        assert!(matches!(
            cache.fetch(&repo_root_path, "hit").await,
            Err(crate::http::Error::ForbiddenRemoteCacheWrite)
        ));
        assert!(matches!(
            cache
                .put(&repo_root_path, "after-read-denied", &[], 1, None, None)
                .await,
            Err(crate::http::Error::ForbiddenRemoteCacheWrite)
        ));
        denied.assert_calls_async(1).await;
        put.assert_calls_async(match access {
            PrefetchAccess::ForbiddenUpload {
                replace_token: true,
            } => 2,
            PrefetchAccess::ForbiddenUpload {
                replace_token: false,
            } => 1,
            PrefetchAccess::Writable | PrefetchAccess::ReadOnly => 0,
        })
        .await;
        hit.assert_calls_async(1).await;
        miss.assert_calls_async(1).await;
        skipped.assert_calls_async(1).await;
        Ok(())
    }

    #[tokio::test]
    async fn test_http_cache() -> Result<()> {
        let port = turborepo_vercel_api_mock::request_open_port().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(start_test_server(port, Some(ready_tx)));

        // Wait for the server to be ready (with timeout)
        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .map_err(|_| anyhow::anyhow!("Test server failed to start within timeout"))??;

        let test_cases = get_test_cases();

        try_join_all(
            test_cases
                .iter()
                .map(|test_case| round_trip_test(test_case, port)),
        )
        .await?;

        validate_analytics(&test_cases, analytics::CacheSource::Remote, port).await?;
        handle.abort();
        Ok(())
    }

    async fn round_trip_test(test_case: &TestCase, port: u16) -> Result<()> {
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        test_case.initialize(&repo_root_path)?;

        let hash = test_case.hash;
        let files = &test_case.files;
        let duration = test_case.duration;

        let api_client = APIClient::new(
            format!("http://localhost:{port}"),
            Some(Duration::from_secs(200)),
            None,
            "2.0.0",
            true,
        )?;
        let opts = CacheOpts {
            cache_dir: ".turbo/cache".into(),
            cache: Default::default(),
            workers: 0,
            remote_cache_opts: None,
            cache_max_age: None,
            cache_max_size: None,
        };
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

        let cache = HTTPCache::new(
            api_client,
            &opts,
            api_auth,
            static_credentials(),
            Some(run_events),
        )
        .unwrap();

        // Should be a cache miss at first
        let miss = cache.fetch(&repo_root_path, hash).await?;
        assert!(miss.is_none());

        let anchored_files: Vec<_> = files.iter().map(|f| f.path().to_owned()).collect();
        cache
            .put(&repo_root_path, hash, &anchored_files, duration, None, None)
            .await?;

        let cache_response = cache.exists(hash).await?.unwrap();

        assert_eq!(cache_response.time_saved, duration);
        assert_eq!(cache_response.source, CacheSource::Remote);

        let (cache_response, received_files) = cache.fetch(&repo_root_path, hash).await?.unwrap();

        assert_eq!(cache_response.time_saved, duration);

        for (test_file, received_file) in files.iter().zip(received_files) {
            assert_eq!(&*received_file, test_file.path());
            let file_path = repo_root_path.resolve(&received_file);
            if let Some(contents) = test_file.contents() {
                assert_eq!(std::fs::read_to_string(file_path)?, contents);
            } else {
                assert!(file_path.exists());
            }
        }

        analytics_handle.close_with_timeout().await;

        Ok(())
    }

    /// An artifact larger than the in-memory threshold must round-trip through
    /// the disk-spooled upload and download paths byte-for-byte.
    #[tokio::test]
    async fn test_http_cache_large_artifact_spools_to_disk() -> Result<()> {
        let port = turborepo_vercel_api_mock::request_open_port().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(start_test_server(port, Some(ready_tx)));

        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .map_err(|_| anyhow::anyhow!("Test server failed to start within timeout"))??;

        // 16 MiB of incompressible pseudo-random data, so the compressed
        // artifact exceeds ARTIFACT_MEMORY_THRESHOLD and rolls to disk.
        let mut contents = Vec::with_capacity(16 * 1024 * 1024);
        let mut state: u64 = 0x9E3779B97F4A7C15;
        while contents.len() < 16 * 1024 * 1024 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            contents.extend_from_slice(&state.to_le_bytes());
        }

        let put_root = tempdir()?;
        let put_root_path = AbsoluteSystemPathBuf::try_from(put_root.path())?;
        let file_path = AnchoredSystemPathBuf::try_from("big.bin")?;
        std::fs::write(put_root_path.resolve(&file_path), &contents)?;

        let hash = "large-artifact-hash";
        let duration = 42;
        let api_auth = APIAuth {
            team_id: Some("my-team".to_string()),
            token: Credential::from("my-token".to_string()),
            team_slug: None,
        };
        let opts = CacheOpts {
            cache_dir: ".turbo/cache".into(),
            cache: Default::default(),
            workers: 0,
            remote_cache_opts: None,
            cache_max_age: None,
            cache_max_size: None,
        };

        let make_cache = || {
            HTTPCache::new(
                APIClient::new(
                    format!("http://localhost:{port}"),
                    Some(Duration::from_secs(200)),
                    None,
                    "2.0.0",
                    true,
                )
                .unwrap(),
                &opts,
                api_auth.clone(),
                static_credentials(),
                None,
            )
            .unwrap()
        };

        let put_cache = make_cache();
        put_cache
            .put(
                &put_root_path,
                hash,
                std::slice::from_ref(&file_path),
                duration,
                None,
                None,
            )
            .await?;

        // Restore into a different root so the bytes must actually travel.
        let fetch_root = tempdir()?;
        let fetch_root_path = AbsoluteSystemPathBuf::try_from(fetch_root.path())?;
        let fetch_cache = make_cache();

        let (metadata, received_files) = fetch_cache.fetch(&fetch_root_path, hash).await?.unwrap();
        assert_eq!(metadata.time_saved, duration);
        assert_eq!(received_files.len(), 1);
        let restored = std::fs::read(fetch_root_path.resolve(&received_files[0]))?;
        assert_eq!(restored, contents);

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn test_http_cache_scm_metadata_round_trip() -> Result<()> {
        let port = turborepo_vercel_api_mock::request_open_port().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(start_test_server(port, Some(ready_tx)));

        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .map_err(|_| anyhow::anyhow!("Test server failed to start within timeout"))??;

        let test_case = &get_test_cases()[0];
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        test_case.initialize(&repo_root_path)?;

        let hash = format!("{}-scm", test_case.hash);

        let api_client = APIClient::new(
            format!("http://localhost:{port}"),
            Some(Duration::from_secs(200)),
            None,
            "2.0.0",
            true,
        )?;
        let opts = CacheOpts {
            cache_dir: ".turbo/cache".into(),
            cache: Default::default(),
            workers: 0,
            remote_cache_opts: None,
            cache_max_age: None,
            cache_max_size: None,
        };
        let api_auth = APIAuth {
            team_id: Some("my-team".to_string()),
            token: Credential::from("my-token".to_string()),
            team_slug: None,
        };

        let cache =
            HTTPCache::new(api_client, &opts, api_auth, static_credentials(), None).unwrap();

        let anchored_files: Vec<_> = test_case
            .files
            .iter()
            .map(|f| f.path().to_owned())
            .collect();
        cache
            .put(
                &repo_root_path,
                &hash,
                &anchored_files,
                test_case.duration,
                Some("abc123def456"),
                Some("dirty789"),
            )
            .await?;

        // Verify exists returns scm metadata
        let exists_response = cache.exists(&hash).await?.unwrap();
        assert_eq!(exists_response.source, CacheSource::Remote);
        assert_eq!(exists_response.sha.as_deref(), Some("abc123def456"));
        assert_eq!(exists_response.dirty_hash.as_deref(), Some("dirty789"));

        // Verify fetch returns scm metadata
        let (fetch_response, _files) = cache.fetch(&repo_root_path, &hash).await?.unwrap();
        assert_eq!(fetch_response.source, CacheSource::Remote);
        assert_eq!(fetch_response.sha.as_deref(), Some("abc123def456"));
        assert_eq!(fetch_response.dirty_hash.as_deref(), Some("dirty789"));

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn test_http_cache_no_scm_metadata() -> Result<()> {
        let port = turborepo_vercel_api_mock::request_open_port().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(start_test_server(port, Some(ready_tx)));

        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .map_err(|_| anyhow::anyhow!("Test server failed to start within timeout"))??;

        let test_case = &get_test_cases()[0];
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPathBuf::try_from(repo_root.path())?;
        test_case.initialize(&repo_root_path)?;

        let hash = format!("{}-no-scm", test_case.hash);

        let api_client = APIClient::new(
            format!("http://localhost:{port}"),
            Some(Duration::from_secs(200)),
            None,
            "2.0.0",
            true,
        )?;
        let opts = CacheOpts {
            cache_dir: ".turbo/cache".into(),
            cache: Default::default(),
            workers: 0,
            remote_cache_opts: None,
            cache_max_age: None,
            cache_max_size: None,
        };
        let api_auth = APIAuth {
            team_id: Some("my-team".to_string()),
            token: Credential::from("my-token".to_string()),
            team_slug: None,
        };

        // No SCM state available
        let cache =
            HTTPCache::new(api_client, &opts, api_auth, static_credentials(), None).unwrap();

        let anchored_files: Vec<_> = test_case
            .files
            .iter()
            .map(|f| f.path().to_owned())
            .collect();
        cache
            .put(
                &repo_root_path,
                &hash,
                &anchored_files,
                test_case.duration,
                None,
                None,
            )
            .await?;

        // Without SCM state, sha and dirty_hash should be None
        let exists_response = cache.exists(&hash).await?.unwrap();
        assert_eq!(exists_response.sha, None);
        assert_eq!(exists_response.dirty_hash, None);

        let (fetch_response, _files) = cache.fetch(&repo_root_path, &hash).await?.unwrap();
        assert_eq!(fetch_response.sha, None);
        assert_eq!(fetch_response.dirty_hash, None);

        handle.abort();
        Ok(())
    }

    #[test]
    fn test_forbidden_error() {
        let err = HTTPCache::convert_api_error(
            "hash",
            turborepo_api_client::Error::UnknownStatus {
                code: "forbidden".into(),
                message: "Not authorized".into(),
                backtrace: Backtrace::capture(),
            },
        );
        assert_snapshot!(err.to_string(), @"Insufficient permissions to write to remote cache. Please verify that your role has write access for Remote Cache Artifact at https://vercel.com/docs/accounts/team-members-and-roles/access-roles/team-level-roles?resource=Remote+Cache+Artifact");
    }

    #[test]
    fn test_unknown_status() {
        let err = HTTPCache::convert_api_error(
            "hash",
            turborepo_api_client::Error::UnknownStatus {
                code: "unknown".into(),
                message: "Special message".into(),
                backtrace: Backtrace::capture(),
            },
        );
        assert_snapshot!(err.to_string(), @"failed to contact remote cache: Unknown status unknown: Special message");
    }

    #[test]
    fn test_cache_disabled() {
        let err = HTTPCache::convert_api_error(
            "hash",
            turborepo_api_client::Error::CacheDisabled {
                status: turborepo_vercel_api::CachingStatus::Disabled,
                message: "Cache disabled".into(),
            },
        );
        assert_snapshot!(err.to_string(), @"failed to contact remote cache: Cache disabled");
    }

    fn forbidden() -> turborepo_api_client::Error {
        turborepo_api_client::Error::UnknownStatus {
            code: "forbidden".into(),
            message: "expired".into(),
            backtrace: Backtrace::capture(),
        }
    }

    /// A 403 that reaches the caller as a transport error instead of a decoded
    /// error code, which is how `login`, `link`, and the caching-status request
    /// see one. Artifact requests decode their 403 in `handle_403`, so a
    /// rejection from the cache service arrives here as
    /// `UnknownStatus { code: "forbidden" }`, or as `InvalidJson` when the body
    /// is not the API's error JSON.
    fn transport_forbidden() -> turborepo_api_client::Error {
        let response = reqwest::Response::from(
            http::Response::builder()
                .status(reqwest::StatusCode::FORBIDDEN)
                .body("")
                .unwrap(),
        );
        turborepo_api_client::Error::ReqwestError(response.error_for_status().unwrap_err())
    }

    fn unavailable() -> turborepo_api_client::Error {
        let response = reqwest::Response::from(
            http::Response::builder()
                .status(reqwest::StatusCode::SERVICE_UNAVAILABLE)
                .body("")
                .unwrap(),
        );
        turborepo_api_client::Error::ReqwestError(response.error_for_status().unwrap_err())
    }

    #[test]
    fn test_transport_forbidden_is_a_forbidden_write() {
        let err = HTTPCache::convert_api_error("hash", transport_forbidden());
        assert!(
            matches!(err, super::Error::ForbiddenRemoteCacheWrite),
            "{err:?}"
        );
    }

    #[test]
    fn test_unavailable_response_is_not_a_forbidden_write() {
        let err = HTTPCache::convert_api_error("hash", unavailable());
        assert!(
            !matches!(err, super::Error::ForbiddenRemoteCacheWrite),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn test_transport_forbidden_recovers_and_retries() {
        let cache = cache_with_token_and_provider(
            "expired-token",
            provider_fn(|current_token| async move {
                assert_eq!(current_token.expose(), "expired-token");
                Ok(Some(Credential::from("refreshed-token".to_string())))
            }),
        );
        let attempted_tokens = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let operation_tokens = attempted_tokens.clone();

        let result = cache
            .execute_with_token_refresh(super::RemoteAccess::Read, "hash", move |auth| {
                let operation_tokens = operation_tokens.clone();
                async move {
                    operation_tokens
                        .lock()
                        .unwrap()
                        .push(auth.token.expose().to_string());
                    if auth.token.expose() == "expired-token" {
                        Err(transport_forbidden())
                    } else {
                        Ok("retried")
                    }
                }
            })
            .await
            .unwrap();

        assert_eq!(result, "retried");
        assert!(!cache.is_disabled());
        assert_eq!(
            *attempted_tokens.lock().unwrap(),
            ["expired-token", "refreshed-token"]
        );
    }

    #[tokio::test]
    async fn test_unavailable_response_does_not_recover_the_token() {
        let recoveries = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let recovery_count = recoveries.clone();
        let cache = cache_with_token_and_provider(
            "expired-token",
            provider_fn(move |_| {
                recovery_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Ok(Some(Credential::from("refreshed-token".to_string()))) }
            }),
        );

        let error = cache
            .execute_with_token_refresh(super::RemoteAccess::Read, "hash", |_| async {
                Err::<(), _>(unavailable())
            })
            .await
            .unwrap_err();

        assert_eq!(recoveries.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!cache.is_disabled());
        assert_eq!(
            cache.api_auth.lock().unwrap().token.expose(),
            "expired-token"
        );
        assert!(
            !matches!(error, super::Error::ForbiddenRemoteCacheWrite),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn test_simultaneous_403_recovers_once_and_retries_each_operation() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        const WORKERS: usize = 8;
        let initial_attempts = Arc::new(tokio::sync::Barrier::new(WORKERS));
        let recoveries = Arc::new(AtomicUsize::new(0));
        let retries = Arc::new(AtomicUsize::new(0));
        let (recovery_started, started) = tokio::sync::oneshot::channel();
        let (release, recovery_release) = tokio::sync::oneshot::channel();
        let recovery_signal = Arc::new(std::sync::Mutex::new(Some((
            recovery_started,
            recovery_release,
        ))));
        let provider_recoveries = recoveries.clone();
        let provider_signal = recovery_signal.clone();
        let cache = Arc::new(cache_with_token_and_provider(
            "expired-token",
            provider_fn(move |token| {
                let recoveries = provider_recoveries.clone();
                let recovery_signal = provider_signal.clone();
                async move {
                    recoveries.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(token.expose(), "expired-token");
                    let signal = recovery_signal.lock().unwrap().take();
                    if let Some((started, release)) = signal {
                        started.send(()).unwrap();
                        release.await.unwrap();
                    }
                    Ok(Some(Credential::from("refreshed-token")))
                }
            }),
        ));
        let tasks: Vec<_> = (0..WORKERS)
            .map(|id| {
                let cache = cache.clone();
                let initial_attempts = initial_attempts.clone();
                let retries = retries.clone();
                tokio::spawn(async move {
                    cache
                        .execute_with_token_refresh(super::RemoteAccess::Read, "hash", |auth| {
                            let initial_attempts = initial_attempts.clone();
                            let retries = retries.clone();
                            async move {
                                if auth.token.expose() == "expired-token" {
                                    initial_attempts.wait().await;
                                    Err(forbidden())
                                } else {
                                    assert_eq!(auth.token.expose(), "refreshed-token");
                                    retries.fetch_add(1, Ordering::SeqCst);
                                    Ok(id)
                                }
                            }
                        })
                        .await
                })
            })
            .collect();
        started.await.unwrap();
        assert_eq!(recoveries.load(Ordering::SeqCst), 1);
        release.send(()).unwrap();
        let results = futures::future::join_all(tasks).await;
        for (id, result) in results.into_iter().enumerate() {
            assert_eq!(result.unwrap().unwrap(), id);
        }
        assert_eq!(recoveries.load(Ordering::SeqCst), 1);
        assert_eq!(retries.load(Ordering::SeqCst), WORKERS);
        assert!(!cache.is_disabled());
    }

    #[tokio::test]
    async fn test_simultaneous_403_failed_recovery_disables_without_retries() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        const WORKERS: usize = 8;
        let initial_attempts = Arc::new(tokio::sync::Barrier::new(WORKERS));
        let recoveries = Arc::new(AtomicUsize::new(0));
        let attempts = Arc::new(AtomicUsize::new(0));
        let provider_recoveries = recoveries.clone();
        let cache = Arc::new(cache_with_token_and_provider(
            "expired-token",
            provider_fn(move |_| {
                let recoveries = provider_recoveries.clone();
                async move {
                    recoveries.fetch_add(1, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    Err("recovery failed".into())
                }
            }),
        ));
        let tasks: Vec<_> = (0..WORKERS)
            .map(|_| {
                let cache = cache.clone();
                let initial_attempts = initial_attempts.clone();
                let attempts = attempts.clone();
                tokio::spawn(async move {
                    cache
                        .execute_with_token_refresh(super::RemoteAccess::Read, "hash", |_| {
                            let initial_attempts = initial_attempts.clone();
                            attempts.fetch_add(1, Ordering::SeqCst);
                            async move {
                                initial_attempts.wait().await;
                                Err::<(), _>(forbidden())
                            }
                        })
                        .await
                })
            })
            .collect();
        for result in futures::future::join_all(tasks).await {
            assert!(matches!(
                result.unwrap(),
                Err(crate::http::Error::ForbiddenRemoteCacheWrite)
            ));
        }
        assert_eq!(recoveries.load(Ordering::SeqCst), 1);
        assert_eq!(attempts.load(Ordering::SeqCst), WORKERS);
        assert!(cache.is_disabled());
    }

    #[tokio::test]
    async fn test_stale_403_uses_changed_token_without_recovering_it() {
        let cache = cache_with_token_and_provider(
            "old-token",
            provider_fn(|_| async {
                panic!("stale 403 must not recover the replacement token");
                #[allow(unreachable_code)]
                Ok(None)
            }),
        );
        let (attempted, old_attempted) = tokio::sync::oneshot::channel();
        let (release, old_release) = tokio::sync::oneshot::channel();
        let attempted = std::sync::Mutex::new(Some(attempted));
        let old_release = std::sync::Mutex::new(Some(old_release));
        let operation =
            cache.execute_with_token_refresh(super::RemoteAccess::Read, "hash", |auth| {
                let (attempted, release) = if auth.token.expose() == "old-token" {
                    (
                        attempted.lock().unwrap().take(),
                        old_release.lock().unwrap().take(),
                    )
                } else {
                    (None, None)
                };
                async move {
                    if auth.token.expose() == "old-token" {
                        attempted.unwrap().send(()).unwrap();
                        release.unwrap().await.unwrap();
                        Err(forbidden())
                    } else {
                        assert_eq!(auth.token.expose(), "new-token");
                        Ok("retried")
                    }
                }
            });
        tokio::pin!(operation);
        tokio::select! {
            result = &mut operation => panic!("operation finished before token changed: {result:?}"),
            result = old_attempted => result.unwrap(),
        }
        super::replace_api_auth_token(
            &mut cache.api_auth.lock().unwrap(),
            Credential::from("new-token"),
        );
        release.send(()).unwrap();
        assert_eq!(operation.await.unwrap(), "retried");
        assert!(!cache.is_disabled());
    }

    #[tokio::test]
    async fn test_different_rejected_tokens_each_get_their_own_recovery() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let recoveries = Arc::new(AtomicUsize::new(0));
        let provider_recoveries = recoveries.clone();
        let cache = cache_with_token_and_provider(
            "first-token",
            provider_fn(move |token| {
                provider_recoveries.fetch_add(1, Ordering::SeqCst);
                let replacement = match token.expose() {
                    "first-token" => "second-token",
                    "second-token" => "third-token",
                    other => panic!("unexpected token rejected: {other}"),
                };
                async move { Ok(Some(Credential::from(replacement))) }
            }),
        );
        for (rejected, replacement) in [
            ("first-token", "second-token"),
            ("second-token", "third-token"),
        ] {
            let result = cache
                .execute_with_token_refresh(super::RemoteAccess::Read, "hash", |auth| async move {
                    if auth.token.expose() == rejected {
                        Err(forbidden())
                    } else {
                        Ok(auth.token.expose().to_string())
                    }
                })
                .await
                .unwrap();
            assert_eq!(result, replacement);
        }
        assert_eq!(recoveries.load(Ordering::SeqCst), 2);
        assert_eq!(cache.api_auth.lock().unwrap().token.expose(), "third-token");
        assert!(!cache.is_disabled());
    }

    #[tokio::test]
    async fn test_token_refresh_on_403_retries_with_recovered_token() {
        let cache = cache_with_token_and_provider(
            "expired-token",
            provider_fn(|current_token| async move {
                assert_eq!(current_token.expose(), "expired-token");
                Ok(Some(Credential::from("refreshed-token".to_string())))
            }),
        );
        let attempted_tokens = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let operation_tokens = attempted_tokens.clone();

        let result = cache
            .execute_with_token_refresh(super::RemoteAccess::Read, "hash", move |auth| {
                let operation_tokens = operation_tokens.clone();
                async move {
                    operation_tokens
                        .lock()
                        .unwrap()
                        .push(auth.token.expose().to_string());
                    if auth.token.expose() == "expired-token" {
                        Err(turborepo_api_client::Error::UnknownStatus {
                            code: "forbidden".into(),
                            message: "expired".into(),
                            backtrace: Backtrace::capture(),
                        })
                    } else {
                        Ok("retried")
                    }
                }
            })
            .await
            .unwrap();

        assert_eq!(result, "retried");
        assert!(!cache.is_disabled());
        assert_eq!(
            *attempted_tokens.lock().unwrap(),
            ["expired-token", "refreshed-token"]
        );
        assert_eq!(
            cache.api_auth.lock().unwrap().token.expose(),
            "refreshed-token"
        );
    }

    #[tokio::test]
    async fn test_token_refresh_on_403_does_not_retry_without_replacement() {
        let recoveries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider_recoveries = recoveries.clone();
        let cache = cache_with_token_and_provider(
            "expired-token",
            provider_fn(move |current_token| {
                provider_recoveries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    assert_eq!(current_token.expose(), "expired-token");
                    Ok(None)
                }
            }),
        );
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let operation_attempts = attempts.clone();

        let error = cache
            .execute_with_token_refresh(super::RemoteAccess::Read, "hash", move |_| {
                operation_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async {
                    Err::<(), _>(turborepo_api_client::Error::UnknownStatus {
                        code: "forbidden".into(),
                        message: "expired".into(),
                        backtrace: Backtrace::capture(),
                    })
                }
            })
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            crate::http::Error::ForbiddenRemoteCacheWrite
        ));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(recoveries.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(cache.is_disabled());
        assert_eq!(
            cache.api_auth.lock().unwrap().token.expose(),
            "expired-token"
        );

        // Once disabled, neither the operation nor recovery is attempted again.
        let later_attempts = std::sync::atomic::AtomicUsize::new(0);
        let error = cache
            .execute_with_token_refresh(super::RemoteAccess::Read, "other-hash", |_| {
                later_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Ok::<(), turborepo_api_client::Error>(()) }
            })
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            crate::http::Error::ForbiddenRemoteCacheWrite
        ));
        assert_eq!(later_attempts.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(recoveries.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_token_refresh_failure_disables_remote_cache() {
        let cache = cache_with_token_and_provider(
            "expired-token",
            provider_fn(|_| async { Err("recovery failed".into()) }),
        );
        let result = cache
            .execute_with_token_refresh(super::RemoteAccess::Read, "hash", |_| async {
                Err::<(), _>(turborepo_api_client::Error::UnknownStatus {
                    code: "forbidden".into(),
                    message: "expired".into(),
                    backtrace: Backtrace::capture(),
                })
            })
            .await;
        assert!(matches!(
            result,
            Err(crate::http::Error::ForbiddenRemoteCacheWrite)
        ));
        assert!(cache.is_disabled());
    }

    #[tokio::test]
    async fn test_403_after_successful_refresh_disables_remote_cache() {
        let cache = cache_with_token_and_provider(
            "expired-token",
            provider_fn(|_| async { Ok(Some(Credential::from("new-token"))) }),
        );
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let result = cache
            .execute_with_token_refresh(super::RemoteAccess::Read, "hash", |_| {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async {
                    Err::<(), _>(turborepo_api_client::Error::UnknownStatus {
                        code: "forbidden".into(),
                        message: "still forbidden".into(),
                        backtrace: Backtrace::capture(),
                    })
                }
            })
            .await;
        assert!(matches!(
            result,
            Err(crate::http::Error::ForbiddenRemoteCacheWrite)
        ));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(cache.is_disabled());
        assert_eq!(cache.api_auth.lock().unwrap().token.expose(), "new-token");
    }

    async fn successful_read(cache: &HTTPCache) -> Result<&'static str, crate::http::Error> {
        cache
            .execute_with_token_refresh(super::RemoteAccess::Read, "read-hash", |_| async {
                Ok::<_, turborepo_api_client::Error>("read")
            })
            .await
    }

    #[tokio::test]
    async fn test_read_only_status_skips_uploads_and_keeps_reads() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = cache_with_token_and_provider(
            "read-only-token",
            provider_fn(|_| async {
                panic!("skipped uploads must not recover");
                #[allow(unreachable_code)]
                Ok(None)
            }),
        );
        assert!(cache.disable_writes_read_only());
        let attempts = AtomicUsize::new(0);
        let result = cache
            .execute_with_token_refresh(super::RemoteAccess::Write, "hash", |_| {
                attempts.fetch_add(1, Ordering::SeqCst);
                async { Ok::<_, turborepo_api_client::Error>(()) }
            })
            .await;
        assert!(matches!(
            result,
            Err(crate::http::Error::ForbiddenRemoteCacheWrite)
        ));
        // The upload is skipped without contacting the server.
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
        assert!(!cache.is_disabled());
        assert_eq!(successful_read(&cache).await.unwrap(), "read");
    }

    #[tokio::test]
    async fn test_forbidden_upload_after_failed_recovery_disables_only_writes() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let recoveries = Arc::new(AtomicUsize::new(0));
        let provider_recoveries = recoveries.clone();
        let cache = cache_with_token_and_provider(
            "expired-token",
            provider_fn(move |_| {
                provider_recoveries.fetch_add(1, Ordering::SeqCst);
                async { Ok(None) }
            }),
        );
        let result = cache
            .execute_with_token_refresh(super::RemoteAccess::Write, "hash", |_| async {
                Err::<(), _>(forbidden())
            })
            .await;
        assert!(matches!(
            result,
            Err(crate::http::Error::ForbiddenRemoteCacheWrite)
        ));
        assert_eq!(recoveries.load(Ordering::SeqCst), 1);
        assert_eq!(
            cache.availability.writes_disabled_reason(),
            Some(super::WritesDisabledReason::Forbidden)
        );
        assert!(!cache.is_disabled());
        assert_eq!(successful_read(&cache).await.unwrap(), "read");
    }

    #[tokio::test]
    async fn test_forbidden_upload_after_refresh_disables_only_writes() {
        let cache = cache_with_token_and_provider(
            "expired-token",
            provider_fn(|_| async { Ok(Some(Credential::from("refreshed-token"))) }),
        );
        let result = cache
            .execute_with_token_refresh(super::RemoteAccess::Write, "hash", |_| async {
                Err::<(), _>(forbidden())
            })
            .await;
        assert!(matches!(
            result,
            Err(crate::http::Error::ForbiddenRemoteCacheWrite)
        ));
        assert!(cache.uploads_disabled());
        assert!(!cache.is_disabled());
        assert_eq!(successful_read(&cache).await.unwrap(), "read");
    }

    #[test]
    fn test_only_unexpected_write_disables_warn() {
        // A read-only token is the intended experience, not a failure.
        assert_eq!(super::WritesDisabledReason::ReadOnly.warning(), None);
        assert_snapshot!(
            super::WritesDisabledReason::Forbidden.warning().unwrap(),
            @"Remote cache rejected an upload with 403 and write access could not be restored; skipping uploads for this run (remote cache reads remain enabled)"
        );

        // Whichever reason disables writes first is the one reported.
        let cache = cache_with_token("token");
        assert!(cache.disable_writes_read_only());
        assert!(!cache.disable_writes(super::WritesDisabledReason::Forbidden));
        assert_eq!(
            cache.availability.writes_disabled_reason(),
            Some(super::WritesDisabledReason::ReadOnly)
        );

        let disabled = cache_with_token("token");
        assert!(disabled.disable_after_forbidden());
        assert!(!disabled.disable_writes(super::WritesDisabledReason::Forbidden));
        assert_eq!(
            disabled.availability(),
            crate::store::StoreAvailability::Disabled
        );
    }

    #[test]
    fn test_forbidden_warning_is_emitted_only_once_across_workers() {
        let cache = std::sync::Arc::new(cache_with_token("expired-token"));
        let workers: Vec<_> = (0..20)
            .map(|_| {
                let cache = cache.clone();
                std::thread::spawn(move || cache.disable_after_forbidden())
            })
            .collect();
        // Only the worker that transitioned the state emits the warning.
        assert_eq!(
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .filter(|first| *first)
                .count(),
            1
        );
        assert!(cache.is_disabled());
    }

    // The operation closure stands in for an artifact HTTP call, so these tests
    // exercise the same admission and error classification as PUT/GET/HEAD.
    async fn status_error(status: u16) -> turborepo_api_client::Error {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            // Drain the request before closing the socket: on Windows, dropping a
            // socket with unread data can reset the connection before reqwest sees
            // the response status.
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                assert_ne!(socket.read(&mut byte).await.unwrap(), 0);
                request.push(byte[0]);
                assert!(request.len() < 8192);
            }
            socket
                .write_all(
                    format!("HTTP/1.1 {status} Test\r\nContent-Length: 0\r\n\r\n").as_bytes(),
                )
                .await
                .unwrap();
            socket.shutdown().await.unwrap();
        });
        let error = reqwest::Client::new()
            .get(format!("http://{address}"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap_err();
        server.await.unwrap();
        error.into()
    }

    #[tokio::test]
    async fn test_outage_breaker_repeated_5xx_recovery_and_exclusions() {
        let cache = cache_with_token("token");
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        for status in [404, 401, 429, 503, 200, 503, 503, 503] {
            let result = cache
                .execute_with_token_refresh(super::RemoteAccess::Read, "hash", |_| {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async move {
                        if status == 200 {
                            Ok(())
                        } else {
                            Err(status_error(status).await)
                        }
                    }
                })
                .await;
            assert_eq!(result.is_ok(), status == 200);
        }
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 8);
        assert!(!cache.is_disabled());
        assert!(matches!(
            cache
                .execute_with_token_refresh(super::RemoteAccess::Read, "hash", |_| async {
                    Ok::<_, turborepo_api_client::Error>(())
                })
                .await,
            Err(crate::http::Error::RemoteCacheUnavailable)
        ));
        cache.outage_breaker.expire_for_test();
        assert!(
            cache
                .execute_with_token_refresh(super::RemoteAccess::Read, "hash", |_| async {
                    Ok::<_, turborepo_api_client::Error>(())
                })
                .await
                .is_ok()
        );
        assert!(cache.outage_breaker.enter().is_some());
    }

    #[tokio::test]
    async fn test_forbidden_after_outage_stays_permanently_disabled() {
        let cache = cache_with_token("token");
        cache.trip_outage_for_test();
        cache.outage_breaker.expire_for_test();
        let result = cache
            .execute_with_token_refresh(super::RemoteAccess::Read, "hash", |_| async {
                Err::<(), _>(turborepo_api_client::Error::UnknownStatus {
                    code: "forbidden".into(),
                    message: "forbidden".into(),
                    backtrace: Backtrace::capture(),
                })
            })
            .await;
        assert!(matches!(
            result,
            Err(crate::http::Error::ForbiddenRemoteCacheWrite)
        ));
        assert!(cache.is_disabled());
        cache.outage_breaker.expire_for_test();
        assert!(matches!(
            cache
                .execute_with_token_refresh(super::RemoteAccess::Read, "hash", |_| async {
                    Ok::<_, turborepo_api_client::Error>(())
                })
                .await,
            Err(crate::http::Error::ForbiddenRemoteCacheWrite)
        ));
    }

    #[test]
    fn test_cache_auth_mutex_thread_safety() {
        // Test that the Arc<Mutex<APIAuth>> is properly thread-safe
        use std::{sync::Arc, thread};

        let api_client = APIClient::new(
            "http://localhost:8000",
            Some(Duration::from_secs(200)),
            None,
            "2.0.0",
            false,
        )
        .unwrap();
        let opts = CacheOpts {
            cache_dir: ".turbo/cache".into(),
            cache: Default::default(),
            workers: 0,
            remote_cache_opts: None,
            cache_max_age: None,
            cache_max_size: None,
        };

        let api_auth = APIAuth {
            team_id: Some("my-team".to_string()),
            token: Credential::from("thread-test-token".to_string()),
            team_slug: None,
        };

        let cache = Arc::new(
            HTTPCache::new(api_client, &opts, api_auth, static_credentials(), None).unwrap(),
        );

        // Test concurrent access to the auth mutex
        let handles: Vec<_> = (0..5)
            .map(|i| {
                let cache_clone = Arc::clone(&cache);
                thread::spawn(move || {
                    let auth = cache_clone.api_auth.lock().unwrap();
                    assert_eq!(auth.token.expose(), "thread-test-token");
                    assert_eq!(auth.team_id, Some("my-team".to_string()));
                    // Simulate some work
                    thread::sleep(std::time::Duration::from_millis(10));
                    format!("thread-{i}")
                })
            })
            .collect();

        // Wait for all threads to complete
        for handle in handles {
            let result = handle.join().unwrap();
            assert!(result.starts_with("thread-"));
        }
    }

    #[test]
    fn test_replace_api_auth_token_requires_a_new_token() {
        let mut api_auth = APIAuth {
            team_id: Some("my-team".to_string()),
            token: Credential::from("initial-token".to_string()),
            team_slug: None,
        };

        assert!(!super::replace_api_auth_token(
            &mut api_auth,
            Credential::from("initial-token".to_string())
        ));
        assert_eq!(api_auth.token.expose(), "initial-token");

        assert!(super::replace_api_auth_token(
            &mut api_auth,
            Credential::from("replacement-token".to_string())
        ));
        assert_eq!(api_auth.token.expose(), "replacement-token");
    }

    /// Serializes tests in this binary that mutate
    /// `TURBO_REMOTE_CACHE_SIGNATURE_KEY` so they do not race under `cargo
    /// test`'s in-process threads.
    static SIGNATURE_KEY_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct SignatureKeyEnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl SignatureKeyEnvGuard {
        fn set(value: Option<&str>) -> Self {
            let lock = SIGNATURE_KEY_ENV_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Self::write(value);
            Self { _lock: lock }
        }

        /// Replaces the key while the lock is held, to model a key that is
        /// edited after the store that signs with it has been built.
        fn replace(&self, value: Option<&str>) {
            Self::write(value);
        }

        // SAFETY: every caller holds SIGNATURE_KEY_ENV_LOCK, which serializes
        // writes across all tests that touch the signing key.
        fn write(value: Option<&str>) {
            unsafe {
                match value {
                    Some(v) => std::env::set_var("TURBO_REMOTE_CACHE_SIGNATURE_KEY", v),
                    None => std::env::remove_var("TURBO_REMOTE_CACHE_SIGNATURE_KEY"),
                }
            }
        }
    }

    impl Drop for SignatureKeyEnvGuard {
        fn drop(&mut self) {
            Self::write(None);
        }
    }

    #[test]
    fn test_short_signature_key_rejected_when_enforced() {
        let _env = SignatureKeyEnvGuard::set(Some("short"));
        let api_client = APIClient::new(
            "http://localhost:8000",
            Some(Duration::from_secs(200)),
            None,
            "2.0.0",
            false,
        )
        .unwrap();

        let opts = CacheOpts {
            cache_dir: ".turbo/cache".into(),
            cache: Default::default(),
            workers: 0,
            remote_cache_opts: Some(crate::RemoteCacheOpts::new(
                true, // signature enabled
                true, // enforce key length
            )),
            cache_max_age: None,
            cache_max_size: None,
        };

        let api_auth = APIAuth {
            team_id: Some("my-team".to_string()),
            token: Credential::from("my-token".to_string()),
            team_slug: None,
        };

        let result = HTTPCache::new(api_client, &opts, api_auth, static_credentials(), None);

        let err = result.err().expect("expected an error for short key");
        assert_snapshot!(err.to_string(), @"artifact signature error");

        // Verify the source chain carries the detail
        let source = std::error::Error::source(&err).expect("should have a source error");
        assert_snapshot!(
            source.to_string(),
            @"TURBO_REMOTE_CACHE_SIGNATURE_KEY is too short (5 bytes). A minimum of 32 bytes is required for cryptographic strength."
        );
    }

    #[test]
    fn test_short_signature_key_accepted_without_enforcement() {
        let _env = SignatureKeyEnvGuard::set(Some("short"));
        let api_client = APIClient::new(
            "http://localhost:8000",
            Some(Duration::from_secs(200)),
            None,
            "2.0.0",
            false,
        )
        .unwrap();

        let opts = CacheOpts {
            cache_dir: ".turbo/cache".into(),
            cache: Default::default(),
            workers: 0,
            remote_cache_opts: Some(crate::RemoteCacheOpts::new(
                true,  // signature enabled
                false, // enforcement OFF (no future flag)
            )),
            cache_max_age: None,
            cache_max_size: None,
        };

        let api_auth = APIAuth {
            team_id: Some("my-team".to_string()),
            token: Credential::from("my-token".to_string()),
            team_slug: None,
        };

        let collector = log_collector();
        let result = HTTPCache::new(api_client, &opts, api_auth, static_credentials(), None);

        assert!(result.is_ok());
        let events = collector.events();
        let warnings: Vec<_> = events
            .iter()
            .filter(|event| event.message().contains("futureFlags.longerSignatureKey"))
            .collect();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].level(), turborepo_log::Level::Warn);
        assert_eq!(
            warnings[0].source(),
            &turborepo_log::Source::turbo(turborepo_log::Subsystem::Cache)
        );
    }

    #[test]
    fn test_valid_signature_key_accepted_when_enforced() {
        let _env = SignatureKeyEnvGuard::set(Some(
            "this-key-is-at-least-32-bytes-!!", // exactly 32 bytes
        ));
        let api_client = APIClient::new(
            "http://localhost:8000",
            Some(Duration::from_secs(200)),
            None,
            "2.0.0",
            false,
        )
        .unwrap();

        let opts = CacheOpts {
            cache_dir: ".turbo/cache".into(),
            cache: Default::default(),
            workers: 0,
            remote_cache_opts: Some(crate::RemoteCacheOpts::new(
                true, // signature enabled
                true, // enforce key length
            )),
            cache_max_age: None,
            cache_max_size: None,
        };

        let api_auth = APIAuth {
            team_id: Some("my-team".to_string()),
            token: Credential::from("my-token".to_string()),
            team_slug: None,
        };

        let result = HTTPCache::new(api_client, &opts, api_auth, static_credentials(), None);

        assert!(result.is_ok());
    }

    #[test]
    fn test_missing_signature_key_not_rejected_when_enforced() {
        let _env = SignatureKeyEnvGuard::set(None);
        let api_client = APIClient::new(
            "http://localhost:8000",
            Some(Duration::from_secs(200)),
            None,
            "2.0.0",
            false,
        )
        .unwrap();

        let opts = CacheOpts {
            cache_dir: ".turbo/cache".into(),
            cache: Default::default(),
            workers: 0,
            remote_cache_opts: Some(crate::RemoteCacheOpts::new(
                true, // signature enabled
                true, // enforce key length
            )),
            cache_max_age: None,
            cache_max_size: None,
        };

        let api_auth = APIAuth {
            team_id: Some("my-team".to_string()),
            token: Credential::from("my-token".to_string()),
            team_slug: None,
        };

        let result = HTTPCache::new(api_client, &opts, api_auth, static_credentials(), None);

        // The flag should not force an error when no key exists at all.
        // It only enforces minimum length on keys that ARE set.
        assert!(result.is_ok());
    }

    const BUILD_TIME_KEY: &str = "build-time-signing-key-of-32-bytes!";
    const LATER_KEY: &str = "later-signing-key-also-32-bytes-ok!";

    /// A remote cache that signs and verifies artifacts, built against `url`.
    fn signed_cache(url: &str) -> HTTPCache {
        HTTPCache::new(
            APIClient::new(url, None, None, "2.0.0", false).unwrap(),
            &CacheOpts {
                cache_dir: ".turbo/cache".into(),
                cache: Default::default(),
                workers: 0,
                remote_cache_opts: Some(crate::RemoteCacheOpts::new(true, true)),
                cache_max_age: None,
                cache_max_size: None,
            },
            APIAuth {
                team_id: Some("my-team".to_string()),
                token: Credential::from("my-token".to_string()),
                team_slug: None,
            },
            static_credentials(),
            None,
        )
        .unwrap()
    }

    /// The tag a cache whose signing key is `key` sends for `hash` and `body`.
    fn tag_for(key: &str, hash: &str, body: &[u8]) -> String {
        ArtifactSignatureAuthenticator::new(b"my-team".to_vec(), Some(key.as_bytes().to_vec()))
            .generate_tag(hash.as_bytes(), body)
            .unwrap()
    }

    fn spooled_artifact_body(
        bytes: &[u8],
    ) -> Result<std::sync::Arc<crate::artifact_body::ArtifactBody>> {
        use std::io::{Seek, Write};
        let mut spool = tempfile::spooled_tempfile(crate::artifact_body::ARTIFACT_MEMORY_THRESHOLD);
        spool.write_all(bytes)?;
        spool.rewind()?;
        Ok(std::sync::Arc::new(
            crate::artifact_body::ArtifactBody::from_spool(spool)?,
        ))
    }

    #[tokio::test]
    async fn upload_signs_with_the_key_read_when_the_store_was_built() -> Result<()> {
        let server = httpmock::MockServer::start_async().await;
        let env = SignatureKeyEnvGuard::set(Some(BUILD_TIME_KEY));
        let cache = signed_cache(&server.base_url());
        env.replace(Some(LATER_KEY));

        let hash = "signed-upload";
        let artifact = archive_bytes("out.txt", "signed")?;
        let build_time_tag = tag_for(BUILD_TIME_KEY, hash, &artifact);
        let later_tag = tag_for(LATER_KEY, hash, &artifact);
        assert_ne!(build_time_tag, later_tag);

        let signed_at_build = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PUT)
                    .path("/v8/artifacts/signed-upload")
                    .header("x-artifact-tag", build_time_tag.as_str());
                then.status(202);
            })
            .await;
        let signed_later = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PUT)
                    .path("/v8/artifacts/signed-upload")
                    .header("x-artifact-tag", later_tag.as_str());
                then.status(202);
            })
            .await;

        cache
            .put_body(hash, spooled_artifact_body(&artifact)?, 7, None, None)
            .await?;

        signed_at_build.assert_calls_async(1).await;
        signed_later.assert_calls_async(0).await;
        Ok(())
    }

    #[tokio::test]
    async fn download_verifies_with_the_key_read_when_the_store_was_built() -> Result<()> {
        let server = httpmock::MockServer::start_async().await;
        let artifact = archive_bytes("out.txt", "signed")?;
        let repo_root = tempdir()?;
        let repo_root_path = AbsoluteSystemPathBuf::try_from(repo_root.path())?;

        let env = SignatureKeyEnvGuard::set(Some(BUILD_TIME_KEY));
        let cache = signed_cache(&server.base_url());
        env.replace(Some(LATER_KEY));

        let build_time_tag = tag_for(BUILD_TIME_KEY, "signed-at-build", &artifact);
        let later_tag = tag_for(LATER_KEY, "signed-later", &artifact);
        assert_ne!(build_time_tag, later_tag);

        for (hash, tag) in [
            ("signed-at-build", &build_time_tag),
            ("signed-later", &later_tag),
        ] {
            server
                .mock_async(|when, then| {
                    when.method(httpmock::Method::GET)
                        .path(format!("/v8/artifacts/{hash}"));
                    then.status(200)
                        .header("x-artifact-tag", tag.as_str())
                        .header("x-artifact-duration", "3")
                        .body(artifact.clone());
                })
                .await;
        }

        let (metadata, files) = cache
            .fetch(&repo_root_path, "signed-at-build")
            .await?
            .expect("remote hit");
        assert_eq!(metadata.time_saved, 3);
        assert_eq!(files, vec![AnchoredSystemPathBuf::try_from("out.txt")?]);
        assert!(matches!(
            cache.fetch(&repo_root_path, "signed-later").await,
            Err(crate::http::Error::InvalidTag(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn a_signing_key_set_after_the_store_is_built_is_not_used() -> Result<()> {
        let env = SignatureKeyEnvGuard::set(None);
        let cache = signed_cache("http://localhost:8000");
        env.replace(Some("short"));

        let artifact = archive_bytes("out.txt", "unsigned")?;
        let error = cache
            .put_body("unsigned", spooled_artifact_body(&artifact)?, 1, None, None)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            crate::http::Error::Signature(SignatureError::NoSignatureSecretKey, _)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn credential_provider_recovers_and_retries_http_requests_once() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let server = httpmock::MockServer::start_async().await;
        let artifact = archive_bytes("out.txt", "recovered")?;
        let rejected = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/v8/artifacts/recovered")
                    .header("authorization", "Bearer expired-token");
                then.status(403).json_body(
                    serde_json::json!({"error": {"code": "forbidden", "message": "expired"}}),
                );
            })
            .await;
        let accepted = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/v8/artifacts/recovered")
                    .header("authorization", "Bearer fresh-token");
                then.status(200)
                    .header("x-artifact-duration", "99")
                    .body(artifact.clone());
            })
            .await;

        let recoveries = Arc::new(AtomicUsize::new(0));
        let provider_recoveries = recoveries.clone();
        let (recovery_started, started) = tokio::sync::oneshot::channel();
        let (release, recovery_release) = tokio::sync::oneshot::channel();
        let signal = Arc::new(std::sync::Mutex::new(Some((
            recovery_started,
            recovery_release,
        ))));
        let cache = Arc::new(HTTPCache::new(
            APIClient::new(server.base_url(), None, None, "2.0.0", false)?,
            &CacheOpts {
                cache_dir: ".turbo/cache".into(),
                cache: Default::default(),
                workers: 0,
                remote_cache_opts: None,
                cache_max_age: None,
                cache_max_size: None,
            },
            APIAuth {
                team_id: Some("my-team".to_string()),
                token: Credential::from("expired-token"),
                team_slug: None,
            },
            provider_fn(move |token| {
                let recoveries = provider_recoveries.clone();
                let signal = signal.clone();
                async move {
                    assert_eq!(token.expose(), "expired-token");
                    recoveries.fetch_add(1, Ordering::SeqCst);
                    let gate = signal.lock().unwrap().take();
                    if let Some((started, release)) = gate {
                        started.send(()).unwrap();
                        release.await.unwrap();
                    }
                    Ok(Some(Credential::from("fresh-token")))
                }
            }),
            None,
        )?);

        const WORKERS: usize = 4;
        let tasks: Vec<_> = (0..WORKERS)
            .map(|_| {
                let cache = cache.clone();
                tokio::spawn(async move { cache.download("recovered", 4096).await })
            })
            .collect();
        started.await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while rejected.calls_async().await < WORKERS {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        assert_eq!(recoveries.load(Ordering::SeqCst), 1);
        release.send(()).unwrap();

        for task in futures::future::join_all(tasks).await {
            let downloaded = task?.expect("retry should succeed").expect("remote hit");
            assert_eq!(downloaded.duration, 99);
            assert_eq!(downloaded.body.len(), artifact.len());
        }

        let downloaded = cache
            .download("recovered", 4096)
            .await?
            .expect("remote hit");
        assert_eq!(downloaded.duration, 99);

        assert_eq!(recoveries.load(Ordering::SeqCst), 1);
        assert!(!cache.is_disabled());
        rejected.assert_calls_async(WORKERS).await;
        accepted.assert_calls_async(WORKERS + 1).await;
        Ok(())
    }

    #[tokio::test]
    async fn credential_provider_returning_same_token_disables_without_retry() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let server = httpmock::MockServer::start_async().await;
        let denied = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/v8/artifacts/same-token")
                    .header("authorization", "Bearer stale-token");
                then.status(403).json_body(
                    serde_json::json!({"error": {"code": "forbidden", "message": "expired"}}),
                );
            })
            .await;

        let recoveries = Arc::new(AtomicUsize::new(0));
        let provider_recoveries = recoveries.clone();
        let cache = HTTPCache::new(
            APIClient::new(server.base_url(), None, None, "2.0.0", false)?,
            &CacheOpts {
                cache_dir: ".turbo/cache".into(),
                cache: Default::default(),
                workers: 0,
                remote_cache_opts: None,
                cache_max_age: None,
                cache_max_size: None,
            },
            APIAuth {
                team_id: Some("my-team".to_string()),
                token: Credential::from("stale-token"),
                team_slug: None,
            },
            provider_fn(move |token| {
                let recoveries = provider_recoveries.clone();
                async move {
                    recoveries.fetch_add(1, Ordering::SeqCst);
                    Ok(Some(token))
                }
            }),
            None,
        )?;

        assert!(matches!(
            cache.download("same-token", 4096).await,
            Err(crate::http::Error::ForbiddenRemoteCacheWrite)
        ));
        assert!(cache.is_disabled());
        assert!(matches!(
            cache.download("same-token", 4096).await,
            Err(crate::http::Error::ForbiddenRemoteCacheWrite)
        ));

        assert_eq!(recoveries.load(Ordering::SeqCst), 1);
        denied.assert_calls_async(1).await;
        Ok(())
    }
}
