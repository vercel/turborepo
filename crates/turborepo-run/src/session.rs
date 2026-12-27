//! The runtime session: the network client, remote-cache preflight, and cache
//! handles a command opens when it needs to reach outside the process.

use std::{sync::Arc, time::Duration};

use tracing::Instrument;
use turborepo_analytics::{AnalyticsHandle, AnalyticsSink, start_analytics};
use turborepo_api_client::{
    APIAuth, APIClient, ApiSession, CacheClient, CredentialProvider, SharedHttpClient,
};
use turborepo_cache::{AsyncCache, RemoteCache};
use turborepo_log::{Logger, RunEventSender, SinkRegistration};
use turborepo_run_cache::{OutputWatcher, RunCache};
use turborepo_run_context::Workspace;
use turborepo_run_summary::ObservabilityHandle;
use turborepo_scm::{GitState, LazyGitState, SCM};
use turborepo_secret::Credential;
use turborepo_telemetry::{events::generic::GenericEventBuilder, sink::TelemetrySink};
use turborepo_vercel_api::CachingStatusResponse;
use url::Url;

use crate::{
    Error, PendingRepoIndex, RemoteCacheStatus, RemoteCacheUnavailableReason,
    opts::{Opts, RemoteCacheDisabledReason},
};

type RemoteCachePreflight =
    tokio::task::JoinHandle<turborepo_api_client::Result<CachingStatusResponse>>;

pub(crate) trait CacheStatusProbe: Send + Sync + 'static {
    fn check_caching_status(
        &self,
        token: &Credential,
        team_id: Option<&str>,
        team_slug: Option<&str>,
    ) -> impl std::future::Future<Output = turborepo_api_client::Result<CachingStatusResponse>> + Send;
}

impl CacheStatusProbe for APIClient {
    fn check_caching_status(
        &self,
        token: &Credential,
        team_id: Option<&str>,
        team_slug: Option<&str>,
    ) -> impl std::future::Future<Output = turborepo_api_client::Result<CachingStatusResponse>> + Send
    {
        CacheClient::get_caching_status(self, token, team_id, team_slug)
    }
}

/// `read_only_tx` fires if the server reports the token as read-only, which
/// can happen after the run has started; dropping it signals nothing.
pub(crate) fn start_remote_cache_preflight(
    client: impl CacheStatusProbe,
    token: Credential,
    team_id: Option<String>,
    team_slug: Option<String>,
    read_only_tx: tokio::sync::oneshot::Sender<()>,
) -> RemoteCachePreflight {
    tokio::spawn(
        async move {
            let result = client
                .check_caching_status(&token, team_id.as_deref(), team_slug.as_deref())
                .await;
            if result.as_ref().is_ok_and(|response| response.read_only) {
                let _ = read_only_tx.send(());
            }
            result
        }
        .instrument(tracing::info_span!("remote_cache_preflight")),
    )
}

#[tracing::instrument(skip_all)]
pub(crate) async fn resolve_remote_cache_status(
    remote_cache_disabled_reason: Option<RemoteCacheDisabledReason>,
    preflight_handle: Option<RemoteCachePreflight>,
) -> RemoteCacheStatus {
    use turborepo_vercel_api::CachingStatus;

    if let Some(reason) = remote_cache_disabled_reason {
        return RemoteCacheStatus::Disabled(reason);
    }

    let Some(handle) = preflight_handle else {
        return RemoteCacheStatus::Enabled;
    };

    // Wait at most 250ms for the preflight check. This runs concurrently
    // with graph building so in practice it's almost always done by now.
    // If it's not, fall back to "enabled" — the connection warmup still
    // benefits later cache operations.
    let result = tokio::time::timeout(Duration::from_millis(250), handle).await;
    match result {
        Ok(Ok(Ok(response))) => match response.status {
            CachingStatus::Enabled if response.read_only => RemoteCacheStatus::EnabledReadOnly,
            CachingStatus::Enabled => RemoteCacheStatus::Enabled,
            CachingStatus::Disabled => {
                RemoteCacheStatus::Unavailable(RemoteCacheUnavailableReason::DisabledForTeam)
            }
            CachingStatus::OverLimit => {
                RemoteCacheStatus::Unavailable(RemoteCacheUnavailableReason::UsageLimitExceeded)
            }
            CachingStatus::Paused => {
                RemoteCacheStatus::Unavailable(RemoteCacheUnavailableReason::SpendingPaused)
            }
        },
        Ok(Ok(Err(api_err))) => map_api_error_to_status(api_err),
        Ok(Err(_join_err)) => {
            tracing::debug!("Remote cache preflight task panicked; assuming enabled");
            RemoteCacheStatus::Enabled
        }
        Err(_timeout) => {
            tracing::debug!("Remote cache preflight timed out after 250ms; assuming enabled");
            RemoteCacheStatus::Enabled
        }
    }
}

