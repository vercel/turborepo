//! The options of one run, resolved from flags, environment, and configuration.

use serde::Serialize;
use thiserror::Error;
use tracing::debug;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
use turborepo_api_client::APIAuth;
use turborepo_cache::{CacheOpts, RemoteCacheOpts};
use turborepo_config::{CONFIG_FILE, CacheDirResult, ConfigurationOptions};
use turborepo_turbo_json::FutureFlags;
use turborepo_types::{
    APIClientOpts, ContinueMode, DryRunMode, EnvMode, GraphOpts, LogOrder, LogPrefix,
    OutputLogsMode, OutputPlan, OutputRequest, RepoOpts, ResolvedLogOrder, ResolvedLogPrefix,
    RunCacheOpts, ScopeOpts, TaskArgs, TuiOpts,
};

pub const DEFAULT_CACHE_WORKERS: u32 = 10;

/// Parser-agnostic command invocation consumed while resolving [`Opts`].
///
/// Callers fill this from the parsed command-line arguments. [`Opts::new`]
/// reads it once, so every option has one declaration and one resolution path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunInvocation {
    pub graph: Option<String>,
    pub parallel: bool,
    pub dry_run: Option<DryRunMode>,
    pub no_cache: bool,
    pub cache_workers: u32,
    pub output_logs: Option<OutputLogsMode>,
    pub log_prefix: LogPrefix,
    pub json: bool,
    pub log_file: Option<Option<String>>,
    pub tasks: Vec<String>,
    pub framework_inference: Option<bool>,
    pub continue_execution: ContinueMode,
    pub pass_through_args: Vec<String>,
    pub only: bool,
    pub single_package: bool,
    pub affected: bool,
    pub global_deps: Vec<String>,
    pub pkg_inference_root: Option<String>,
    pub filter: Vec<String>,
}

impl Default for RunInvocation {
    fn default() -> Self {
        Self {
            graph: None,
            parallel: false,
            dry_run: None,
            no_cache: false,
            cache_workers: DEFAULT_CACHE_WORKERS,
            output_logs: None,
            log_prefix: LogPrefix::default(),
            json: false,
            log_file: None,
            tasks: Vec::new(),
            framework_inference: None,
            continue_execution: ContinueMode::default(),
            pass_through_args: Vec::new(),
            only: false,
            single_package: false,
            affected: false,
            global_deps: Vec::new(),
            pkg_inference_root: None,
            filter: Vec::new(),
        }
    }
}

/// Ambient environment facts read at the command entry point so [`Opts::new`]
/// resolves options without reading the process environment directly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ambient {
    /// Whether `TURBO_TOKEN` is set to a non-empty value in the environment.
    pub has_turbo_token: bool,
    /// The constant identifying the detected CI vendor (such as
    /// `"GITHUB_ACTIONS"`), when running under a recognized CI provider.
    pub ci_vendor_constant: Option<&'static str>,
}

/// Why remote caching was disabled by local configuration.
/// Determined during opts resolution — no network call required.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum RemoteCacheDisabledReason {
    /// User never opted in: no token, no team.
    NotLinked,
    /// TURBO_TOKEN env var is set but no team is configured.
    /// The token gets effectively ignored because `is_linked` returns false.
    TokenWithoutTeam,
    /// `remoteCache.enabled: false` in turbo.json.
    InConfig,
    /// CLI flags (e.g. `--cache=local:rw`, or `--no-cache` + `--force`)
    /// disabled both remote read and write.
    ByFlags,
    /// The cache config (via `TURBO_CACHE` or `--cache`) explicitly requests
    /// remote caching, but no credentials are configured.
    RequestedWithoutCredentials,
    /// A team is configured, no Turborepo token was found, and Vercel CLI is
    /// using a device-bound DPoP login that Turborepo cannot reuse.
    VercelDpopLogin,
    /// Remote caching was explicitly requested without credentials, and Vercel
    /// CLI is using a device-bound DPoP login.
    RequestedWithVercelDpopLogin,
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("Expected `run` command.")]
    ExpectedRun,
    #[error(transparent)]
    ParseFloat(#[from] std::num::ParseFloatError),
    #[error(
        "Invalid percentage value for `--concurrency` flag. This should be a percentage of CPU \
         cores, between 1% and 100%: {0}"
    )]
    InvalidConcurrencyPercentage(f64),
    #[error(
        "Invalid value for `--concurrency` flag. This should be a positive integer greater than \
         or equal to 1: {0}"
    )]
    ConcurrencyOutOfBounds(String),
    #[error(
        "Cannot set `cache` config and other cache options (`force`, `remoteOnly`, \
         `remoteCacheReadOnly`) at the same time."
    )]
    OverlappingCacheOptions,
    #[error("Invalid cacheMaxAge: {0}")]
    CacheMaxAge(String),
    #[error("Invalid cacheMaxSize: {0}")]
    CacheMaxSize(String),
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
    #[error(transparent)]
    Config(#[from] turborepo_config::Error),
}

/// The fully resolved options for Turborepo. This is the combination of config,
/// including all the layers (env, args, defaults, etc.), and the command line
/// arguments.
#[derive(Debug, Clone, Serialize)]
pub struct Opts {
    pub repo_opts: RepoOpts,
    pub api_client_opts: APIClientOpts,
    /// The API credential resolved from configuration, built once so consumers
    /// read it instead of rebuilding an [`APIAuth`] from `api_client_opts`.
    #[serde(skip)]
    pub api_auth: Option<APIAuth>,
    pub cache_opts: CacheOpts,
    pub run_opts: RunOpts,
    pub runcache_opts: RunCacheOpts,
    pub scope_opts: ScopeOpts,
    /// Source-control base ref resolved from configuration, when set.
    pub scm_base: Option<String>,
    /// Source-control head ref resolved from configuration, when set.
    pub scm_head: Option<String>,
    pub tui_opts: TuiOpts,
    pub future_flags: FutureFlags,
    pub experimental_observability: Option<turborepo_config::ExperimentalObservabilityOptions>,
    /// Pre-resolved git root from worktree detection, if available.
    /// Allows `SCM::new` to skip its own `git rev-parse` subprocess.
    pub git_root: Option<AbsoluteSystemPathBuf>,
    /// If remote caching is disabled, this captures the reason.
    /// `None` means remote caching is enabled (by local config).
    pub remote_cache_disabled_reason: Option<RemoteCacheDisabledReason>,
}

impl Opts {
    /// The base ref from configuration (`TURBO_SCM_BASE` or a config file).
    pub fn scm_base(&self) -> Option<&str> {
        self.scm_base.as_deref()
    }

    /// The head ref from configuration (`TURBO_SCM_HEAD` or a config file).
    pub fn scm_head(&self) -> Option<&str> {
        self.scm_head.as_deref()
    }

    /// Return these options with single-package mode set to the mode discovery
    /// resolved from the repository's execution scopes. A repository with
    /// other scopes vetoes a requested single-package run, so the resolved
    /// mode is a new value rather than a write to the requested option.
    pub fn with_single_package(self, single_package: bool) -> Self {
        Self {
            run_opts: RunOpts {
                single_package,
                ..self.run_opts
            },
            ..self
        }
    }