/// A run whose configuration skips remote writes (`remote:r`, the deprecated
/// read-only setting, or `--no-cache`) only reads from the remote cache.
pub(crate) fn apply_configured_read_only(
    status: RemoteCacheStatus,
    remote_write: bool,
) -> RemoteCacheStatus {
    match status {
        RemoteCacheStatus::Enabled if !remote_write => RemoteCacheStatus::EnabledReadOnly,
        status => status,
    }
}

fn map_api_error_to_status(err: turborepo_api_client::Error) -> RemoteCacheStatus {
    use RemoteCacheUnavailableReason::AuthenticationFailed;

    if err.is_auth_rejection() {
        return RemoteCacheStatus::Unavailable(AuthenticationFailed);
    }

    match &err {
        turborepo_api_client::Error::SavedVercelCredentialDestination => {
            RemoteCacheStatus::Unavailable(
                RemoteCacheUnavailableReason::SavedVercelCredentialDestination,
            )
        }
        turborepo_api_client::Error::ReqwestError(e) if e.is_connect() || e.is_timeout() => {
            RemoteCacheStatus::Unavailable(RemoteCacheUnavailableReason::CouldNotConnect)
        }
        turborepo_api_client::Error::HttpStatus { status, .. } => {
            if *status == reqwest::StatusCode::UNAUTHORIZED {
                return RemoteCacheStatus::Unavailable(AuthenticationFailed);
            }
            if *status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return RemoteCacheStatus::Unavailable(
                    RemoteCacheUnavailableReason::UsageLimitExceeded,
                );
            }
            if status.is_server_error() {
                return RemoteCacheStatus::Unavailable(
                    RemoteCacheUnavailableReason::UnexpectedServerError,
                );
            }
            RemoteCacheStatus::Unavailable(RemoteCacheUnavailableReason::CouldNotConnect)
        }
        turborepo_api_client::Error::ReqwestError(e) => {
            if let Some(status) = e.status() {
                // A bare 401 is reported as an authentication failure here, but
                // it is not a rejection: the cache turns a rejection into a
                // permanent disable, which a missing header must not cause.
                if status == reqwest::StatusCode::UNAUTHORIZED {
                    return RemoteCacheStatus::Unavailable(AuthenticationFailed);
                }
                if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    return RemoteCacheStatus::Unavailable(
                        RemoteCacheUnavailableReason::UsageLimitExceeded,
                    );
                }
                if status.is_server_error() {
                    return RemoteCacheStatus::Unavailable(
                        RemoteCacheUnavailableReason::UnexpectedServerError,
                    );
                }
            }
            RemoteCacheStatus::Unavailable(RemoteCacheUnavailableReason::CouldNotConnect)
        }
        turborepo_api_client::Error::CacheDisabled { status, .. } => {
            use turborepo_vercel_api::CachingStatus;
            match status {
                CachingStatus::Disabled => {
                    RemoteCacheStatus::Unavailable(RemoteCacheUnavailableReason::DisabledForTeam)
                }
                CachingStatus::OverLimit => {
                    RemoteCacheStatus::Unavailable(RemoteCacheUnavailableReason::UsageLimitExceeded)
                }
                CachingStatus::Paused => {
                    RemoteCacheStatus::Unavailable(RemoteCacheUnavailableReason::SpendingPaused)
                }
                CachingStatus::Enabled => RemoteCacheStatus::Enabled,
            }
        }
        turborepo_api_client::Error::InvalidJson { .. }
        | turborepo_api_client::Error::UnknownCachingStatus(..)
        | turborepo_api_client::Error::UnknownStatus { .. } => {
            RemoteCacheStatus::Unavailable(RemoteCacheUnavailableReason::UnexpectedServerError)
        }
        _ => RemoteCacheStatus::Unavailable(RemoteCacheUnavailableReason::CouldNotConnect),
    }
}

pub(crate) fn origins_match(url1: &str, url2: &str) -> bool {
    let (Ok(url1), Ok(url2)) = (Url::parse(url1), Url::parse(url2)) else {
        return false;
    };

    if has_userinfo(&url1) || has_userinfo(&url2) {
        return false;
    }

    url1.origin() == url2.origin()
}

fn has_userinfo(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

/// Reduce a URL to its origin before writing it to a log message, dropping
/// userinfo, path, query, and fragment.
fn loggable_origin(url: &str) -> String {
    match Url::parse(url) {
        Ok(url) => url.origin().ascii_serialization(),
        Err(_) => "<invalid URL>".to_string(),
    }
}

/// Whether a command must reject observability configuration that the future
/// flag does not enable. This is shared by every command, including commands
/// that stop before opening a session.
pub(crate) fn validate_observability_config(opts: &Opts) -> Result<(), Error> {
    if let Some(obs_opts) = &opts.experimental_observability
        && obs_opts.otel.is_some()
        && !opts.future_flags.experimental_observability
    {
        return Err(turborepo_config::Error::InvalidExperimentalOtelConfig {
            message: "experimentalObservability.otel is configured but \
                      futureFlags.experimentalObservability is not enabled in turbo.json."
                .to_string(),
        }
        .into());
    }
    Ok(())
}

/// The API client policy shared by the full session and the cache-only handle:
/// full sessions also create a client for linked analytics, while cache-only
/// callers only need one when the remote cache is in use.
fn needs_api_client(opts: &Opts, api_auth: &Option<APIAuth>, linked_analytics: bool) -> bool {
    let linked = api_auth.as_ref().is_some_and(APIAuth::is_linked);
    let remote = opts.cache_opts.cache.remote.should_use() && api_auth.is_some();
    remote || (linked_analytics && linked)
}

/// Starts the native-certificate client warmup before repository discovery so
/// a later client selection does not fall back to bundled roots while system
/// roots are still loading.
pub(crate) fn warm_http_client(
    opts: &Opts,
    api_auth: &Option<APIAuth>,
    http_client: &SharedHttpClient,
    linked_analytics: bool,
) {
    if needs_api_client(opts, api_auth, linked_analytics) {
        http_client.activate();
    }
}

async fn resolve_api_client(
    opts: &Opts,
    api_auth: &Option<APIAuth>,
    http_client: &SharedHttpClient,
    version: &'static str,
    linked_analytics: bool,
) -> Result<Option<APIClient>, Error> {
    if !needs_api_client(opts, api_auth, linked_analytics) {
        return Ok(None);
    }

    http_client.activate();
    let http_client = http_client.get_or_init().await?;
    let timeout = opts.api_client_opts.timeout;
    let upload_timeout = opts.api_client_opts.upload_timeout;

    Ok(Some(APIClient::new_with_client(
        http_client,
        &opts.api_client_opts.api_url,
        (timeout > 0).then(|| Duration::from_secs(timeout)),
        (upload_timeout > 0).then(|| Duration::from_secs(upload_timeout)),
        version,
        opts.api_client_opts.preflight,
    )))
}

/// The cache handle a command keeps when it needs turbo's cache without the
/// rest of a run session. `turbo trace` uses one for its graph transport, and
/// commands that do not run tasks keep one only when task access needs it.
#[derive(Clone)]
pub struct CacheHandle {
    async_cache: AsyncCache,
    scm_state: LazyGitState,
    preflight_handle: Arc<std::sync::Mutex<Option<RemoteCachePreflight>>>,
    remote_cache_disabled_reason: Option<RemoteCacheDisabledReason>,
    remote_write: bool,
}

impl CacheHandle {
    pub(crate) async fn open(
        workspace: &Workspace,
        opts: &Opts,
        api_auth: Option<APIAuth>,
        credential_provider: Arc<dyn CredentialProvider>,
        http_client: &SharedHttpClient,
    ) -> Result<Self, Error> {
        let api_client =
            resolve_api_client(opts, &api_auth, http_client, workspace.version, false).await?;
        let session = api_auth.map(|auth| ApiSession::new(auth, credential_provider.clone()));
        open_cache_with_client(workspace, opts, api_client, session, None)
    }

    /// The cache underneath, for artifacts that are not task outputs.
    pub fn async_cache(&self) -> &AsyncCache {
        &self.async_cache
    }

    pub(crate) fn scm_state(&self) -> &LazyGitState {
        &self.scm_state
    }

    pub(crate) async fn resolve_remote_cache_status(&mut self) -> RemoteCacheStatus {
        let preflight = self
            .preflight_handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let status =
            resolve_remote_cache_status(self.remote_cache_disabled_reason, preflight).await;
        apply_configured_read_only(status, self.remote_write)
    }
}

fn open_cache_with_client(
    workspace: &Workspace,
    opts: &Opts,
    api_client: Option<APIClient>,
    session: Option<ApiSession>,
    run_events: Option<RunEventSender>,
) -> Result<CacheHandle, Error> {
    let (read_only_tx, read_only_rx) = tokio::sync::oneshot::channel();
    let preflight_handle = if opts.remote_cache_disabled_reason.is_none() {
        if let (Some(client), Some(session)) = (api_client.clone(), session.as_ref()) {
            let auth = session.auth();
            Some(start_remote_cache_preflight(
                client,
                auth.token,
                auth.team_id,
                auth.team_slug,
                read_only_tx,
            ))
        } else {
            None
        }
    } else {
        None
    };

    let remote = api_client
        .zip(session)
        .map(|(client, session)| RemoteCache { client, session });
    let async_cache = {
        let _span = tracing::info_span!("async_cache_new").entered();
        AsyncCache::new(&opts.cache_opts, &workspace.repo_root, remote, run_events)?
    };
    // Apply a read-only status whenever the preflight resolves, without
    // delaying the run on it. Uploads that start afterwards are skipped.
    if preflight_handle.is_some() {
        let async_cache = async_cache.clone();
        tokio::spawn(async move {
            if read_only_rx.await.is_ok() {
                async_cache.disable_remote_writes();
            }
        });
    }

    Ok(CacheHandle {
        async_cache,
        scm_state: LazyGitState::new(),
        preflight_handle: Arc::new(std::sync::Mutex::new(preflight_handle)),
        remote_cache_disabled_reason: opts.remote_cache_disabled_reason,
        remote_write: opts.cache_opts.cache.remote.write,
    })
}

pub(crate) struct RunSessionInput<'a> {
    pub workspace: &'a Workspace,
    pub run_telemetry: &'a GenericEventBuilder,
    pub opts: &'a Opts,
    pub api_auth: Option<APIAuth>,
    pub credential_provider: Arc<dyn CredentialProvider>,
    pub http_client: &'a SharedHttpClient,
    pub scm: &'a SCM,
    pub repo_index: &'a PendingRepoIndex,
    pub output_watcher: Option<Arc<dyn OutputWatcher>>,
    pub capture_scm_state: bool,
}