    pub fn synthesize_command(&self) -> String {
        let mut cmd = format!("turbo run {}", self.run_opts.tasks.join(" "));
        for pattern in &self.scope_opts.filter_patterns {
            cmd.push_str(" --filter=");
            cmd.push_str(pattern);
        }

        if self.scope_opts.affected_range.is_some() {
            cmd.push_str(" --affected");
        }

        if self.run_opts.parallel {
            cmd.push_str(" --parallel");
        }

        match self.run_opts.continue_on_error {
            ContinueMode::Always => cmd.push_str(" --continue=always"),
            ContinueMode::DependenciesSuccessful => {
                cmd.push_str(" --continue=dependencies-successful")
            }
            _ => (),
        }

        if let Some(dry) = self.run_opts.dry_run {
            match dry {
                DryRunMode::Json => cmd.push_str(" --dry=json"),
                DryRunMode::Text => cmd.push_str(" --dry"),
            }
        }

        if self.run_opts.only {
            cmd.push_str(" --only");
        }

        if !self.run_opts.pass_through_args.is_empty() {
            cmd.push_str(" -- ");
            cmd.push_str(&self.run_opts.pass_through_args.join(" "));
        }

        cmd
    }
}

impl Opts {
    #[expect(
        clippy::result_large_err,
        reason = "preserve structured config errors in run option resolution"
    )]
    pub fn new(
        repo_root: &AbsoluteSystemPath,
        invocation: &RunInvocation,
        config: ConfigurationOptions,
        ambient: Ambient,
    ) -> Result<Self, Error> {
        let api_client_opts = api_client_opts_from_config(&config);
        let api_auth = api_auth_from(&api_client_opts);

        // Resolve cache directory once to avoid duplicate git process spawning.
        // This is used by both RunOpts and CacheOpts.
        let cache_dir_result = config.resolve_cache_dir(repo_root);
        debug!(
            "Opts::new cache_dir_result: path={}, is_shared_worktree={}",
            cache_dir_result.path, cache_dir_result.is_shared_worktree
        );

        let scm_base = config.scm_base().map(str::to_owned);
        let scm_head = config.scm_head().map(str::to_owned);
        let log_file_path =
            resolve_log_file_path(repo_root, invocation.log_file.as_ref(), config.log_file());
        let inputs = OptsInputs {
            repo_root,
            invocation,
            config: &config,
            api_auth: &api_auth,
            ambient,
            cache_dir_result: &cache_dir_result,
            log_file_path: log_file_path.as_deref(),
        };
        let run_opts = RunOpts::try_from(inputs)?;
        let cache_opts = CacheOpts::try_from(inputs)?;
        let scope_opts = scope_opts_from_inputs(inputs, scm_base.as_deref(), scm_head.as_deref())?;
        let runcache_opts = RunCacheOpts::from(inputs);
        let repo_opts = RepoOpts::from(inputs);
        let tui_opts = TuiOpts::from(inputs);
        let future_flags = config.future_flags();
        let experimental_observability = config.experimental_observability().cloned();

        let remote_cache_disabled_reason = if !cache_opts.cache.remote.should_use() {
            let is_linked = turborepo_api_client::is_linked(&api_auth);
            if !is_linked {
                let has_token_env = api_auth.is_some() && ambient.has_turbo_token;
                let has_team =
                    api_client_opts.team_id.is_some() || api_client_opts.team_slug.is_some();
                let user_requested_remote = config
                    .cache()
                    .map(|c| c.remote.should_use())
                    .unwrap_or(false);
                if has_token_env {
                    Some(RemoteCacheDisabledReason::TokenWithoutTeam)
                } else if config.vercel_dpop_login_detected() && has_team {
                    Some(RemoteCacheDisabledReason::VercelDpopLogin)
                } else if user_requested_remote {
                    if config.vercel_dpop_login_detected() {
                        Some(RemoteCacheDisabledReason::RequestedWithVercelDpopLogin)
                    } else {
                        Some(RemoteCacheDisabledReason::RequestedWithoutCredentials)
                    }
                } else {
                    Some(RemoteCacheDisabledReason::NotLinked)
                }
            } else if config.enabled == Some(false) {
                Some(RemoteCacheDisabledReason::InConfig)
            } else {
                // Linked and enabled in config, but remote cache is still disabled.
                // This means CLI flags (--no-cache + --force, or --cache=local:rw)
                // disabled both remote read and write.
                Some(RemoteCacheDisabledReason::ByFlags)
            }
        } else {
            None
        };

        Ok(Self {
            repo_opts,
            run_opts,
            cache_opts,
            scope_opts,
            scm_base,
            scm_head,
            runcache_opts,
            api_client_opts,
            api_auth,
            tui_opts,
            future_flags,
            git_root: cache_dir_result.git_root,
            experimental_observability,
            remote_cache_disabled_reason,
        })
    }
}

/// Resolve the log file path from the config layers.
///
/// Priority: CLI flag (`--log-file`) > turbo.json/env (`logFile` /
/// `TURBO_LOG_FILE`).
fn resolve_log_file_path(
    repo_root: &AbsoluteSystemPath,
    cli_flag: Option<&Option<String>>,
    config_value: Option<&turborepo_config::LogFileConfig>,
) -> Option<AbsoluteSystemPathBuf> {
    // CLI: --log-file (present with no value → default, with value → custom)
    if let Some(maybe_path) = cli_flag {
        return Some(match maybe_path {
            Some(path) => resolve_path_relative_to_root(repo_root, path),
            None => default_log_file_path(repo_root),
        });
    }

    // turbo.json / env var (merged by the config layer)
    match config_value {
        Some(turborepo_config::LogFileConfig::Enabled) => Some(default_log_file_path(repo_root)),
        Some(turborepo_config::LogFileConfig::Path(path)) => {
            Some(resolve_path_relative_to_root(repo_root, path))
        }
        None => None,
    }
}

fn resolve_path_relative_to_root(
    repo_root: &AbsoluteSystemPath,
    path: &str,
) -> AbsoluteSystemPathBuf {
    let joined = repo_root.as_std_path().join(path);

    let resolved = match AbsoluteSystemPathBuf::new(joined.to_string_lossy().to_string()) {
        Ok(p) => p,
        Err(_) => {
            tracing::warn!(
                "Invalid structured log path '{}', using default location",
                path
            );
            return default_log_file_path(repo_root);
        }
    };

    match confine_to_root(repo_root, resolved) {
        Some(resolved) => resolved,
        None => {
            tracing::warn!(
                "Structured log path '{}' escapes the repository root, using default location",
                path
            );
            default_log_file_path(repo_root)
        }
    }
}

/// Normalizes `resolved` and confirms that it stays under `repo_root` once the
/// filesystem resolves it.
///
/// The components are normalized before the comparison because a `..` can hide
/// behind a directory that does not exist yet: `missing/../../outside` only
/// becomes a traversal once `missing` is created. The deepest existing
/// ancestor is then canonicalized, since that is the path a later
/// `create_dir_all` and open actually resolve through, and a symlinked
/// directory can point outside the repository.
///
/// Both sides are compared as the filesystem resolves them, never as they are
/// spelled. The root arrives already resolved, because the caller resolves it
/// (a macOS temporary directory is `/private/var` to the filesystem, and the
/// CLI resolves the root on Windows), while a configured path keeps the
/// spelling it was written with.
fn confine_to_root(
    repo_root: &AbsoluteSystemPath,
    resolved: AbsoluteSystemPathBuf,
) -> Option<AbsoluteSystemPathBuf> {
    let resolved = resolved.clean().ok()?;
    let repo_root_real = repo_root.to_realpath().ok()?;

    let mut existing: &AbsoluteSystemPath = &resolved;
    while !existing.exists() {
        existing = existing.parent()?;
    }

    let existing_real = existing.to_realpath().ok()?;

    repo_root_real.contains(&existing_real).then_some(resolved)
}

fn default_log_file_path(repo_root: &AbsoluteSystemPath) -> AbsoluteSystemPathBuf {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    repo_root.join_components(&[".turbo", "logs", &format!("{millis}.json")])
}

#[derive(Debug, Clone, Copy)]
struct OptsInputs<'a> {
    repo_root: &'a AbsoluteSystemPath,
    invocation: &'a RunInvocation,
    config: &'a ConfigurationOptions,
    api_auth: &'a Option<APIAuth>,
    ambient: Ambient,
    /// Pre-computed cache directory result to avoid duplicate git process
    /// spawning. This is computed once in `Opts::new()` and shared by
    /// `RunOpts` and `CacheOpts`.
    cache_dir_result: &'a CacheDirResult,
    /// Resolved log file path, if enabled via `--log-file`, `logFile` in
    /// turbo.json, or `TURBO_LOG_FILE` env var.
    log_file_path: Option<&'a AbsoluteSystemPath>,
}

impl<'a> From<OptsInputs<'a>> for RunCacheOpts {
    fn from(inputs: OptsInputs<'a>) -> Self {
        RunCacheOpts {
            task_output_logs_override: inputs.invocation.output_logs,
            errors_only_show_hash: inputs.config.future_flags().errors_only_show_hash,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct RunOpts {
    pub tasks: Vec<String>,
    pub concurrency: u32,
    pub parallel: bool,
    pub env_mode: EnvMode,
    /// Whether using shared cache from main worktree (for user messaging).
    pub is_shared_worktree_cache: bool,
    // Whether or not to infer the framework for each workspace.
    pub framework_inference: bool,
    pub continue_on_error: ContinueMode,
    pub pass_through_args: Vec<String>,
    pub only: bool,
    pub dry_run: Option<DryRunMode>,
    pub graph: Option<GraphOpts>,
    pub single_package: bool,
    pub log_prefix: ResolvedLogPrefix,
    pub summarize: bool,
    pub is_github_actions: bool,
    /// How this run's output reaches the screen and its log files.
    pub output: OutputPlan,
}

impl RunOpts {
    pub fn task_args(&self) -> TaskArgs<'_> {
        TaskArgs::new(&self.pass_through_args, &self.tasks)
    }
}

/// The repository options the resolved configuration selects.
pub fn repo_opts_from_config(
    repo_root: &AbsoluteSystemPath,
    config: &ConfigurationOptions,
) -> RepoOpts {
    let root_turbo_json_path = config
        .root_turbo_json_path(repo_root)
        .unwrap_or_else(|_| repo_root.join_component(CONFIG_FILE));

    RepoOpts {
        root_turbo_json_path,
        allow_no_package_manager: config.allow_no_package_manager(),
        allow_no_turbo_json: config.allow_no_turbo_json(),
    }
}

impl<'a> From<OptsInputs<'a>> for RepoOpts {
    fn from(inputs: OptsInputs<'a>) -> Self {
        repo_opts_from_config(inputs.repo_root, inputs.config)
    }
}

const DEFAULT_CONCURRENCY: u32 = 10;

impl<'a> TryFrom<OptsInputs<'a>> for RunOpts {
    type Error = self::Error;

    fn try_from(inputs: OptsInputs) -> Result<Self, Self::Error> {
        let concurrency = inputs
            .config
            .concurrency
            .as_deref()
            .map(parse_concurrency)
            .transpose()?
            .unwrap_or(DEFAULT_CONCURRENCY);

        let graph = inputs.invocation.graph.as_deref().map(|file| match file {
            "" => GraphOpts::Stdout,
            f => GraphOpts::File(f.to_string()),
        });

        let (is_github_actions, log_order, log_prefix) = match inputs.config.log_order() {
            LogOrder::Auto if inputs.ambient.ci_vendor_constant == Some("GITHUB_ACTIONS") => (
                true,
                ResolvedLogOrder::Grouped,
                match inputs.invocation.log_prefix {
                    LogPrefix::Task => ResolvedLogPrefix::Task,
                    _ => ResolvedLogPrefix::None,
                },
            ),

            // Streaming is the default behavior except when running on GitHub Actions
            LogOrder::Auto | LogOrder::Stream => (
                false,
                ResolvedLogOrder::Stream,
                inputs.invocation.log_prefix.into(),
            ),
            LogOrder::Grouped => (
                false,
                ResolvedLogOrder::Grouped,
                inputs.invocation.log_prefix.into(),
            ),
        };

        // A run's output is resolved once, so the `--json` overrides of the
        // log order and the presenter live in one place rather than here and
        // at the sink call sites.
        let output = OutputPlan::resolve(OutputRequest {
            json: inputs.invocation.json,
            dry_run: inputs.invocation.dry_run,
            graph: graph.as_ref(),
            presenter: inputs.config.ui(),
            log_order,
            log_file: inputs.log_file_path,
        });

        Ok(Self {
            tasks: inputs.invocation.tasks.clone(),
            log_prefix,
            summarize: inputs.config.run_summary(),
            framework_inference: inputs.invocation.framework_inference.unwrap_or(true),
            concurrency,
            parallel: inputs.invocation.parallel,
            continue_on_error: inputs.invocation.continue_execution,
            pass_through_args: inputs.invocation.pass_through_args.clone(),
            only: inputs.invocation.only,
            single_package: inputs.invocation.single_package,
            graph,
            dry_run: inputs.invocation.dry_run,
            env_mode: inputs.config.env_mode(),
            is_shared_worktree_cache: inputs.cache_dir_result.is_shared_worktree,
            is_github_actions,
            output,
        })
    }
}

#[expect(
    clippy::result_large_err,
    reason = "retain the existing run-option error type for invalid concurrency"
)]
fn parse_concurrency(concurrency_raw: &str) -> Result<u32, self::Error> {
    if let Some(percent) = concurrency_raw.strip_suffix('%') {
        let percent = percent.parse::<f64>()?;
        return if percent > 0.0 && percent.is_finite() {
            let num_cpus = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1);
            Ok((num_cpus as f64 * percent / 100.0).max(1.0) as u32)
        } else {
            Err(Error::InvalidConcurrencyPercentage(percent))
        };
    }
    match concurrency_raw.parse::<u32>() {
        Ok(concurrency) if concurrency >= 1 => Ok(concurrency),
        Ok(_) | Err(_) => Err(Error::ConcurrencyOutOfBounds(concurrency_raw.to_string())),
    }
}