/// What a command reaches outside the process while it executes.
#[derive(Clone)]
pub struct RunSession {
    cache: CacheHandle,
    run_cache: Arc<RunCache>,
    observability_handle: Option<ObservabilityHandle>,
    run_events: RunEventSender,
    _analytics_registration: Option<Arc<SinkRegistration>>,
    telemetry_sink: Arc<TelemetrySink>,
    _telemetry_registration: Arc<SinkRegistration>,
    _observability_registration: Option<Arc<SinkRegistration>>,
}

impl RunSession {
    pub(crate) async fn open(
        input: RunSessionInput<'_>,
    ) -> Result<(Self, Option<AnalyticsHandle>), Error> {
        let RunSessionInput {
            workspace,
            run_telemetry,
            opts,
            api_auth,
            credential_provider,
            http_client,
            scm,
            repo_index,
            output_watcher,
            capture_scm_state,
        } = input;

        let api_client =
            resolve_api_client(opts, &api_auth, http_client, workspace.version, true).await?;
        let session = api_auth.map(|auth| ApiSession::new(auth, credential_provider));
        let logger =
            turborepo_log::global_logger().unwrap_or_else(|| Arc::new(Logger::new(Vec::new())));
        let run_events = RunEventSender::new(logger);
        let telemetry_sink = Arc::new(TelemetrySink::new(run_telemetry.clone()));
        let telemetry_registration = Arc::new(run_events.add_sink(telemetry_sink.clone()));
        let (analytics_handle, analytics_registration) = session
            .as_ref()
            .filter(|session| session.auth().is_linked())
            .and_then(|session| {
                api_client.clone().map(|api_client| {
                    let (sender, handle) = start_analytics(session.clone(), api_client);
                    let registration = run_events.add_sink(Arc::new(AnalyticsSink::new(sender)));
                    (handle, Arc::new(registration))
                })
            })
            .unzip();

        let cache = open_cache_with_client(
            workspace,
            opts,
            api_client,
            session.clone(),
            Some(run_events.clone()),
        )?;
        let scm_state = cache.scm_state().clone();
        let scm_state_task = capture_scm_state.then(|| {
            let scm = scm.clone();
            let repo_root = workspace.repo_root.clone();
            tokio::task::spawn_blocking(move || {
                let _span = tracing::info_span!("capture_scm_sha").entered();
                scm.get_current_sha(&repo_root).ok()
            })
        });

        let run_cache = Arc::new(RunCache::new(
            cache.async_cache().clone(),
            &workspace.repo_root,
            opts.runcache_opts,
            &opts.cache_opts,
            output_watcher,
            workspace.color_config,
            opts.run_opts.dry_run.is_some(),
            scm_state.clone(),
            run_events.clone(),
        ));

        let observability_handle = opts
            .experimental_observability
            .as_ref()
            .and_then(|obs_opts| {
                let auth = session.as_ref().map(ApiSession::auth);
                let token = obs_opts.otel.as_ref().and_then(|otel| {
                    if !otel.use_remote_cache_token.unwrap_or(false) {
                        return None;
                    }
                    let endpoint = otel.endpoint.as_deref().unwrap_or("");
                    let api_url = &opts.api_client_opts.api_url;
                    if !origins_match(endpoint, api_url) {
                        tracing::warn!(
                            "use_remote_cache_token is enabled but the OTEL endpoint origin ({}) \
                             does not match the API URL origin ({}). Skipping cache token \
                             injection to prevent sending credentials to an unrelated endpoint.",
                            loggable_origin(endpoint),
                            loggable_origin(api_url)
                        );
                        return None;
                    }
                    let credential = &auth.as_ref()?.token;
                    if let Ok(url) = Url::parse(endpoint) {
                        if let Err(error) =
                            turborepo_api_client::validate_credential_destination(credential, &url)
                        {
                            tracing::warn!("Skipping OTEL cache token injection: {error}");
                            return None;
                        }
                    } else {
                        return None;
                    }
                    Some(credential)
                });
                turborepo_run_summary::observability::Handle::try_init(obs_opts, token)
            });
        let observability_registration = observability_handle
            .as_ref()
            .map(|handle| Arc::new(run_events.add_sink(handle.sink())));

        if let Some(scm_state_task) = scm_state_task {
            let scm_state = scm_state.clone();
            let scm = scm.clone();
            let repo_index = repo_index.clone();
            tokio::spawn(
                async move {
                    let sha = scm_state_task.await.ok().flatten();
                    let repo_index = repo_index.get().await;
                    let dirty_hash =
                        tokio::task::spawn_blocking(move || match repo_index.as_deref() {
                            Some(repo_index) => scm.get_dirty_hash_from_repo_index(repo_index),
                            None => scm.get_dirty_hash(),
                        })
                        .await
                        .ok()
                        .flatten();
                    let state = if sha.is_some() || dirty_hash.is_some() {
                        Some(GitState { sha, dirty_hash })
                    } else {
                        None
                    };
                    scm_state.resolve(state);
                }
                .instrument(tracing::info_span!("capture_scm_state")),
            );
        } else {
            scm_state.resolve(None);
        }

        Ok((
            Self {
                cache,
                run_cache,
                observability_handle,
                run_events,
                _analytics_registration: analytics_registration,
                telemetry_sink,
                _telemetry_registration: telemetry_registration,
                _observability_registration: observability_registration,
            },
            analytics_handle,
        ))
    }