/// Create ScopeOpts from OptsInputs.
///
/// This is a helper function since we can't implement `TryFrom` for a foreign
/// type.
#[expect(
    clippy::result_large_err,
    reason = "scope options preserve structured config errors"
)]
fn scope_opts_from_inputs(
    inputs: OptsInputs<'_>,
    scm_base: Option<&str>,
    scm_head: Option<&str>,
) -> Result<ScopeOpts, Error> {
    let pkg_inference_root = inputs
        .invocation
        .pkg_inference_root
        .as_ref()
        .map(AnchoredSystemPathBuf::from_raw)
        .transpose()?;

    let affected_range = inputs
        .invocation
        .affected
        .then(|| (scm_base.map(str::to_owned), scm_head.map(str::to_owned)));

    Ok(ScopeOpts {
        global_deps: inputs.invocation.global_deps.clone(),
        pkg_inference_root,
        affected_range,
        filter_patterns: inputs.invocation.filter.clone(),
    })
}

/// The API client options the resolved configuration selects.
pub fn api_client_opts_from_config(config: &ConfigurationOptions) -> APIClientOpts {
    let api_url = config.api_url().to_string();
    let timeout = config.timeout();
    let upload_timeout = config.upload_timeout();
    let preflight = config.preflight();
    let token = config.credential().cloned();
    let team_id = config.team_id().map(|s| s.to_string());
    let team_slug = config.team_slug().map(|s| s.to_string());
    let login_url = config.login_url().to_string();
    let sso_login_callback_port = config.sso_login_callback_port();
    let vercel_dpop_login_detected = config.vercel_dpop_login_detected();

    APIClientOpts {
        api_url,
        api_url_source: config.api_url_source(),
        timeout,
        upload_timeout,
        token,
        team_id,
        team_slug,
        login_url,
        login_url_source: config.login_url_source(),
        preflight,
        sso_login_callback_port,
        vercel_dpop_login_detected,
    }
}

/// The credential described by resolved API client options.
///
/// A team without a token is not a credential: `APIAuth` always carries a
/// token, and a team alone leaves the remote cache unlinked.
fn api_auth_from(api_client_opts: &APIClientOpts) -> Option<APIAuth> {
    let token = api_client_opts.token.as_ref()?;
    Some(APIAuth {
        team_id: api_client_opts.team_id.clone(),
        token: token.clone(),
        team_slug: api_client_opts.team_slug.clone(),
    })
}

impl<'a> TryFrom<OptsInputs<'a>> for CacheOpts {
    type Error = self::Error;

    fn try_from(inputs: OptsInputs<'a>) -> Result<Self, Self::Error> {
        let is_linked = turborepo_api_client::is_linked(inputs.api_auth);
        let cache = inputs.config.cache();
        let has_old_cache_config = inputs.config.remote_only()
            || inputs.invocation.no_cache
            || inputs.config.remote_cache_read_only();

        if has_old_cache_config && cache.is_some() {
            return Err(Error::OverlappingCacheOptions);
        }

        // defaults to fully enabled cache
        let mut cache = cache.unwrap_or_default();

        if inputs.config.remote_only() {
            cache.local.read = false;
            cache.local.write = false;
        }

        if inputs.config.force() {
            cache.local.read = false;
            cache.remote.read = false;
        }

        if inputs.invocation.no_cache {
            cache.local.write = false;
            cache.remote.write = false;
        }

        if !is_linked {
            cache.remote.read = false;
            cache.remote.write = false;
        } else if let Some(false) = inputs.config.enabled {
            // We're linked, but if the user has explicitly disabled remote cache
            cache.remote.read = false;
            cache.remote.write = false;
        };

        if inputs.config.remote_cache_read_only() {
            cache.remote.write = false;
        }

        // Note that we don't currently use the team_id value here. In the future, we
        // should probably verify that we only use the signature value when the
        // configured team_id matches the final resolved team_id.
        let unused_remote_cache_opts_team_id =
            inputs.config.team_id().map(|team_id| team_id.to_string());
        let signature = inputs.config.signature();
        let enforce_signature_key_length = inputs.config.future_flags().longer_signature_key;
        let remote_cache_opts = Some(RemoteCacheOpts::new(
            unused_remote_cache_opts_team_id,
            signature,
            enforce_signature_key_length,
        ));

        let cache_max_age = inputs
            .config
            .cache_max_age()
            .map(turborepo_cache::duration::parse_human_duration)
            .transpose()
            .map_err(|e| Error::CacheMaxAge(e.to_string()))?
            .filter(|d| !d.is_zero());

        let cache_max_size = inputs
            .config
            .cache_max_size()
            .map(turborepo_cache::size::parse_human_size)
            .transpose()
            .map_err(|e| Error::CacheMaxSize(e.to_string()))?
            .filter(|&s| s > 0);

        let cache_opts = CacheOpts {
            // Use pre-computed cache directory to avoid duplicate git process spawning
            cache_dir: inputs.cache_dir_result.path.clone(),
            cache,
            workers: inputs.invocation.cache_workers,
            remote_cache_opts,
            cache_max_age,
            cache_max_size,
        };
        debug!("CacheOpts created with cache_dir={}", cache_opts.cache_dir);
        Ok(cache_opts)
    }
}

impl<'a> From<OptsInputs<'a>> for TuiOpts {
    fn from(inputs: OptsInputs) -> Self {
        TuiOpts {
            scrollback_length: inputs.config.tui_scrollback_length(),
        }
    }
}

#[cfg(test)]
mod test {
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_cache::{CacheActions, CacheConfig, CacheOpts};
    use turborepo_config::{CONFIG_FILE, ConfigurationOptions, TurborepoConfigBuilder};
    use turborepo_task_id::TaskId;
    use turborepo_types::{
        ContinueMode, DryRunMode, EnvMode, LogOrder, LogPrefix, ResolvedLogOrder,
        ResolvedLogPrefix, TaskArgs, UIMode,
    };

    use super::{
        APIClientOpts, Ambient, Opts, OutputPlan, OutputRequest, RemoteCacheDisabledReason,
        RepoOpts, RunCacheOpts, RunInvocation, RunOpts, ScopeOpts, TuiOpts,
    };

    #[derive(Default)]
    struct TestCaseOpts {
        filter_patterns: Vec<String>,
        tasks: Vec<String>,
        only: bool,
        pass_through_args: Vec<String>,
        parallel: bool,
        continue_on_error: ContinueMode,
        dry_run: Option<DryRunMode>,
        affected: Option<(String, String)>,
    }

    #[test]
    fn resolved_api_options_preserve_credential_restriction() {
        use turborepo_secret::Credential;
        let tempdir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        for credential in [
            Credential::generic("sentinel".into()),
            Credential::saved_vercel("sentinel".into()),
        ] {
            let config = ConfigurationOptions {
                token: Some(credential.clone()),
                api_url: Some("https://custom.example".into()),
                ..Default::default()
            };
            let opts = Opts::new(
                &repo_root,
                &RunInvocation::default(),
                config,
                Ambient::default(),
            )
            .unwrap();
            assert_eq!(opts.api_client_opts.token.as_ref(), Some(&credential));
        }
    }

    #[test]
    fn resolved_credential_matches_resolved_api_options() {
        use turborepo_secret::Credential;
        let tempdir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();

        for credential in [
            Credential::generic("sentinel".into()),
            Credential::saved_vercel("sentinel".into()),
        ] {
            let config = ConfigurationOptions {
                token: Some(credential.clone()),
                team_id: Some("team-id".into()),
                team_slug: Some("team-slug".into()),
                ..Default::default()
            };
            let opts = Opts::new(
                &repo_root,
                &RunInvocation::default(),
                config,
                Ambient::default(),
            )
            .unwrap();

            let auth = opts.api_auth.as_ref().expect("credential built");
            assert_eq!(auth.token, credential);
            assert_eq!(auth.team_id, opts.api_client_opts.team_id);
            assert_eq!(auth.team_slug, opts.api_client_opts.team_slug);
            assert!(auth.is_linked());
        }

        // A team without a token stays on the API client options but is not a
        // credential: `APIAuth` always carries a token.
        let config = ConfigurationOptions {
            team_id: Some("team-id".into()),
            ..Default::default()
        };
        let opts = Opts::new(
            &repo_root,
            &RunInvocation::default(),
            config,
            Ambient::default(),
        )
        .unwrap();
        assert!(opts.api_auth.is_none());
        assert_eq!(opts.api_client_opts.team_id.as_deref(), Some("team-id"));
        assert_eq!(
            opts.remote_cache_disabled_reason,
            Some(RemoteCacheDisabledReason::NotLinked)
        );
    }

    #[test]
    fn serialized_options_omit_the_resolved_credential() {
        use turborepo_secret::Credential;
        let tempdir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let config = ConfigurationOptions {
            token: Some(Credential::generic("sentinel".into())),
            team_id: Some("team-id".into()),
            ..Default::default()
        };
        let opts = Opts::new(
            &repo_root,
            &RunInvocation::default(),
            config,
            Ambient::default(),
        )
        .unwrap();

        let serialized = serde_json::to_string(&opts).unwrap();
        assert!(!serialized.contains("sentinel"));
        assert!(!serialized.contains("api_auth"));
    }

    #[test]
    fn devtools_preserves_global_single_package_option() {
        let tempdir = TempDir::new().expect("create temporary repository");
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path()).expect("absolute path");
        let invocation = RunInvocation {
            single_package: true,
            ..Default::default()
        };
        let opts = Opts::new(
            &repo_root,
            &invocation,
            ConfigurationOptions::default(),
            Ambient::default(),
        )
        .expect("resolve devtools options");