    pub(crate) fn cache(&self) -> &CacheHandle {
        &self.cache
    }

    pub(crate) fn run_cache(&self) -> &Arc<RunCache> {
        &self.run_cache
    }

    pub(crate) fn observability_handle(&self) -> Option<&ObservabilityHandle> {
        self.observability_handle.as_ref()
    }

    pub(crate) fn run_events(&self) -> &RunEventSender {
        &self.run_events
    }

    pub(crate) fn set_run_telemetry(&self, run_telemetry: GenericEventBuilder) {
        self.telemetry_sink.set_run_parent(run_telemetry);
    }

    pub(crate) async fn resolve_remote_cache_status(&mut self) -> RemoteCacheStatus {
        self.cache.resolve_remote_cache_status().await
    }
}

#[cfg(test)]
mod tests {
    use super::loggable_origin;

    #[test]
    fn loggable_origin_drops_credentials_and_paths() {
        assert_eq!(
            loggable_origin("https://user:pass@otel.example:4318/v1/metrics?token=secret#frag"),
            "https://otel.example:4318"
        );
        assert_eq!(
            loggable_origin("https://api.vercel.com/query?token=secret"),
            "https://api.vercel.com"
        );
    }

    #[test]
    fn loggable_origin_hides_invalid_urls() {
        assert_eq!(loggable_origin("not a url?token=secret"), "<invalid URL>");
    }
}