        assert!(opts.run_opts.single_package);
    }

    #[test]
    fn with_single_package_returns_a_new_value() {
        let tempdir = TempDir::new().expect("create temporary repository");
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path()).expect("absolute path");
        let invocation = RunInvocation {
            single_package: true,
            tasks: vec!["build".to_string()],
            ..Default::default()
        };
        let requested = Opts::new(
            &repo_root,
            &invocation,
            ConfigurationOptions::default(),
            Ambient::default(),
        )
        .expect("resolve requested options");

        let resolved = requested.clone().with_single_package(false);

        assert!(requested.run_opts.single_package);
        assert!(!resolved.run_opts.single_package);
        assert_eq!(resolved.run_opts.tasks, requested.run_opts.tasks);
    }

    #[test_case(TestCaseOpts{
        filter_patterns: vec!["my-app".to_string()],
        tasks: vec!["build".to_string()],
        ..Default::default()
        },
        "turbo run build --filter=my-app")]
    #[test_case(
        TestCaseOpts{
            tasks: vec!["build".to_string()],
            only: true,
            ..Default::default()
            },
        "turbo run build --only"
    )]
    #[test_case(
        TestCaseOpts{
            filter_patterns: vec!["my-app".to_string()],
            tasks: vec!["build".to_string()],
            pass_through_args: vec!["-v".to_string(), "--foo=bar".to_string()],
            ..Default::default()
            },
        "turbo run build --filter=my-app -- -v --foo=bar"
    )]
    #[test_case(
        TestCaseOpts{
            filter_patterns: vec!["other-app".to_string(), "my-app".to_string()],
            tasks: vec!["build".to_string()],
            pass_through_args: vec!["-v".to_string(), "--foo=bar".to_string()],
            ..Default::default()
            },
        "turbo run build --filter=other-app --filter=my-app -- -v --foo=bar"
    )]
    #[test_case(
        TestCaseOpts{
            filter_patterns: vec!["my-app".to_string()],
            tasks: vec!["build".to_string()],
            parallel: true,
            continue_on_error: ContinueMode::Always,
            ..Default::default()
            },
        "turbo run build --filter=my-app --parallel --continue=always"
    )]
    #[test_case(
        TestCaseOpts{
            filter_patterns: vec!["my-app".to_string()],
            tasks: vec!["build".to_string()],
            parallel: true,
            continue_on_error: ContinueMode::DependenciesSuccessful,
            ..Default::default()
            },
        "turbo run build --filter=my-app --parallel --continue=dependencies-successful"
    )]
    #[test_case(
        TestCaseOpts{
            filter_patterns: vec!["my-app".to_string()],
            tasks: vec!["build".to_string()],
            dry_run: Some(DryRunMode::Text),
            ..Default::default()
            },
        "turbo run build --filter=my-app --dry"
    )]
    #[test_case(
        TestCaseOpts{
            filter_patterns: vec!["my-app".to_string()],
            tasks: vec!["build".to_string()],
            dry_run: Some(DryRunMode::Json),
            ..Default::default()
            },
        "turbo run build --filter=my-app --dry=json"
    )]
    #[test_case(
        TestCaseOpts{
            filter_patterns: vec!["my-app".to_string()],
            tasks: vec!["build".to_string()],
            affected: Some(("HEAD".to_string(), "my-branch".to_string())),
            ..Default::default()
            },
        "turbo run build --filter=my-app --affected"
    )]
    #[test_case(
        TestCaseOpts{
            tasks: vec!["build".to_string()],
            affected: Some(("HEAD".to_string(), "my-branch".to_string())),
            ..Default::default()
            },
        "turbo run build --affected"
    )]
    fn test_synthesize_command(opts_input: TestCaseOpts, expected: &str) {
        let run_opts = RunOpts {
            tasks: opts_input.tasks,
            concurrency: 10,
            parallel: opts_input.parallel,
            env_mode: EnvMode::Loose,
            is_shared_worktree_cache: false,
            framework_inference: true,
            continue_on_error: opts_input.continue_on_error,
            pass_through_args: opts_input.pass_through_args,
            only: opts_input.only,
            dry_run: opts_input.dry_run,
            graph: None,
            single_package: false,
            log_prefix: ResolvedLogPrefix::Task,
            output: OutputPlan::resolve(OutputRequest {
                json: false,
                dry_run: None,
                graph: None,
                presenter: UIMode::Stream,
                log_order: ResolvedLogOrder::Stream,
                log_file: None,
            }),
            summarize: false,
            is_github_actions: false,
        };
        let cache_opts = CacheOpts {
            cache_dir: ".turbo/cache".into(),
            cache: Default::default(),
            workers: 0,
            remote_cache_opts: None,
            cache_max_age: None,
            cache_max_size: None,
        };
        let runcache_opts = RunCacheOpts::default();
        let scope_opts = ScopeOpts {
            pkg_inference_root: None,
            global_deps: vec![],
            filter_patterns: opts_input.filter_patterns,
            affected_range: opts_input
                .affected
                .map(|(base, head)| (Some(base), Some(head))),
        };
        let config = ConfigurationOptions::default();
        let root_turbo_json_path = config
            .root_turbo_json_path(&AbsoluteSystemPathBuf::default())
            .unwrap_or_else(|_| AbsoluteSystemPathBuf::default().join_component(CONFIG_FILE));

        let tui_opts = TuiOpts {
            scrollback_length: 2048,
        };

        let opts = Opts {
            api_auth: None,
            repo_opts: RepoOpts {
                root_turbo_json_path,
                allow_no_package_manager: false,
                allow_no_turbo_json: false,
            },
            api_client_opts: APIClientOpts {
                api_url: "".to_string(),
                api_url_source: None,
                timeout: 0,
                upload_timeout: 0,
                token: None,
                team_id: None,
                team_slug: None,
                login_url: "".to_string(),
                login_url_source: None,
                preflight: false,
                sso_login_callback_port: None,
                vercel_dpop_login_detected: false,
            },
            scope_opts,
            scm_base: None,
            scm_head: None,
            run_opts,
            cache_opts,
            runcache_opts,
            tui_opts,
            future_flags: Default::default(),
            experimental_observability: None,
            git_root: None,
            remote_cache_disabled_reason: None,
        };
        let synthesized = opts.synthesize_command();
        assert_eq!(synthesized, expected);
    }

    fn resolve_log_file(
        repo_root: &AbsoluteSystemPathBuf,
        configured: &str,
    ) -> AbsoluteSystemPathBuf {
        Opts::new(
            repo_root,
            &RunInvocation {
                log_file: Some(Some(configured.to_string())),
                ..Default::default()
            },
            ConfigurationOptions::default(),
            Ambient::default(),
        )
        .unwrap()
        .run_opts
        .output
        .structured
        .file
        .expect("log file path is resolved")
    }

    /// Builds the sink the run sets up before any task executes, which creates
    /// missing directories and truncates the file it opens.
    fn create_log_file(path: &AbsoluteSystemPathBuf) {
        turborepo_log::StructuredLogSink::builder()
            .file_path(path.as_std_path())
            .build()
            .unwrap();
    }

    #[test]
    fn log_file_path_ignores_traversal_through_missing_directory() {
        let tempdir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path().join("repo")).unwrap();
        repo_root.create_dir_all().unwrap();
        let outside = tempdir.path().join("outside.json");
        std::fs::write(&outside, "do not truncate").unwrap();

        let log_file_path = resolve_log_file(&repo_root, "missing/../../outside.json");
        assert!(
            log_file_path
                .as_std_path()
                .starts_with(repo_root.as_std_path()),
            "log file path {} escaped the repository",
            log_file_path
        );

        create_log_file(&log_file_path);
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "do not truncate"
        );
    }

    #[test]
    #[cfg(unix)]
    fn log_file_path_ignores_traversal_above_filesystem_root() {
        let tempdir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();

        let log_file_path = resolve_log_file(&repo_root, "/../outside.json");

        assert_eq!(
            log_file_path.parent().unwrap().as_std_path(),
            repo_root.join_components(&[".turbo", "logs"]).as_std_path()
        );
    }

    #[test]
    #[cfg(unix)]
    fn log_file_path_ignores_symlinked_directory_escape() {
        let tempdir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path().join("repo")).unwrap();
        repo_root.create_dir_all().unwrap();
        let outside_dir = tempdir.path().join("outside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::os::unix::fs::symlink(&outside_dir, repo_root.as_std_path().join("logs")).unwrap();

        let log_file_path = resolve_log_file(&repo_root, "logs/run.json");
        assert!(
            log_file_path
                .as_std_path()
                .starts_with(repo_root.as_std_path()),
            "log file path {} escaped the repository",
            log_file_path
        );

        create_log_file(&log_file_path);
        assert!(!outside_dir.join("run.json").exists());
    }

    #[test]
    fn log_file_path_inside_repository_is_used() {
        let tempdir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path().join("repo")).unwrap();
        repo_root.create_dir_all().unwrap();

        let log_file_path = resolve_log_file(&repo_root, "logs/custom.json");

        assert_eq!(
            log_file_path,
            repo_root.join_components(&["logs", "custom.json"])
        );
    }

    /// The repository root reaches this code already resolved, while a
    /// configured path keeps the spelling it was written with. Both name the
    /// same directory, so the path stays inside the repository.
    #[test]
    #[cfg(unix)]
    fn log_file_path_spelled_through_symlinked_root_is_used() {
        let tempdir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path().join("repo")).unwrap();
        repo_root.create_dir_all().unwrap();
        let linked_root = AbsoluteSystemPathBuf::try_from(tempdir.path().join("link")).unwrap();
        std::os::unix::fs::symlink(repo_root.as_std_path(), linked_root.as_std_path()).unwrap();

        let configured = format!("{}/logs/custom.json", linked_root);
        let log_file_path = resolve_log_file(&repo_root, &configured);

        assert_eq!(
            log_file_path,
            linked_root.join_components(&["logs", "custom.json"])
        );
    }

    #[allow(dead_code)]
    #[derive(Debug)]
    enum CacheTestError {
        Opts(super::Error),
    }

    #[derive(Default)]
    struct CacheTestOpts {
        no_cache: bool,
        force: Option<bool>,
        remote_only: Option<bool>,
        remote_cache_read_only: Option<bool>,
        cache: Option<&'static str>,
    }

    #[test_case(CacheTestOpts { no_cache: true, ..Default::default() }, "no-cache"; "no-cache")]
    #[test_case(CacheTestOpts { force: Some(true), ..Default::default() }, "force"; "force")]
    #[test_case(CacheTestOpts { remote_only: Some(true), ..Default::default() }, "remote-only")]
    #[test_case(CacheTestOpts { remote_cache_read_only: Some(true), ..Default::default() }, "remote-cache-read-only")]
    #[test_case(CacheTestOpts {
        no_cache: true,
        cache: Some("remote:w,local:rw"),
        ..Default::default()
    }, "no-cache_remote_w,local_rw")]
    #[test_case(CacheTestOpts {
        remote_only: Some(true),
        cache: Some("remote:r,local:rw"),
        ..Default::default()
    }, "remote-only_remote_r,local_rw")]
    #[test_case(CacheTestOpts {
        force: Some(true),
        cache: Some("remote:r,local:r"),
        ..Default::default()
    }, "force_remote_r,local_r")]
    #[test_case(CacheTestOpts {
        remote_cache_read_only: Some(true),
        cache: Some("remote:rw,local:r"),
        ..Default::default()
    }, "remote-cache-read-only_remote_rw,local_r")]
    fn test_resolve_cache_config(
        test_opts: CacheTestOpts,
        name: &str,
    ) -> Result<(), anyhow::Error> {
        let invocation = RunInvocation {
            no_cache: test_opts.no_cache,
            ..Default::default()
        };
        let config = ConfigurationOptions {
            force: test_opts.force,
            remote_only: test_opts.remote_only,
            remote_cache_read_only: test_opts.remote_cache_read_only,
            cache: test_opts.cache.map(str::parse).transpose()?,
            // Set token and team to simulate a logged in/linked user.
            token: Some("token".into()),
            team_slug: Some("team".to_string()),
            ..Default::default()
        };

        let cache_config = Opts::new(
            &AbsoluteSystemPathBuf::default(),
            &invocation,
            config,
            Ambient::default(),
        )
        .map(|opts| opts.cache_opts.cache)
        .map_err(CacheTestError::Opts);

        insta::assert_debug_snapshot!(name, cache_config);

        Ok(())
    }

    /// Config resolution reads the real process environment, and the
    /// environment running these tests legitimately carries turbo
    /// configuration — TURBO_CACHE in CI, an OIDC-minted TURBO_TOKEN, a
    /// developer's local settings. None of it may leak into tests that
    /// assert against resolution defaults. temp-env serializes
    /// env-mutating tests behind a mutex, so this is safe under `cargo test`
    /// (threads).
    fn with_clean_turbo_env<R>(f: impl FnOnce() -> R) -> R {
        const TURBO_ENV: &[&str] = &[
            "TURBO_API",
            "TURBO_CACHE",
            "TURBO_DAEMON",
            "TURBO_FORCE",
            "TURBO_LOGIN",
            "TURBO_PREFLIGHT",
            "TURBO_REMOTE_CACHE_READ_ONLY",
            "TURBO_REMOTE_ONLY",
            "TURBO_TEAM",
            "TURBO_TEAMID",
            "TURBO_TOKEN",
            "VERCEL_ARTIFACTS_OWNER",
            "VERCEL_ARTIFACTS_TOKEN",
        ];
        temp_env::with_vars_unset(TURBO_ENV, f)
    }

    #[test]
    fn test_cache_config_force_remote_enable() -> Result<(), anyhow::Error> {
        with_clean_turbo_env(|| {
            let tmpdir = TempDir::new()?;
            let repo_root = AbsoluteSystemPathBuf::try_from(tmpdir.path())?;

            repo_root.join_component(CONFIG_FILE).create_with_contents(
                serde_json::to_string_pretty(&serde_json::json!({
                    "remoteCache": { "enabled": true }
                }))?,
            )?;

            let config = TurborepoConfigBuilder::new(&repo_root)
                .with_override_config(ConfigurationOptions {
                    force: Some(true),
                    // Set token and team to simulate a logged in/linked user.
                    token: Some("token".into()),
                    team_slug: Some("team".to_string()),
                    ..Default::default()
                })
                .build()?;
            let actual = Opts::new(
                &repo_root,
                &RunInvocation::default(),
                config,
                Ambient::default(),
            )?
            .cache_opts
            .cache;

            assert_eq!(
                actual,
                CacheConfig {
                    remote: CacheActions {
                        read: false,
                        write: true
                    },
                    local: CacheActions {
                        read: false,
                        write: true
                    }
                }
            );

            Ok(())
        })
    }

    #[test_case(
        RunInvocation { tasks: vec!["build".into()], ..Default::default() },
        "turbo_watch_build";
        "watch"
    )]
    #[test_case(
        RunInvocation { tasks: vec!["build".into()], ..Default::default() },
        "turbo_run_build";
        "run"
    )]
    #[test_case(
        RunInvocation { filter: vec!["foo".into()], ..Default::default() },
        "turbo_ls_--filter_foo";
        "ls"
    )]
    #[test_case(
        RunInvocation { filter: vec!["foo".into()], ..Default::default() },
        "turbo_boundaries_--filter_foo";
        "boundaries"
    )]
    fn test_derive_opts_from_selectors(
        invocation: RunInvocation,
        snapshot_name: &str,
    ) -> Result<(), anyhow::Error> {
        let opts = Opts::new(
            &AbsoluteSystemPathBuf::default(),
            &invocation,
            ConfigurationOptions::default(),
            Ambient::default(),
        )?;

        insta::assert_json_snapshot!(
            snapshot_name,
            json!({ "tasks": opts.run_opts.tasks, "filter_patterns": opts.scope_opts.filter_patterns  })
        );

        Ok(())
    }

    #[test_case(
        vec!["build".to_string()],
        vec!["passthrough".to_string()],
        TaskId::new("web", "build"),
        Some(vec!["passthrough".to_string()]);
        "single task"
    )]
    #[test_case(
        vec!["lint".to_string(), "build".to_string()],
        vec!["passthrough".to_string()],
        TaskId::new("web", "build"),
        Some(vec!["passthrough".to_string()]);
        "multiple tasks"
    )]
    #[test_case(
        vec!["test".to_string()],
        vec!["passthrough".to_string()],
        TaskId::new("web", "build"),
        None;
        "different task"
    )]
    #[test_case(
        vec!["web#build".to_string()],
        vec!["passthrough".to_string()],
        TaskId::new("web", "build"),
        Some(vec!["passthrough".to_string()]);
        "task with package"
    )]
    #[test_case(
        vec!["lint".to_string()],
        vec![],
        TaskId::new("ui", "lint"),
        None;
        "no passthrough args"
    )]
    fn test_get_args_for_tasks(
        tasks: Vec<String>,
        pass_through_args: Vec<String>,
        expected_task: TaskId<'static>,
        expected_args: Option<Vec<String>>,
    ) -> Result<(), anyhow::Error> {
        let task_opts = TaskArgs::new(&pass_through_args, &tasks);

        assert_eq!(
            task_opts.args_for_task(&expected_task),
            expected_args.as_deref()
        );

        Ok(())
    }

    #[test]
    fn remote_cache_disabled_reason_surfaces_vercel_dpop_login() {
        let tmp = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();

        let unlinked_dpop = Opts::new(
            &repo_root,
            &RunInvocation::default(),
            ConfigurationOptions {
                vercel_dpop_login_detected: Some(true),
                ..Default::default()
            },
            Ambient::default(),
        )
        .unwrap();
        assert_eq!(
            unlinked_dpop.remote_cache_disabled_reason,
            Some(crate::RemoteCacheDisabledReason::NotLinked)
        );

        let linked_dpop = Opts::new(
            &repo_root,
            &RunInvocation::default(),
            ConfigurationOptions {
                team_id: Some("team_123".into()),
                vercel_dpop_login_detected: Some(true),
                ..Default::default()
            },
            Ambient::default(),
        )
        .unwrap();
        assert_eq!(
            linked_dpop.remote_cache_disabled_reason,
            Some(crate::RemoteCacheDisabledReason::VercelDpopLogin)
        );

        let requested_dpop = Opts::new(
            &repo_root,
            &RunInvocation::default(),
            ConfigurationOptions {
                cache: Some(turborepo_cache::CacheConfig {
                    local: turborepo_cache::CacheActions::default(),
                    remote: turborepo_cache::CacheActions {
                        read: true,
                        write: true,
                    },
                }),
                vercel_dpop_login_detected: Some(true),
                ..Default::default()
            },
            Ambient::default(),
        )
        .unwrap();
        assert_eq!(
            requested_dpop.remote_cache_disabled_reason,
            Some(crate::RemoteCacheDisabledReason::RequestedWithVercelDpopLogin)
        );
    }

    #[test]
    fn remote_cache_disabled_reason_uses_ambient_turbo_token() {
        let tmp = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();

        let with_ambient_token = Opts::new(
            &repo_root,
            &RunInvocation::default(),
            ConfigurationOptions {
                token: Some("tok".into()),
                ..Default::default()
            },
            Ambient {
                has_turbo_token: true,
                ci_vendor_constant: None,
            },
        )
        .unwrap();
        assert_eq!(
            with_ambient_token.remote_cache_disabled_reason,
            Some(RemoteCacheDisabledReason::TokenWithoutTeam)
        );

        let without_ambient_token = Opts::new(
            &repo_root,
            &RunInvocation::default(),
            ConfigurationOptions {
                token: Some("tok".into()),
                ..Default::default()
            },
            Ambient::default(),
        )
        .unwrap();
        assert_eq!(
            without_ambient_token.remote_cache_disabled_reason,
            Some(RemoteCacheDisabledReason::NotLinked)
        );

        let without_resolved_auth = Opts::new(
            &repo_root,
            &RunInvocation::default(),
            ConfigurationOptions::default(),
            Ambient {
                has_turbo_token: true,
                ci_vendor_constant: None,
            },
        )
        .unwrap();
        assert_eq!(
            without_resolved_auth.remote_cache_disabled_reason,
            Some(RemoteCacheDisabledReason::NotLinked)
        );
    }

    #[test]
    fn github_actions_log_order_and_prefix_come_from_ambient_ci_vendor() {
        let tmp = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let gha = Ambient {
            has_turbo_token: false,
            ci_vendor_constant: Some("GITHUB_ACTIONS"),
        };

        let auto_default_prefix = Opts::new(
            &repo_root,
            &RunInvocation::default(),
            ConfigurationOptions::default(),
            gha,
        )
        .unwrap();
        assert!(auto_default_prefix.run_opts.is_github_actions);
        assert_eq!(
            auto_default_prefix.run_opts.output.log_order,
            ResolvedLogOrder::Grouped
        );
        assert!(matches!(
            auto_default_prefix.run_opts.log_prefix,
            ResolvedLogPrefix::None
        ));

        let auto_task_prefix = Opts::new(
            &repo_root,
            &RunInvocation {
                log_prefix: LogPrefix::Task,
                ..Default::default()
            },
            ConfigurationOptions::default(),
            gha,
        )
        .unwrap();
        assert!(auto_task_prefix.run_opts.is_github_actions);
        assert_eq!(
            auto_task_prefix.run_opts.output.log_order,
            ResolvedLogOrder::Grouped
        );
        assert!(matches!(
            auto_task_prefix.run_opts.log_prefix,
            ResolvedLogPrefix::Task
        ));

        let explicit_stream = Opts::new(
            &repo_root,
            &RunInvocation::default(),
            ConfigurationOptions {
                log_order: Some(LogOrder::Stream),
                ..Default::default()
            },
            gha,
        )
        .unwrap();
        assert!(!explicit_stream.run_opts.is_github_actions);
        assert_eq!(
            explicit_stream.run_opts.output.log_order,
            ResolvedLogOrder::Stream
        );

        let explicit_grouped = Opts::new(
            &repo_root,
            &RunInvocation::default(),
            ConfigurationOptions {
                log_order: Some(LogOrder::Grouped),
                ..Default::default()
            },
            gha,
        )
        .unwrap();
        assert!(!explicit_grouped.run_opts.is_github_actions);
        assert_eq!(
            explicit_grouped.run_opts.output.log_order,
            ResolvedLogOrder::Grouped
        );

        let json_mode = Opts::new(
            &repo_root,
            &RunInvocation {
                json: true,
                ..Default::default()
            },
            ConfigurationOptions::default(),
            gha,
        )
        .unwrap();
        assert_eq!(
            json_mode.run_opts.output.log_order,
            ResolvedLogOrder::Stream
        );
        assert_eq!(json_mode.run_opts.output.presenter, UIMode::Stream);
        assert!(
            json_mode.run_opts.output.stdout_reserved,
            "--json keeps stdout for the NDJSON a script parses"
        );
        assert!(
            json_mode.run_opts.output.structured.terminal,
            "--json gives the structured sink the terminal"
        );
        assert!(json_mode.run_opts.output.structured.file.is_none());

        let other_ci = Opts::new(
            &repo_root,
            &RunInvocation::default(),
            ConfigurationOptions::default(),
            Ambient {
                has_turbo_token: false,
                ci_vendor_constant: Some("VERCEL"),
            },
        )
        .unwrap();
        assert!(!other_ci.run_opts.is_github_actions);
        assert_eq!(other_ci.run_opts.output.log_order, ResolvedLogOrder::Stream);
        assert!(matches!(
            other_ci.run_opts.log_prefix,
            ResolvedLogPrefix::Task
        ));

        let no_ci = Opts::new(
            &repo_root,
            &RunInvocation::default(),
            ConfigurationOptions::default(),
            Ambient::default(),
        )
        .unwrap();
        assert!(!no_ci.run_opts.is_github_actions);
        assert_eq!(no_ci.run_opts.output.log_order, ResolvedLogOrder::Stream);
    }

    #[test]
    fn machine_output_flags_each_reserve_stdout_through_one_plan() {
        let tmp = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let opts_for = |invocation: RunInvocation| {
            Opts::new(
                &repo_root,
                &invocation,
                ConfigurationOptions::default(),
                Ambient::default(),
            )
            .unwrap()
        };

        let json = opts_for(RunInvocation {
            json: true,
            ..Default::default()
        });
        assert!(json.run_opts.output.stdout_reserved);
        assert_eq!(json.run_opts.output.presenter, UIMode::Stream);
        assert!(json.run_opts.output.structured.terminal);

        let dry_json = opts_for(RunInvocation {
            dry_run: Some(DryRunMode::Json),
            ..Default::default()
        });
        assert!(
            dry_json.run_opts.output.stdout_reserved,
            "a JSON dry run writes its report to stdout"
        );
        assert!(
            !dry_json.run_opts.output.structured.terminal,
            "only --json gives the structured sink the terminal"
        );

        let graph_to_stdout = opts_for(RunInvocation {
            graph: Some(String::new()),
            ..Default::default()
        });
        assert!(
            graph_to_stdout.run_opts.output.stdout_reserved,
            "--graph writes its graph to stdout"
        );

        let graph_to_file = opts_for(RunInvocation {
            graph: Some("graph.svg".to_string()),
            ..Default::default()
        });
        assert!(
            !graph_to_file.run_opts.output.stdout_reserved,
            "a graph written to a file leaves stdout to the user"
        );

        let logging = opts_for(RunInvocation::default());
        assert!(!logging.run_opts.output.stdout_reserved);
        assert_eq!(logging.run_opts.output.log_order, ResolvedLogOrder::Stream);
        assert!(!logging.run_opts.output.structured.is_enabled());
    }

    #[test]
    fn json_keeps_the_configured_log_file_in_the_plan() {
        let tmp = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();

        let opts = Opts::new(
            &repo_root,
            &RunInvocation {
                json: true,
                log_file: Some(Some("run.json".to_string())),
                ..Default::default()
            },
            ConfigurationOptions::default(),
            Ambient::default(),
        )
        .unwrap();

        let structured = &opts.run_opts.output.structured;
        assert!(
            structured.terminal,
            "--json keeps the NDJSON terminal stream"
        );
        assert!(
            structured
                .file
                .as_ref()
                .is_some_and(|file| file.as_str().ends_with("run.json")),
            "the configured log file survives the --json overrides"
        );
    }
}
