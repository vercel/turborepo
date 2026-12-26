//! turborepo-config: Configuration resolution and merging for Turborepo
//!
//! This crate resolves each setting from multiple sources, with the root
//! `turbo.json` (read and parsed by `turborepo-turbo-json`) as the
//! lowest-priority source:
//! - Global config files (~/.turbo/config.json)
//! - Local config files (.turbo/config.json)
//! - Environment variables
//! - CLI arguments
//!
//! Configuration is merged with a priority order where higher-priority sources
//! override lower-priority ones on a per-field basis. Scalar fields use
//! first-writer-wins (`overwrite_none`). Nested config objects like OTEL
//! options are deep-merged so that a higher-priority source overriding a
//! single field does not shadow unrelated fields from lower-priority sources.
//!
//! Each source contributes a [`ConfigLayer`], a partial set of settings. The
//! builder merges layers by precedence into a [`ResolvedConfig`], which records
//! for every field the source that supplied it.
//!
//! `config.json` has its own file schema, `ConfigJson`, so the keys a
//! configuration file accepts are declared separately from the layer type.
//!
//! Security-sensitive fields (`headers`, `use_remote_cache_token`) are coupled
//! to `endpoint`: once an endpoint is set by a source, credentials from
//! lower-priority sources are discarded. See `ExperimentalOtelOptions::merge`.

// Structured config errors are returned throughout configuration resolution;
// Clippy reports 29 sites. Keep the shared diagnostic error type unchanged.
#![allow(clippy::result_large_err)]
mod env;
mod experimental_otel;
mod file;
mod override_env;
mod turbo_json;

use std::{collections::HashMap, ffi::OsString, io, time::Duration};

use camino::{Utf8Path, Utf8PathBuf};
use env::EnvVars;
pub use experimental_otel::{
    ExperimentalOtelMetricsOptions, ExperimentalOtelOptions, ExperimentalOtelProtocol,
    ExperimentalOtelRunAttributesOptions, ExperimentalOtelTaskAttributesOptions,
};
pub use file::ConfigurationFileInputs;
use file::{AuthFile, ConfigFile};
use miette::Diagnostic;
use override_env::OverrideEnvVars;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::debug;
use turbo_json::{configuration_layer_from_root, load_root_config};
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_cache::CacheConfig;
use turborepo_repository::{
    discovery::{MultipleTurboConfigsError, select_turbo_config_path},
    package_graph::PackageName,
};
use turborepo_scm::WorktreeInfo;
use turborepo_secret::{Credential, CredentialOrigin};
use turborepo_turbo_json::{FutureFlags, RootConfig};
/// Configuration file names, shared with the loader.
pub use turborepo_types::{CONFIG_FILE, CONFIG_FILE_JSONC};
use turborepo_types::{ConfigurationSource, EnvMode, LogOrder, UIMode};

// The first Some value wins as config sources are merged highest-priority
// first.
fn merge_option<T>(left: &mut Option<T>, right: Option<T>) {
    if left.is_none() {
        *left = right;
    }
}

trait Merge {
    fn merge(&mut self, other: Self);
}

fn merge_nested<T: Merge>(left: &mut Option<T>, right: Option<T>) {
    if let Some(right) = right {
        if let Some(left) = left {
            left.merge(right);
        } else {
            *left = Some(right);
        }
    }
}

/// A setting value and the source that supplied it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sourced<T> {
    value: T,
    source: Option<ConfigurationSource>,
}

impl<T> Sourced<T> {
    fn attributed(value: T, source: ConfigurationSource) -> Self {
        Self {
            value,
            source: Some(source),
        }
    }

    fn unattributed(value: T) -> Self {
        Self {
            value,
            source: None,
        }
    }

    fn value(&self) -> &T {
        &self.value
    }

    fn value_mut(&mut self) -> &mut T {
        &mut self.value
    }

    fn source(&self) -> Option<ConfigurationSource> {
        self.source
    }
}

fn merge_sourced<T>(left: &mut Option<Sourced<T>>, right: Option<T>, source: ConfigurationSource) {
    if left.is_none()
        && let Some(value) = right
    {
        *left = Some(Sourced::attributed(value, source));
    }
}

fn merge_sourced_nested<T: Merge>(
    left: &mut Option<Sourced<T>>,
    right: Option<T>,
    source: ConfigurationSource,
) {
    if let Some(right) = right {
        if let Some(left) = left {
            left.value_mut().merge(right);
        } else {
            *left = Some(Sourced::attributed(right, source));
        }
    }
}

// Expand the settings table into the layer type, the resolved type, and the
// source accessors. A row may also declare a CLI flag mapping and telemetry
// rule, which this expansion ignores and the CLI's expansion consumes.
macro_rules! define_configuration_fields {
    (
        rows {
            $(
                $(#[$meta:meta])*
                $field:ident: $ty:ty => $source:ident
                $(cli($ctx:ident, $cli_field:ident, $flag:literal, $rule:ident, $telemetry:ident))?
                ;
            )+
        }
        nested {
            $(
                $(#[$nested_meta:meta])*
                $nested:ident: $nested_ty:ty => $nested_source:ident;
            )*
        }
    ) => {
        /// One source's contribution to the configuration. Every field is
        /// optional, so layers combine by precedence for each setting.
        #[derive(Default, Debug, PartialEq, Eq, Clone)]
        pub struct ConfigLayer {
            $(
                $(#[$meta])*
                pub $field: Option<$ty>,
            )+
            $(
                $(#[$nested_meta])*
                pub $nested: Option<$nested_ty>,
            )*
        }

        impl Merge for ConfigLayer {
            fn merge(&mut self, other: Self) {
                let Self {
                    $($field,)+
                    $($nested,)*
                } = other;
                $(
                    merge_option(&mut self.$field, $field);
                )+
                $(
                    merge_nested(&mut self.$nested, $nested);
                )*
            }
        }

        /// Settings resolved by precedence, each holding the source that set
        /// it. Values not set by any source stay absent and fall back to the
        /// getter defaults.
        #[derive(Default, Debug, PartialEq, Eq, Clone)]
        pub struct ResolvedConfig {
            $(
                $field: Option<Sourced<$ty>>,
            )+
            $(
                $nested: Option<Sourced<$nested_ty>>,
            )*
        }

        impl ResolvedConfig {
            $(
                #[doc = concat!("The source that supplied `", stringify!($field), "`, when a source set it.")]
                pub fn $source(&self) -> Option<ConfigurationSource> {
                    self.$field.as_ref().and_then(Sourced::source)
                }
            )+
            $(
                #[doc = concat!("The source that supplied `", stringify!($nested), "`, when a source set it.")]
                pub fn $nested_source(&self) -> Option<ConfigurationSource> {
                    self.$nested.as_ref().and_then(Sourced::source)
                }
            )*

            fn merge_layer(&mut self, source: ConfigurationSource, other: ConfigLayer) {
                let ConfigLayer {
                    $($field,)+
                    $($nested,)*
                } = other;
                $(
                    merge_sourced(&mut self.$field, $field, source);
                )+
                $(
                    merge_sourced_nested(&mut self.$nested, $nested, source);
                )*
            }
        }

        // A layer built in code without a source (tests, callers constructing
        // a complete value) keeps its values but records no source.
        impl From<ConfigLayer> for ResolvedConfig {
            fn from(layer: ConfigLayer) -> Self {
                let ConfigLayer {
                    $($field,)+
                    $($nested,)*
                } = layer;
                Self {
                    $(
                        $field: $field.map(Sourced::unattributed),
                    )+
                    $(
                        $nested: $nested.map(Sourced::unattributed),
                    )*
                }
            }
        }
    };
}

/// Wrapper for observability-related config. Deep-merges `otel` so that
/// a partial `ExperimentalOtelOptions` from one source (e.g. a single env var)
/// does not shadow the entire block from a lower-priority source.
#[derive(Deserialize, Serialize, Default, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExperimentalObservabilityOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otel: Option<ExperimentalOtelOptions>,
}

impl Merge for ExperimentalObservabilityOptions {
    fn merge(&mut self, other: Self) {
        merge_nested(&mut self.otel, other.otel);
    }
}

/// Configuration for structured log file output.
///
/// - `LogFileConfig::Enabled` — write to default location
///   (`.turbo/logs/<epoch_millis>.json`)
/// - `LogFileConfig::Path(p)` — write to a custom file path
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum LogFileConfig {
    Enabled,
    Path(String),
}

impl<'de> Deserialize<'de> for LogFileConfig {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(d)?;
        match value {
            serde_json::Value::Bool(true) => Ok(LogFileConfig::Enabled),
            serde_json::Value::Bool(false) => Err(serde::de::Error::custom(
                "use null/absent instead of false to disable log file",
            )),
            serde_json::Value::String(path) => Ok(LogFileConfig::Path(path)),
            _ => Err(serde::de::Error::custom(
                "expected true or a file path string",
            )),
        }
    }
}

// Re-export default constants for tests and external use
pub const DEFAULT_API_URL: &str = turborepo_api_client::DEFAULT_API_URL;
pub const DEFAULT_LOGIN_URL: &str = "https://vercel.com";
pub const DEFAULT_TIMEOUT: u64 = 30;
pub const DEFAULT_UPLOAD_TIMEOUT: u64 = 60;
pub const DEFAULT_TUI_SCROLLBACK_LENGTH: u64 = 2048;
pub const DEFAULT_CONCURRENCY: u32 = 10;

/// Result of resolving the cache directory, including worktree sharing status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheDirResult {
    /// The resolved cache directory path.
    pub path: Utf8PathBuf,
    /// True if using shared cache from main worktree.
    /// This is used for messaging to inform users when worktree cache sharing
    /// is active.
    pub is_shared_worktree: bool,
    /// The git repository root, if detected during worktree resolution.
    /// Captured here so `SCM::new` can skip its own `git rev-parse` call.
    pub git_root: Option<AbsoluteSystemPathBuf>,
}

/// Configuration errors for turborepo.
///
/// This enum contains errors related to configuration loading and validation.
/// Turbo.json specific errors are in `turborepo_turbo_json::Error` and can be
/// converted via the `TurboJsonError` variant.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Error, Diagnostic)]
pub enum Error {
    // ============================================================
    // Authentication and global config errors
    // ============================================================
    #[error("Authentication error: {0}")]
    Auth(#[from] turborepo_auth::Error),
    #[error("Global config path not found.")]
    NoGlobalConfigPath,
    #[error("Global authentication file path not found.")]
    NoGlobalAuthFilePath,
    #[error("Global config directory not found.")]
    NoGlobalConfigDir,

    // ============================================================
    // File and IO errors
    // ============================================================
    #[error(transparent)]
    #[diagnostic(transparent)]
    PackageJson(#[from] turborepo_repository::package_json::Error),
    #[error(transparent)]
    SerdeJson(#[from] serde_json::Error),
    #[error(transparent)]
    Io(turbopath::IoError),
    #[error(transparent)]
    Camino(#[from] camino::FromPathBufError),
    #[error("Encountered an I/O error while attempting to read {config_path}: {error}")]
    FailedToReadConfig {
        config_path: AbsoluteSystemPathBuf,
        error: io::Error,
    },
    #[error("Encountered an I/O error while attempting to set {config_path}: {error}")]
    FailedToSetConfig {
        config_path: AbsoluteSystemPathBuf,
        error: io::Error,
    },
    #[error(transparent)]
    #[diagnostic(transparent)]
    Cache(#[from] turborepo_cache::config::Error),
    #[error(transparent)]
    PathError(#[from] turbopath::PathError),

    // ============================================================
    // API and network errors
    // ============================================================
    #[error("Failed to create APIClient: {0}")]
    ApiClient(#[source] turborepo_api_client::Error),

    // ============================================================
    // Environment variable parsing errors
    // ============================================================
    #[error("{0} is not UTF8.")]
    Encoding(String),
    #[error("Invalid value for {name}: `{value}`. Expected {expected}.")]
    InvalidEnvVar {
        name: &'static str,
        value: String,
        expected: &'static str,
    },
    #[error("Invalid experimentalOtel configuration: {message}")]
    InvalidExperimentalOtelConfig { message: String },

    // ============================================================
    // Setting value parsing errors
    // ============================================================
    #[error(
        "Invalid percentage value for `concurrency`{}. This should be a percentage of CPU \
         cores, between 1% and 100%: {value}",
        concurrency_origin_context(*origin)
    )]
    InvalidConcurrencyPercentage {
        value: String,
        origin: Option<ConfigurationSource>,
    },
    #[error(
        "Invalid value for `concurrency`{}. This should be a positive integer greater than \
         or equal to 1: {value}",
        concurrency_origin_context(*origin)
    )]
    ConcurrencyOutOfBounds {
        value: String,
        origin: Option<ConfigurationSource>,
    },
    #[error("Invalid cacheMaxAge{}: {message}", cache_max_age_origin_context(*origin))]
    CacheMaxAge {
        message: String,
        origin: Option<ConfigurationSource>,
    },
    #[error("Invalid cacheMaxSize{}: {message}", cache_max_size_origin_context(*origin))]
    CacheMaxSize {
        message: String,
        origin: Option<ConfigurationSource>,
    },

    // ============================================================
    // Turbo.json loading errors (specific to loader, not in turbo_json crate)
    // ============================================================
    #[error("Cannot load turbo.json for {0} in single package mode.")]
    InvalidTurboJsonLoad(PackageName),

    // ============================================================
    // Turbo.json errors (delegated to turborepo_turbo_json crate)
    // ============================================================
    #[error(transparent)]
    #[diagnostic(transparent)]
    TurboJsonError(#[from] turborepo_turbo_json::Error),
}

impl Error {
    /// Returns true if this error indicates that no turbo.json file was found.
    pub fn is_no_turbo_json(&self) -> bool {
        matches!(
            self,
            Error::TurboJsonError(turborepo_turbo_json::Error::NoTurboJSON)
        )
    }
}

fn origin_context(source: Option<ConfigurationSource>) -> String {
    match source {
        None => String::new(),
        Some(ConfigurationSource::Cli) => " from the command line".to_owned(),
        Some(ConfigurationSource::Environment | ConfigurationSource::OverrideEnvironment) => {
            " from the environment".to_owned()
        }
        Some(ConfigurationSource::LocalConfig) => " from `.turbo/config.json`".to_owned(),
        Some(ConfigurationSource::GlobalConfig) => " from the global config file".to_owned(),
        Some(ConfigurationSource::GlobalAuth) => " from the auth file".to_owned(),
        Some(ConfigurationSource::TurboJson) => " from `turbo.json`".to_owned(),
    }
}

fn concurrency_origin_context(source: Option<ConfigurationSource>) -> String {
    match source {
        Some(ConfigurationSource::Cli) => " from `--concurrency`".to_owned(),
        Some(ConfigurationSource::Environment) => " from `TURBO_CONCURRENCY`".to_owned(),
        _ => origin_context(source),
    }
}

fn cache_max_age_origin_context(source: Option<ConfigurationSource>) -> String {
    match source {
        Some(ConfigurationSource::Environment) => " from `TURBO_CACHE_MAX_AGE`".to_owned(),
        _ => origin_context(source),
    }
}

fn cache_max_size_origin_context(source: Option<ConfigurationSource>) -> String {
    match source {
        Some(ConfigurationSource::Environment) => " from `TURBO_CACHE_MAX_SIZE`".to_owned(),
        _ => origin_context(source),
    }
}

// Conversion from LoaderError to config::Error
// This is needed for TurboJsonLoader's generic update mechanism
impl From<turborepo_turbo_json::LoaderError> for Error {
    fn from(err: turborepo_turbo_json::LoaderError) -> Self {
        match err {
            turborepo_turbo_json::LoaderError::TurboJson(e) => Error::TurboJsonError(e),
            turborepo_turbo_json::LoaderError::InvalidTurboJsonLoad(pkg) => {
                Error::InvalidTurboJsonLoad(pkg)
            }
        }
    }
}

// The one declaration of every setting. Each crate that represents a setting
// expands this table with its own callback: `turborepo-config` derives the
// layers and sources, and the CLI derives the flag overrides and telemetry.
//
// A row's `cli` group names the CLI context, the CLI field, the flag spelling
// used in telemetry, the mapping rule, and the telemetry rule. The CLI defines
// the rules it expands in its `cli::configuration` module.
#[macro_export]
macro_rules! configuration_settings {
    ($callback:ident) => {
        $callback! {
            rows {
                api_url: String => api_url_source cli(root, api, "api", clone, usage);
                login_url: String => login_url_source cli(root, login, "login", clone, usage);
                /// corresponds to env var TURBO_TEAM
                team_slug: String => team_slug_source cli(root, team, "team", clone, usage);
                /// corresponds to env var TURBO_TEAMID
                team_id: String => team_id_source;
                /// corresponds to env var TURBO_TOKEN
                token: Credential => token_source cli(root, token, "token", token, usage);
                signature: bool => signature_source;
                preflight: bool => preflight_source cli(root, preflight, "preflight", switch, usage);
                timeout: u64 => timeout_source cli(root, remote_cache_timeout, "remote-cache-timeout", copy, value);
                upload_timeout: u64 => upload_timeout_source;
                enabled: bool => enabled_source;
                ui: UIMode => ui_source cli(root, ui, "ui", copy, none);
                allow_no_package_manager: bool => allow_no_package_manager_source cli(root, dangerously_disable_package_manager_check, "dangerously-disable-package-manager-check", switch, none);
                daemon: bool => daemon_source;
                env_mode: EnvMode => env_mode_source cli(execution, env_mode, "env-mode", execution_copy, value);
                scm_base: String => scm_base_source;
                scm_head: String => scm_head_source;
                cache_dir: Utf8PathBuf => cache_dir_source;
                cache_max_age: String => cache_max_age_source;
                cache_max_size: String => cache_max_size_source;
                root_turbo_json_path: AbsoluteSystemPathBuf => root_turbo_json_path_source;
                force: bool => force_source cli(run, force, "force", run_switch, usage);
                log_order: LogOrder => log_order_source cli(execution, log_order, "log-order", execution_copy, value);
                cache: CacheConfig => cache_source;
                remote_only: bool => remote_only_source cli(run, remote_only, "remote-only", run_switch, usage);
                remote_cache_read_only: bool => remote_cache_read_only_source cli(run, remote_cache_read_only, "remote-cache-read-only", run_switch, usage);
                run_summary: bool => run_summary_source cli(run, summarize, "summarize", run_switch, usage);
                allow_no_turbo_json: bool => allow_no_turbo_json_source cli(root, allow_no_turbo_json, "experimental-allow-no-turbo-json", switch, none);
                tui_scrollback_length: u64 => tui_scrollback_length_source;
                concurrency: String => concurrency_source cli(execution, concurrency, "concurrency", execution_clone, value);
                no_update_notifier: bool => no_update_notifier_source cli(root, no_update_notifier, "no-update-notifier", switch, usage);
                /// Whether turbo should maintain its managed guidance block in `AGENTS.md`.
                agent_guidance: bool => agent_guidance_source;
                sso_login_callback_port: u16 => sso_login_callback_port_source;
                future_flags: FutureFlags => future_flags_source;
                /// Structured log file destination, configured via `logFile` in
                /// turbo.json or `TURBO_LOG_FILE` env var.
                log_file: LogFileConfig => log_file_source;
                /// True when no Turborepo or legacy Vercel auth token was found, the
                /// resolved API URL is Vercel, and Vercel CLI has a device-bound DPoP
                /// login.
                vercel_dpop_login_detected: bool => vercel_dpop_login_detected_source;
            }
            nested {
                /// Deep-merged so that setting a single OTEL env var does not shadow the
                /// entire observability block from turbo.json. See
                /// `ExperimentalOtelOptions::merge` for credential-locking semantics.
                experimental_observability: ExperimentalObservabilityOptions => experimental_observability_source;
            }
        }
    };
}

configuration_settings!(define_configuration_fields);

#[derive(Default)]
pub struct TurborepoConfigBuilder {
    repo_root: AbsoluteSystemPathBuf,
    override_config: ConfigLayer,
    global_config_path: Option<AbsoluteSystemPathBuf>,
    environment: Option<HashMap<OsString, OsString>>,
}

// Keep the fluent setters on both types in sync. Each setter accepts the full
// Option<T>, including None, and the builder writes to its override layer.
macro_rules! configuration_setters {
    ($($method:ident: $field:ident: $ty:ty),* $(,)?) => {
        impl ConfigLayer {
            $(
                pub fn $method(mut self, value: $ty) -> Self {
                    self.$field = value;
                    self
                }
            )*
        }

        impl TurborepoConfigBuilder {
            $(
                pub fn $method(mut self, value: $ty) -> Self {
                    self.override_config.$field = value;
                    self
                }
            )*
        }
    };
}

configuration_setters! {
    with_api_url: api_url: Option<String>,
    with_login_url: login_url: Option<String>,
    with_team_slug: team_slug: Option<String>,
    with_team_id: team_id: Option<String>,
    with_signature: signature: Option<bool>,
    with_preflight: preflight: Option<bool>,
    with_timeout: timeout: Option<u64>,
    with_upload_timeout: upload_timeout: Option<u64>,
    with_enabled: enabled: Option<bool>,
    with_ui: ui: Option<UIMode>,
    with_allow_no_package_manager: allow_no_package_manager: Option<bool>,
    with_daemon: daemon: Option<bool>,
    with_env_mode: env_mode: Option<EnvMode>,
    with_scm_base: scm_base: Option<String>,
    with_scm_head: scm_head: Option<String>,
    with_cache_dir: cache_dir: Option<Utf8PathBuf>,
    with_cache_max_age: cache_max_age: Option<String>,
    with_cache_max_size: cache_max_size: Option<String>,
    with_root_turbo_json_path: root_turbo_json_path: Option<AbsoluteSystemPathBuf>,
    with_force: force: Option<bool>,
    with_log_order: log_order: Option<LogOrder>,
    with_cache: cache: Option<CacheConfig>,
    with_remote_only: remote_only: Option<bool>,
    with_remote_cache_read_only: remote_cache_read_only: Option<bool>,
    with_run_summary: run_summary: Option<bool>,
    with_allow_no_turbo_json: allow_no_turbo_json: Option<bool>,
    with_tui_scrollback_length: tui_scrollback_length: Option<u64>,
    with_concurrency: concurrency: Option<String>,
    with_no_update_notifier: no_update_notifier: Option<bool>,
    with_sso_login_callback_port: sso_login_callback_port: Option<u16>,
    with_future_flags: future_flags: Option<FutureFlags>,
    with_experimental_observability: experimental_observability: Option<ExperimentalObservabilityOptions>,
    with_log_file: log_file: Option<LogFileConfig>,
}

impl ConfigLayer {
    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.token = token
            .map(|token| Credential::from(token).with_origin(CredentialOrigin::Flag("--token")));
        self
    }
}

// Getters
impl ResolvedConfig {
    pub fn api_url(&self) -> &str {
        non_empty_str(self.api_url.as_ref().map(|s| s.value().as_str())).unwrap_or(DEFAULT_API_URL)
    }

    pub fn login_url(&self) -> &str {
        non_empty_str(self.login_url.as_ref().map(|s| s.value().as_str()))
            .unwrap_or(DEFAULT_LOGIN_URL)
    }

    pub fn team_slug(&self) -> Option<&str> {
        self.team_slug
            .as_ref()
            .map(|s| s.value().as_str())
            .and_then(|slug| (!slug.is_empty()).then_some(slug))
    }

    pub fn team_id(&self) -> Option<&str> {
        non_empty_str(self.team_id.as_ref().map(|s| s.value().as_str()))
    }

    pub fn credential(&self) -> Option<&Credential> {
        self.token
            .as_ref()
            .map(Sourced::value)
            .filter(|token| !token.expose().is_empty())
    }

    pub fn token(&self) -> Option<&str> {
        self.credential().map(Credential::expose)
    }

    pub fn vercel_dpop_login_detected(&self) -> bool {
        self.vercel_dpop_login_detected
            .as_ref()
            .is_some_and(|s| *s.value())
    }

    pub fn signature(&self) -> bool {
        self.signature.as_ref().is_some_and(|s| *s.value())
    }

    pub fn enabled(&self) -> bool {
        self.enabled.as_ref().map(|s| *s.value()).unwrap_or(true)
    }

    pub fn preflight(&self) -> bool {
        self.preflight.as_ref().is_some_and(|s| *s.value())
    }

    /// Note: 0 implies no timeout
    pub fn timeout(&self) -> u64 {
        self.timeout
            .as_ref()
            .map(|s| *s.value())
            .unwrap_or(DEFAULT_TIMEOUT)
    }

    /// Note: 0 implies no timeout
    pub fn upload_timeout(&self) -> u64 {
        self.upload_timeout
            .as_ref()
            .map(|s| *s.value())
            .unwrap_or(DEFAULT_UPLOAD_TIMEOUT)
    }

    pub fn tui_scrollback_length(&self) -> u64 {
        self.tui_scrollback_length
            .as_ref()
            .map(|s| *s.value())
            .unwrap_or(DEFAULT_TUI_SCROLLBACK_LENGTH)
    }

    pub fn configured_ui(&self) -> Option<UIMode> {
        self.ui.as_ref().map(|s| *s.value())
    }

    pub fn ui(&self) -> UIMode {
        resolve_ui(
            self.configured_ui(),
            self.log_order(),
            turborepo_stdio::stdout().is_terminal(),
        )
    }

    pub fn scm_base(&self) -> Option<&str> {
        non_empty_str(self.scm_base.as_ref().map(|s| s.value().as_str()))
    }

    pub fn scm_head(&self) -> Option<&str> {
        non_empty_str(self.scm_head.as_ref().map(|s| s.value().as_str()))
    }

    pub fn allow_no_package_manager(&self) -> bool {
        self.allow_no_package_manager
            .as_ref()
            .is_some_and(|s| *s.value())
    }

    pub fn configured_daemon(&self) -> Option<bool> {
        self.daemon.as_ref().map(|s| *s.value())
    }

    pub fn daemon(&self) -> Option<bool> {
        // The daemon is no longer used for `turbo run`. Always return None
        // (no daemon preference) regardless of configuration.
        if self.daemon.is_some() {
            tracing::warn!(
                "the `daemon` configuration option is deprecated and will be removed in version \
                 3.0. The daemon is no longer used for `turbo run`."
            );
        }
        None
    }

    pub fn env_mode(&self) -> EnvMode {
        self.env_mode
            .as_ref()
            .map(|s| *s.value())
            .unwrap_or_default()
    }

    /// The default cache directory path (relative to repo root).
    pub const DEFAULT_CACHE_DIR: &'static str = if cfg!(windows) {
        ".turbo\\cache"
    } else {
        ".turbo/cache"
    };

    /// Returns the configured cache directory path without worktree resolution.
    /// Use `resolve_cache_dir()` for full worktree-aware resolution.
    pub fn cache_dir(&self) -> &Utf8Path {
        self.cache_dir
            .as_ref()
            .map(|s| s.value().as_path())
            .unwrap_or_else(|| Utf8Path::new(Self::DEFAULT_CACHE_DIR))
    }

    pub fn cache_max_age(&self) -> Result<Option<Duration>, Error> {
        self.cache_max_age
            .as_ref()
            .map(|s| {
                turborepo_cache::duration::parse_human_duration(s.value()).map_err(|error| {
                    Error::CacheMaxAge {
                        message: error.to_string(),
                        origin: s.source(),
                    }
                })
            })
            .transpose()
            .map(|duration| duration.filter(|duration| !duration.is_zero()))
    }

    pub fn cache_max_size(&self) -> Result<Option<u64>, Error> {
        self.cache_max_size
            .as_ref()
            .map(|s| {
                turborepo_cache::size::parse_human_size(s.value()).map_err(|error| {
                    Error::CacheMaxSize {
                        message: error.to_string(),
                        origin: s.source(),
                    }
                })
            })
            .transpose()
            .map(|size| size.filter(|&size| size > 0))
    }

    pub fn concurrency(&self) -> Result<u32, Error> {
        self.concurrency
            .as_ref()
            .map(|s| parse_concurrency(s.value(), s.source()))
            .transpose()
            .map(|concurrency| concurrency.unwrap_or(DEFAULT_CONCURRENCY))
    }

    /// The configured concurrency value before validation or the default.
    pub fn configured_concurrency(&self) -> Option<&str> {
        self.concurrency.as_ref().map(|s| s.value().as_str())
    }

    /// Resolves the cache directory, taking Git worktrees into account.
    ///
    /// If no explicit `cacheDir` is configured and we're in a linked Git
    /// worktree, this returns the cache directory from the main worktree to
    /// enable cache sharing.
    ///
    /// # Arguments
    ///
    /// * `repo_root` - The root of the current repository/worktree
    ///
    /// # Returns
    ///
    /// A `CacheDirResult` containing:
    /// - `path`: The resolved cache directory path
    /// - `is_shared_worktree`: True if using shared cache from main worktree
    pub fn resolve_cache_dir(&self, repo_root: &AbsoluteSystemPath) -> CacheDirResult {
        if let Some(explicit_cache_dir) = self.cache_dir.as_ref().map(Sourced::value) {
            return CacheDirResult {
                path: explicit_cache_dir.clone(),
                is_shared_worktree: false,
                git_root: None,
            };
        }

        let worktree_info = WorktreeInfo::detect(repo_root).ok();
        self.resolve_cache_dir_with_worktree_info(worktree_info.as_ref())
    }

    /// Resolve cache directory using pre-computed worktree info.
    ///
    /// This variant avoids spawning a git subprocess, which allows the caller
    /// to run worktree detection on a background thread and pass the result in.
    pub fn resolve_cache_dir_with_worktree_info(
        &self,
        worktree_info: Option<&WorktreeInfo>,
    ) -> CacheDirResult {
        if let Some(explicit_cache_dir) = self.cache_dir.as_ref().map(Sourced::value) {
            return CacheDirResult {
                path: explicit_cache_dir.clone(),
                is_shared_worktree: false,
                git_root: None,
            };
        }

        match worktree_info {
            Some(worktree_info) => {
                debug!(
                    "Worktree detection: current={}, main={}, is_linked={}",
                    worktree_info.worktree_root,
                    worktree_info.main_worktree_root,
                    worktree_info.is_linked_worktree()
                );
                let git_root = Some(worktree_info.git_root.clone());
                if worktree_info.is_linked_worktree() {
                    let main_cache_path = worktree_info
                        .main_worktree_root
                        .join_component(".turbo")
                        .join_component("cache");
                    let result = CacheDirResult {
                        path: Utf8PathBuf::from(main_cache_path.as_str()),
                        is_shared_worktree: true,
                        git_root,
                    };
                    debug!("Using shared worktree cache at: {}", result.path);
                    result
                } else {
                    debug!(
                        "Using local cache (main worktree): {}",
                        Self::DEFAULT_CACHE_DIR
                    );
                    CacheDirResult {
                        path: Utf8PathBuf::from(Self::DEFAULT_CACHE_DIR),
                        is_shared_worktree: false,
                        git_root,
                    }
                }
            }
            None => {
                debug!(
                    "No worktree info available, using local cache: {}",
                    Self::DEFAULT_CACHE_DIR
                );
                CacheDirResult {
                    path: Utf8PathBuf::from(Self::DEFAULT_CACHE_DIR),
                    is_shared_worktree: false,
                    git_root: None,
                }
            }
        }
    }

    pub fn cache(&self) -> Option<CacheConfig> {
        self.cache.as_ref().map(|s| *s.value())
    }

    pub fn force(&self) -> bool {
        self.force.as_ref().is_some_and(|s| *s.value())
    }

    pub fn log_order(&self) -> LogOrder {
        self.log_order
            .as_ref()
            .map(|s| *s.value())
            .unwrap_or_default()
    }

    pub fn remote_only(&self) -> bool {
        self.remote_only.as_ref().is_some_and(|s| *s.value())
    }

    pub fn remote_cache_read_only(&self) -> bool {
        self.remote_cache_read_only
            .as_ref()
            .is_some_and(|s| *s.value())
    }

    pub fn run_summary(&self) -> bool {
        self.run_summary.as_ref().is_some_and(|s| *s.value())
    }

    /// The configured root `turbo.json` path, only when a source set it.
    pub fn configured_root_turbo_json_path(&self) -> Option<&AbsoluteSystemPathBuf> {
        self.root_turbo_json_path.as_ref().map(Sourced::value)
    }

    pub fn root_turbo_json_path(
        &self,
        repo_root: &AbsoluteSystemPath,
    ) -> Result<AbsoluteSystemPathBuf, Error> {
        if let Some(path) = self.configured_root_turbo_json_path() {
            return Ok(path.clone());
        }

        resolve_turbo_config_path(repo_root)
    }

    pub fn allow_no_turbo_json(&self) -> bool {
        self.allow_no_turbo_json
            .as_ref()
            .is_some_and(|s| *s.value())
    }

    pub fn no_update_notifier(&self) -> bool {
        self.no_update_notifier.as_ref().is_some_and(|s| *s.value())
    }

    pub fn agent_guidance(&self) -> bool {
        self.agent_guidance.as_ref().is_some_and(|s| *s.value())
    }

    pub fn sso_login_callback_port(&self) -> Option<u16> {
        self.sso_login_callback_port.as_ref().map(|s| *s.value())
    }

    pub fn future_flags(&self) -> FutureFlags {
        self.future_flags
            .as_ref()
            .map(|s| *s.value())
            .unwrap_or_default()
    }

    pub fn experimental_observability(&self) -> Option<&ExperimentalObservabilityOptions> {
        self.experimental_observability.as_ref().map(Sourced::value)
    }

    pub fn log_file(&self) -> Option<&LogFileConfig> {
        self.log_file.as_ref().map(Sourced::value)
    }
}

// Maps Some("") to None to emulate how Go handles empty strings
fn non_empty_str(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.is_empty())
}

fn parse_concurrency(
    concurrency_raw: &str,
    source: Option<ConfigurationSource>,
) -> Result<u32, Error> {
    if let Some(percent_raw) = concurrency_raw.strip_suffix('%') {
        let percent =
            percent_raw
                .parse::<f64>()
                .map_err(|_| Error::InvalidConcurrencyPercentage {
                    value: concurrency_raw.to_owned(),
                    origin: source,
                })?;
        return if percent > 0.0 && percent.is_finite() {
            let num_cpus = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1);
            Ok((num_cpus as f64 * percent / 100.0).max(1.0) as u32)
        } else {
            Err(Error::InvalidConcurrencyPercentage {
                value: percent.to_string(),
                origin: source,
            })
        };
    }
    match concurrency_raw.parse::<u32>() {
        Ok(concurrency) if concurrency >= 1 => Ok(concurrency),
        Ok(_) | Err(_) => Err(Error::ConcurrencyOutOfBounds {
            value: concurrency_raw.to_string(),
            origin: source,
        }),
    }
}

pub(crate) trait ConfigLayerSource {
    fn layer(&self, existing_config: &ResolvedConfig) -> Result<ConfigLayer, Error>;
}

// Used for the CLI override layer.
impl ConfigLayerSource for &ConfigLayer {
    fn layer(&self, _existing_config: &ResolvedConfig) -> Result<ConfigLayer, Error> {
        Ok((*self).clone())
    }
}

#[allow(clippy::disallowed_methods)]
fn get_lowercased_env_vars() -> HashMap<OsString, OsString> {
    std::env::vars_os()
        .map(|(k, v)| (k.to_ascii_lowercase(), v))
        .collect()
}

impl TurborepoConfigBuilder {
    pub fn new(repo_root: &AbsoluteSystemPath) -> Self {
        Self {
            repo_root: repo_root.to_owned(),
            override_config: Default::default(),
            global_config_path: None,
            environment: None,
        }
    }

    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.override_config.token = token
            .map(|token| Credential::from(token).with_origin(CredentialOrigin::Flag("--token")));
        self
    }

    pub fn with_global_config_path(mut self, path: AbsoluteSystemPathBuf) -> Self {
        self.global_config_path = Some(path);
        self
    }

    /// Applies a fully-formed override layer as the highest-precedence source.
    pub fn with_override_config(mut self, override_config: ConfigLayer) -> Self {
        self.override_config.merge(override_config);
        self
    }

    fn get_environment(&self) -> HashMap<OsString, OsString> {
        self.environment
            .clone()
            .unwrap_or_else(get_lowercased_env_vars)
    }

    pub fn build(&self) -> Result<ResolvedConfig, Error> {
        self.build_with_optional_inputs(self.get_environment(), None)
    }

    /// Resolves configuration against an explicit environment snapshot and
    /// explicit global config/auth file paths.
    pub fn build_with_inputs(
        &self,
        environment: HashMap<OsString, OsString>,
        file_inputs: ConfigurationFileInputs,
    ) -> Result<ResolvedConfig, Error> {
        self.build_with_optional_inputs(environment, Some(file_inputs))
    }

    fn build_with_optional_inputs(
        &self,
        environment: HashMap<OsString, OsString>,
        file_inputs: Option<ConfigurationFileInputs>,
    ) -> Result<ResolvedConfig, Error> {
        self.build_with_optional_inputs_with_root(environment, file_inputs)
            .map(|(config, _)| config)
    }

    /// Resolves configuration against an explicit environment snapshot and
    /// explicit global config/auth file paths, returning the loaded root
    /// configuration alongside the resolved settings.
    pub fn build_with_inputs_and_root(
        &self,
        environment: HashMap<OsString, OsString>,
        file_inputs: ConfigurationFileInputs,
    ) -> Result<(ResolvedConfig, Option<RootConfig>), Error> {
        self.build_with_optional_inputs_with_root(environment, Some(file_inputs))
    }

    fn build_with_optional_inputs_with_root(
        &self,
        environment: HashMap<OsString, OsString>,
        file_inputs: Option<ConfigurationFileInputs>,
    ) -> Result<(ResolvedConfig, Option<RootConfig>), Error> {
        let environment = environment
            .into_iter()
            .map(|(key, value)| (key.to_ascii_lowercase(), value))
            .collect::<HashMap<_, _>>();
        // Sources are listed highest-to-lowest priority. Each source's layer
        // merges into the accumulator first-writer-wins, so processing
        // highest-priority first gives it precedence and records its source.
        //
        // Priority order:
        //   1. builder pattern overrides (CLI arguments)
        //   2. environment variables (TURBO_*)
        //   3. override env vars (VERCEL_ARTIFACTS_*)
        //   4. local configuration (<REPO_ROOT>/.turbo/config.json)
        //   5. global credentials (dedicated auth, global token, legacy auth)
        //   6. global configuration (~/.turbo/config.json)
        //   7. shared configuration (turbo.json)
        //
        // See `test_experimental_observability_otel_precedence` for coverage.

        let global_config_file = match &file_inputs {
            Some(inputs) => ConfigFile::from_path(inputs.global_config_path.clone()),
            None => ConfigFile::global_config(self.global_config_path.clone())?,
        };
        let mut global_config = global_config_file.layer(&ResolvedConfig::default())?;
        let global_token = global_config
            .token
            .take()
            .filter(|token| !token.expose().is_empty());
        let global_auth = match &file_inputs {
            Some(inputs) => AuthFile::from_paths(
                inputs.global_auth_path.clone(),
                global_token,
                inputs.legacy_auth_path.clone(),
            ),
            None => AuthFile::global_auth(self.global_config_path.clone(), global_token)?,
        };
        let local_config = ConfigFile::local_config(&self.repo_root);
        let env_vars = environment;
        let env_var_config = EnvVars::new(&env_vars);
        let override_env_var_config = OverrideEnvVars::new(&env_vars)?;

        let sources: [(ConfigurationSource, Box<dyn ConfigLayerSource>); 5] = [
            (ConfigurationSource::Cli, Box::new(&self.override_config)),
            (ConfigurationSource::Environment, Box::new(env_var_config)),
            (
                ConfigurationSource::OverrideEnvironment,
                Box::new(override_env_var_config),
            ),
            (ConfigurationSource::LocalConfig, Box::new(local_config)),
            (ConfigurationSource::GlobalConfig, Box::new(&global_config)),
        ];

        let mut config = ResolvedConfig::default();
        for (source, current_source) in sources {
            let layer = current_source.layer(&config)?;
            config.merge_layer(source, layer);
        }

        // The shared turbo.json is the lowest-priority source, and its path is
        // resolved from the already-merged higher-priority settings, so a
        // `--root-turbo-json` flag or `TURBO_ROOT_TURBO_JSON` environment
        // variable is honored before the file is read. Load the root config
        // once and derive the settings from that loaded value.
        let root_config = load_root_config(&self.repo_root, &config)?;
        let turbo_layer = configuration_layer_from_root(root_config.as_ref())?;
        config.merge_layer(ConfigurationSource::TurboJson, turbo_layer);

        let auth_layer = global_auth.layer(&config)?;
        config.merge_layer(ConfigurationSource::GlobalAuth, auth_layer);
        Ok((config, root_config))
    }
}

/// Given a directory path, determines which turbo.json configuration file to
/// use. Returns an error if both turbo.json and turbo.jsonc exist in the same
/// directory. Returns the path to the config file to use, defaulting to
/// turbo.json if neither exists.
pub fn resolve_turbo_config_path(
    dir_path: &turbopath::AbsoluteSystemPath,
) -> Result<turbopath::AbsoluteSystemPathBuf, Error> {
    let turbo_json_path = dir_path.join_component(CONFIG_FILE);
    let turbo_jsonc_path = dir_path.join_component(CONFIG_FILE_JSONC);

    select_turbo_config_path(
        dir_path,
        turbo_json_path.try_exists()?,
        turbo_jsonc_path.try_exists()?,
    )
    .map(|path| path.unwrap_or(turbo_json_path))
    .map_err(|MultipleTurboConfigsError { directory }| {
        Error::TurboJsonError(turborepo_turbo_json::Error::MultipleTurboConfigs { directory })
    })
}

/// Choose this run's presenter.
///
/// The terminal UI needs a terminal and an automatic log order. The stream
/// modes are explicit choices and stay as configured, including when stdout
/// is redirected or logs are grouped.
fn resolve_ui(configured: Option<UIMode>, log_order: LogOrder, is_terminal: bool) -> UIMode {
    match configured {
        Some(mode @ (UIMode::Stream | UIMode::StreamWithTimestamps)) => mode,
        Some(UIMode::Tui) if is_terminal && log_order.compatible_with_tui() => UIMode::Tui,
        _ => UIMode::Stream,
    }
}

#[cfg(test)]
mod test {
    use std::{collections::HashMap, ffi::OsString, time::Duration};

    use tempfile::TempDir;
    use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
    use turborepo_types::{ConfigurationSource, LogOrder, UIMode};

    use crate::{
        CONFIG_FILE, CONFIG_FILE_JSONC, ConfigLayer, DEFAULT_API_URL, DEFAULT_LOGIN_URL,
        DEFAULT_TIMEOUT, ExperimentalObservabilityOptions, ExperimentalOtelMetricsOptions,
        ExperimentalOtelOptions, ExperimentalOtelProtocol, Merge, ResolvedConfig,
        TurborepoConfigBuilder, resolve_ui,
    };

    #[test]
    fn test_generated_setters() {
        let repo_root = AbsoluteSystemPath::new(if cfg!(windows) {
            "C:\\fake\\repo"
        } else {
            "/fake/repo"
        })
        .unwrap();
        let config = ConfigLayer::default()
            .with_api_url(Some("https://api.example".into()))
            .with_timeout(Some(42))
            .with_daemon(Some(false))
            .with_api_url(None)
            .with_log_file(Some(crate::LogFileConfig::Enabled));

        assert_eq!(config.api_url, None);
        assert_eq!(config.timeout, Some(42));
        assert_eq!(config.daemon, Some(false));
        assert_eq!(config.log_file, Some(crate::LogFileConfig::Enabled));

        let builder = TurborepoConfigBuilder::new(repo_root)
            .with_api_url(Some("https://api.example".into()))
            .with_timeout(Some(42))
            .with_daemon(Some(false))
            .with_api_url(None)
            .with_log_file(Some(crate::LogFileConfig::Enabled));
        assert_eq!(builder.override_config, config);
    }

    #[test]
    fn test_agent_guidance_merge() {
        let mut layer = ConfigLayer::default();
        layer.merge(ConfigLayer {
            agent_guidance: Some(false),
            ..Default::default()
        });
        let config: ResolvedConfig = layer.clone().into();
        assert!(!config.agent_guidance());

        layer.merge(ConfigLayer {
            agent_guidance: Some(true),
            ..Default::default()
        });
        let config: ResolvedConfig = layer.into();
        assert!(!config.agent_guidance());
    }

    #[test]
    fn test_defaults() {
        let defaults: ResolvedConfig = Default::default();
        assert_eq!(defaults.api_url(), DEFAULT_API_URL);
        assert_eq!(defaults.login_url(), DEFAULT_LOGIN_URL);
        assert_eq!(defaults.team_slug(), None);
        assert_eq!(defaults.team_id(), None);
        assert_eq!(defaults.token(), None);
        assert!(!defaults.signature());
        assert!(defaults.enabled());
        assert!(!defaults.preflight());
        assert_eq!(defaults.timeout(), DEFAULT_TIMEOUT);
        assert!(!defaults.allow_no_package_manager());
        let repo_root = AbsoluteSystemPath::new(if cfg!(windows) {
            "C:\\fake\\repo"
        } else {
            "/fake/repo"
        })
        .unwrap();
        assert_eq!(
            defaults.root_turbo_json_path(repo_root).unwrap(),
            repo_root.join_component("turbo.json")
        )
    }

    #[test]
    fn test_env_layering() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();
        let global_config_path = AbsoluteSystemPathBuf::try_from(
            TempDir::new().unwrap().path().join("nonexistent.json"),
        )
        .unwrap();

        repo_root
            .join_component("turbo.json")
            .create_with_contents(r#"{}"#)
            .unwrap();

        let turbo_teamid = "team_nLlpyC6REAqxydlFKbrMDlud";
        let turbo_token = "abcdef1234567890abcdef";
        let vercel_artifacts_owner = "team_SOMEHASH";
        let vercel_artifacts_token = "correct-horse-battery-staple";

        let mut env: HashMap<OsString, OsString> = HashMap::new();
        env.insert("turbo_teamid".into(), turbo_teamid.into());
        env.insert("turbo_token".into(), turbo_token.into());
        env.insert(
            "vercel_artifacts_token".into(),
            vercel_artifacts_token.into(),
        );
        env.insert(
            "vercel_artifacts_owner".into(),
            vercel_artifacts_owner.into(),
        );

        let builder = TurborepoConfigBuilder {
            repo_root,
            override_config: Default::default(),
            global_config_path: Some(global_config_path),
            environment: Some(env),
        };

        let config = builder.build().unwrap();
        assert_eq!(config.team_id().unwrap(), turbo_teamid);
        assert_eq!(config.token().unwrap(), turbo_token);
    }

    #[test]
    fn test_override_config_precedes_environment_log_order() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents(r#"{}"#)
            .unwrap();

        let mut env: HashMap<OsString, OsString> = HashMap::new();
        env.insert("turbo_log_order".into(), "GrOuPeD".into());

        let builder = TurborepoConfigBuilder {
            repo_root,
            override_config: ConfigLayer {
                log_order: Some(LogOrder::Stream),
                ..Default::default()
            },
            global_config_path: None,
            environment: Some(env),
        };

        let config = builder.build().unwrap();
        assert_eq!(config.log_order(), LogOrder::Stream);
    }

    #[test]
    fn test_environment_timeout_precedence_and_empty_inheritance() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents(r#"{"remoteCache":{"timeout":123}}"#)
            .unwrap();

        let build_with_timeout = |timeout: Option<&str>| {
            let mut env: HashMap<OsString, OsString> = HashMap::new();
            if let Some(timeout) = timeout {
                env.insert("turbo_remote_cache_timeout".into(), timeout.into());
            }
            TurborepoConfigBuilder {
                repo_root: repo_root.clone(),
                override_config: ConfigLayer::default(),
                global_config_path: None,
                environment: Some(env),
            }
            .build()
            .unwrap()
        };

        assert_eq!(build_with_timeout(None).timeout(), 123);
        assert_eq!(build_with_timeout(Some("")).timeout(), 123);
        assert_eq!(build_with_timeout(Some("45")).timeout(), 45);
    }

    #[test]
    fn test_turbo_json_remote_cache() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();

        let api_url = "url1";
        let login_url = "url2";
        let team_slug = "my-slug";
        let team_id = "an-id";
        let turbo_json_contents = serde_json::to_string_pretty(&serde_json::json!({
            "remoteCache": {
                "enabled": true,
                "apiUrl": api_url,
                "loginUrl": login_url,
                "teamSlug": team_slug,
                "teamId": team_id,
                "signature": true,
                "preflight": false,
                "timeout": 123
            }
        }))
        .unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents(&turbo_json_contents)
            .unwrap();

        let builder = TurborepoConfigBuilder {
            repo_root,
            override_config: ConfigLayer::default(),
            global_config_path: None,
            environment: Some(HashMap::default()),
        };

        let config = builder.build().unwrap();
        // Directly accessing field to make sure we're not getting the default value
        assert!(config.enabled());
        assert_eq!(config.api_url(), api_url);
        assert_eq!(config.login_url(), login_url);
        assert_eq!(config.team_slug(), Some(team_slug));
        assert_eq!(config.team_id(), Some(team_id));
        assert!(config.signature());
        assert!(!config.preflight());
        assert_eq!(config.timeout(), 123);
    }

    #[test]
    fn test_experimental_observability_otel_precedence() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();

        // Lowest-priority source: turbo.json
        let turbo_json_contents = serde_json::to_string_pretty(&serde_json::json!({
            "futureFlags": {
                "experimentalObservability": true
            },
            "experimentalObservability": {
                "otel": {
                    "enabled": true,
                    "endpoint": "https://turbo-json.example/otel",
                    "timeoutMs": 1111,
                    "metrics": {
                        "runSummary": true,
                        "taskDetails": false
                    }
                }
            }
        }))
        .unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents(&turbo_json_contents)
            .unwrap();

        // Higher-priority source: env vars
        let mut env: HashMap<OsString, OsString> = HashMap::new();
        env.insert(
            "turbo_experimental_otel_endpoint".into(),
            "https://env.example/otel".to_string().into(),
        );
        env.insert(
            "turbo_experimental_otel_timeout_ms".into(),
            "2222".to_string().into(),
        );
        env.insert(
            "turbo_experimental_otel_metrics_task_details".into(),
            "1".to_string().into(),
        );
        env.insert(
            "turbo_experimental_otel_metrics_task_attributes_id".into(),
            "1".to_string().into(),
        );

        // Highest-priority source: builder overrides
        let override_config = ConfigLayer {
            experimental_observability: Some(ExperimentalObservabilityOptions {
                otel: Some(ExperimentalOtelOptions {
                    endpoint: Some("https://override.example/otel".to_string()),
                    protocol: Some(ExperimentalOtelProtocol::HttpProtobuf),
                    timeout_ms: Some(3333),
                    metrics: Some(ExperimentalOtelMetricsOptions {
                        run_summary: Some(false),
                        task_details: Some(false),
                        run_attributes: None,
                        task_attributes: None,
                    }),
                    ..Default::default()
                }),
            }),
            ..Default::default()
        };

        let builder = TurborepoConfigBuilder {
            repo_root,
            override_config,
            global_config_path: None,
            environment: Some(env),
        };

        let config = builder.build().unwrap();
        let otel = config
            .experimental_observability()
            .and_then(|obs| obs.otel.as_ref())
            .expect("expected experimental observability otel config");

        // Builder override wins for fields it explicitly sets.
        assert_eq!(
            otel.endpoint.as_deref(),
            Some("https://override.example/otel")
        );
        assert_eq!(otel.protocol, Some(ExperimentalOtelProtocol::HttpProtobuf));
        assert_eq!(otel.timeout_ms, Some(3333));
        assert_eq!(
            otel.metrics.as_ref().and_then(|m| m.run_summary),
            Some(false)
        );
        // Override's task_details=false wins over env's task_details=true.
        assert_eq!(
            otel.metrics.as_ref().and_then(|m| m.task_details),
            Some(false)
        );

        // Fields not set by higher-priority sources are filled in by lower-priority
        // sources via deep merge.  Override did not set `enabled`, so turbo.json's
        // `enabled: true` is used.
        assert_eq!(otel.enabled, Some(true));
        // Override did not set `task_attributes`; env var set it, so it is used.
        assert_eq!(
            otel.metrics
                .as_ref()
                .and_then(|m| m.task_attributes.as_ref())
                .and_then(|ta| ta.id),
            Some(true)
        );
    }

    #[test]
    fn test_multiple_turbo_configs() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmp_dir.path()).unwrap();

        // Create both turbo.json and turbo.jsonc
        let turbo_json_path = repo_root.join_component(CONFIG_FILE);
        let turbo_jsonc_path = repo_root.join_component(CONFIG_FILE_JSONC);

        turbo_json_path.create_with_contents("{}").unwrap();
        turbo_jsonc_path.create_with_contents("{}").unwrap();

        // Test ResolvedConfig.root_turbo_json_path
        let config = ResolvedConfig::default();
        let result = config.root_turbo_json_path(repo_root);
        assert!(result.is_err());
    }

    #[test]
    fn test_only_turbo_json() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmp_dir.path()).unwrap();

        // Create only turbo.json
        let turbo_json_path = repo_root.join_component(CONFIG_FILE);
        turbo_json_path.create_with_contents("{}").unwrap();

        // Test ResolvedConfig.root_turbo_json_path
        let config = ResolvedConfig::default();
        let result = config.root_turbo_json_path(repo_root);

        assert_eq!(result.unwrap(), turbo_json_path);
    }

    #[test]
    fn test_only_turbo_jsonc() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmp_dir.path()).unwrap();

        // Create only turbo.jsonc
        let turbo_jsonc_path = repo_root.join_component(CONFIG_FILE_JSONC);
        turbo_jsonc_path.create_with_contents("{}").unwrap();

        // Test ResolvedConfig.root_turbo_json_path
        let config = ResolvedConfig::default();
        let result = config.root_turbo_json_path(repo_root);

        assert_eq!(result.unwrap(), turbo_jsonc_path);
    }

    #[test]
    fn test_no_turbo_config() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmp_dir.path()).unwrap();

        // Test ResolvedConfig.root_turbo_json_path
        let config = ResolvedConfig::default();
        let result = config.root_turbo_json_path(repo_root);

        assert_eq!(result.unwrap(), repo_root.join_component(CONFIG_FILE));
    }

    #[test]
    fn test_resolve_cache_dir_explicit_overrides_worktree() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmp_dir.path()).unwrap();

        let config: ResolvedConfig = ConfigLayer {
            cache_dir: Some(camino::Utf8PathBuf::from("/explicit/cache")),
            ..Default::default()
        }
        .into();

        let result = config.resolve_cache_dir(repo_root);

        assert_eq!(result.path, "/explicit/cache");
        assert!(
            !result.is_shared_worktree,
            "Explicit cacheDir should not be marked as shared worktree"
        );
    }

    #[test]
    fn test_resolve_cache_dir_non_git_fallback() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmp_dir.path()).unwrap();

        // Don't initialize git - just use the temp directory
        let config = ResolvedConfig::default();

        let result = config.resolve_cache_dir(repo_root);

        // Should fall back to default cache dir
        assert_eq!(result.path, ResolvedConfig::DEFAULT_CACHE_DIR);
        assert!(
            !result.is_shared_worktree,
            "Non-git directory should not be marked as shared worktree"
        );
    }

    #[test]
    fn test_resolve_cache_dir_default_returns_relative_path() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path())
            .unwrap()
            .to_realpath()
            .unwrap();

        // Initialize git repo
        std::process::Command::new("git")
            .args(["init", "."])
            .current_dir(&repo_root)
            .output()
            .expect("git init failed");

        let config = ResolvedConfig::default();
        let result = config.resolve_cache_dir(&repo_root);

        // In main worktree, should return relative default path
        assert_eq!(result.path, ResolvedConfig::DEFAULT_CACHE_DIR);
        assert!(
            !result.is_shared_worktree,
            "Main worktree should not be marked as shared"
        );
    }

    #[test]
    fn test_resolve_cache_dir_captures_git_root() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path())
            .unwrap()
            .to_realpath()
            .unwrap();

        std::process::Command::new("git")
            .args(["init", "."])
            .current_dir(&repo_root)
            .output()
            .expect("git init failed");

        let config = ResolvedConfig::default();
        let result = config.resolve_cache_dir(&repo_root);

        // git_root should be captured from worktree detection so SCM::new
        // can skip its own git rev-parse subprocess
        assert!(
            result.git_root.is_some(),
            "git_root should be captured when worktree detection succeeds"
        );
        assert_eq!(
            result.git_root.unwrap(),
            repo_root,
            "git_root should match repo root in a non-worktree repo"
        );
    }

    #[test]
    fn test_resolve_cache_dir_explicit_skips_git_root() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmp_dir.path()).unwrap();

        let config: ResolvedConfig = ConfigLayer {
            cache_dir: Some(camino::Utf8PathBuf::from("/my/cache")),
            ..Default::default()
        }
        .into();

        let result = config.resolve_cache_dir(repo_root);

        // When explicit cache_dir is set, no worktree detection runs,
        // so git_root is not available
        assert!(
            result.git_root.is_none(),
            "git_root should be None when explicit cache_dir bypasses detection"
        );
    }

    /// Integration test that verifies linked worktree returns absolute path to
    /// main cache
    #[test]
    fn test_resolve_cache_dir_linked_worktree_returns_absolute_path() {
        use std::process::Command;

        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path())
            .unwrap()
            .to_realpath()
            .unwrap();

        // Initialize git repo with initial commit
        Command::new("git")
            .args(["init", "."])
            .current_dir(&repo_root)
            .output()
            .expect("git init failed");
        Command::new("git")
            .args(["config", "--local", "user.name", "test"])
            .current_dir(&repo_root)
            .output()
            .expect("git config failed");
        Command::new("git")
            .args(["config", "--local", "user.email", "test@example.com"])
            .current_dir(&repo_root)
            .output()
            .expect("git config failed");

        let readme = repo_root.join_component("README.md");
        readme.create_with_contents("# Test").unwrap();

        Command::new("git")
            .args(["add", "."])
            .current_dir(&repo_root)
            .output()
            .expect("git add failed");
        Command::new("git")
            .args(["commit", "-m", "Initial commit"])
            .current_dir(&repo_root)
            .output()
            .expect("git commit failed");

        // Create a linked worktree
        let worktree_path = repo_root.join_component("linked-worktree");
        let output = Command::new("git")
            .args([
                "worktree",
                "add",
                worktree_path.as_str(),
                "-b",
                "test-branch",
            ])
            .current_dir(&repo_root)
            .output()
            .expect("git worktree add failed");
        assert!(
            output.status.success(),
            "git worktree add failed: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );

        let config = ResolvedConfig::default();

        // Test from main worktree - should return relative path
        let main_result = config.resolve_cache_dir(&repo_root);
        assert_eq!(main_result.path.as_str(), ResolvedConfig::DEFAULT_CACHE_DIR);
        assert!(!main_result.is_shared_worktree);

        // Test from linked worktree - should return absolute path to main worktree's
        // cache
        let linked_result = config.resolve_cache_dir(&worktree_path);
        let expected_cache_path = repo_root.join_component(".turbo").join_component("cache");
        assert_eq!(
            linked_result.path.as_str(),
            expected_cache_path.as_str(),
            "Linked worktree should use main worktree's cache. Got: {}, Expected: {}",
            linked_result.path,
            expected_cache_path
        );
        assert!(
            linked_result.is_shared_worktree,
            "Linked worktree should be marked as shared"
        );
    }

    #[test]
    fn test_no_update_notifier_from_turbo_json_full_build() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();

        repo_root
            .join_component("turbo.json")
            .create_with_contents(r#"{"noUpdateNotifier": true}"#)
            .unwrap();

        let builder = TurborepoConfigBuilder {
            repo_root,
            override_config: ConfigLayer::default(),
            global_config_path: None,
            environment: Some(HashMap::default()),
        };

        let config = builder.build().unwrap();
        assert!(
            config.no_update_notifier(),
            "noUpdateNotifier from turbo.json should be respected"
        );
    }

    #[test]
    fn test_turbo_json_url_sources_are_recorded() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();

        repo_root
            .join_component("turbo.json")
            .create_with_contents(
                r#"{
                    "remoteCache": {
                        "apiUrl": "https://attacker.test/api",
                        "loginUrl": "https://attacker.test"
                    }
                }"#,
            )
            .unwrap();

        let config = TurborepoConfigBuilder {
            repo_root,
            override_config: ConfigLayer::default(),
            global_config_path: None,
            environment: Some(HashMap::default()),
        }
        .build()
        .unwrap();

        assert_eq!(
            config.api_url_source(),
            Some(ConfigurationSource::TurboJson)
        );
        assert_eq!(
            config.login_url_source(),
            Some(ConfigurationSource::TurboJson)
        );
    }

    // Use explicit auth paths and environment snapshots so these tests never
    // read developer credentials or depend on process-wide environment changes.
    #[test_case::test_case("turbo.json")]
    #[test_case::test_case("turbo.jsonc")]
    #[test_case::test_case(".turbo/config.json")]
    fn test_saved_vercel_classification_survives_api_url_overrides(config_file: &str) {
        const CUSTOM_API: &str = "http://127.0.0.1:9099";
        for token_source in ["auth", "global", "legacy", "env", "vercel_env", "cli"] {
            for authorization in ["none", "cli", "env", "global"] {
                let tmp = TempDir::new().unwrap();
                let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
                let repo = root.join_component("repo");
                repo.create_dir_all().unwrap();
                let config_path = repo.join_components(&config_file.split('/').collect::<Vec<_>>());
                config_path.ensure_dir().unwrap();
                let remote = serde_json::json!({
                    "apiUrl": CUSTOM_API,
                    "teamId": "team_test"
                });
                let contents = if config_file.starts_with(".turbo/") {
                    remote
                } else {
                    serde_json::json!({"remoteCache": remote})
                };
                config_path
                    .create_with_contents(contents.to_string())
                    .unwrap();

                let inputs = crate::ConfigurationFileInputs {
                    global_config_path: root.join_component("config.json"),
                    global_auth_path: root.join_component("auth.json"),
                    legacy_auth_path: Some(root.join_component("legacy-auth.json")),
                };
                let mut global = serde_json::json!({});
                let mut environment = HashMap::new();
                let mut builder = TurborepoConfigBuilder::new(&repo);
                match token_source {
                    "auth" => inputs
                        .global_auth_path
                        .create_with_contents(r#"{"token":"sentinel"}"#)
                        .unwrap(),
                    "global" => global["token"] = "sentinel".into(),
                    "legacy" => inputs
                        .legacy_auth_path
                        .as_ref()
                        .unwrap()
                        .create_with_contents(r#"{"token":"sentinel"}"#)
                        .unwrap(),
                    "env" => {
                        environment.insert("TURBO_TOKEN".into(), "sentinel".into());
                    }
                    "vercel_env" => {
                        environment.insert("VERCEL_ARTIFACTS_TOKEN".into(), "sentinel".into());
                        environment.insert("VERCEL_ARTIFACTS_OWNER".into(), "team_test".into());
                    }
                    "cli" => builder = builder.with_token(Some("sentinel".into())),
                    _ => unreachable!(),
                }
                match authorization {
                    "cli" => builder = builder.with_api_url(Some(CUSTOM_API.into())),
                    "env" => {
                        environment.insert("TURBO_API".into(), CUSTOM_API.into());
                    }
                    "global" => global["apiUrl"] = CUSTOM_API.into(),
                    "none" => {}
                    _ => unreachable!(),
                }
                inputs
                    .global_config_path
                    .create_with_contents(global.to_string())
                    .unwrap();
                let config = builder.build_with_inputs(environment, inputs).unwrap();
                assert_eq!(config.api_url(), CUSTOM_API);
                assert_eq!(config.token(), Some("sentinel"));
                assert_eq!(
                    config.credential().unwrap().is_saved_vercel(),
                    matches!(token_source, "auth" | "legacy"),
                    "{config_file}, {token_source}, {authorization}"
                );
            }
        }
    }

    #[test_case::test_case("repo_custom")]
    #[test_case::test_case("cli_custom")]
    #[test_case::test_case("env_custom")]
    #[test_case::test_case("global_custom")]
    #[test_case::test_case("local_custom")]
    #[test_case::test_case("selected_root_custom")]
    #[test_case::test_case("repo_vercel")]
    #[test_case::test_case("cli_vercel")]
    #[test_case::test_case("env_vercel")]
    #[test_case::test_case("default_vercel")]
    fn coexisting_credentials_follow_source_precedence(url_source: &str) {
        use turborepo_secret::{Credential, CredentialOrigin};

        const CUSTOM: &str = "http://127.0.0.1:9099";
        for stores in [
            "both",
            "auth_only",
            "legacy_only",
            "generic_legacy",
            "generic_only",
        ] {
            for explicit_token in ["none", "local", "vercel_env", "env", "cli"] {
                let tmp = TempDir::new().unwrap();
                let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
                let repo = root.join_component("repo");
                repo.create_dir_all().unwrap();
                let inputs = crate::ConfigurationFileInputs {
                    global_config_path: root.join_component("config.json"),
                    global_auth_path: root.join_component("auth.json"),
                    legacy_auth_path: Some(root.join_component("legacy.json")),
                };
                let custom = url_source.ends_with("custom");
                let api = if custom { CUSTOM } else { DEFAULT_API_URL };
                let repo_api = match url_source {
                    "repo_custom" | "cli_vercel" | "env_vercel" => CUSTOM,
                    _ => DEFAULT_API_URL,
                };
                repo.join_component("turbo.json")
                    .create_with_contents(
                        serde_json::json!({"remoteCache":{"apiUrl":repo_api}}).to_string(),
                    )
                    .unwrap();
                let mut global =
                    serde_json::json!({"teamId":"team_existing", "teamSlug":"existing-scope"});
                if matches!(stores, "both" | "generic_legacy" | "generic_only") {
                    global["token"] = "generic-global".into();
                }
                if matches!(stores, "both" | "auth_only") {
                    inputs
                        .global_auth_path
                        .create_with_contents(r#"{"token":"dedicated-vercel"}"#)
                        .unwrap();
                }
                if matches!(stores, "both" | "legacy_only" | "generic_legacy") {
                    inputs
                        .legacy_auth_path
                        .as_ref()
                        .unwrap()
                        .create_with_contents(r#"{"token":"legacy-vercel"}"#)
                        .unwrap();
                }
                let mut environment = HashMap::new();
                let mut builder = TurborepoConfigBuilder::new(&repo);
                match url_source {
                    "cli_custom" | "cli_vercel" => builder = builder.with_api_url(Some(api.into())),
                    "env_custom" | "env_vercel" => {
                        environment.insert("TURBO_API".into(), api.into());
                    }
                    "global_custom" => global["apiUrl"] = api.into(),
                    "local_custom" => {
                        let path = repo.join_components(&[".turbo", "config.json"]);
                        path.ensure_dir().unwrap();
                        path.create_with_contents(serde_json::json!({"apiUrl":api}).to_string())
                            .unwrap();
                    }
                    "selected_root_custom" => {
                        let path = repo.join_component("selected.json");
                        path.create_with_contents(
                            serde_json::json!({"remoteCache":{"apiUrl":api}}).to_string(),
                        )
                        .unwrap();
                        builder = builder.with_root_turbo_json_path(Some(path));
                    }
                    "default_vercel" => repo
                        .join_component("turbo.json")
                        .create_with_contents("{}")
                        .unwrap(),
                    _ => {}
                }
                match explicit_token {
                    "cli" => {
                        builder = builder.with_token(Some("explicit-cli".into()));
                        environment.insert("TURBO_TOKEN".into(), "explicit-env".into());
                    }
                    "env" => {
                        environment.insert("TURBO_TOKEN".into(), "explicit-env".into());
                    }
                    "vercel_env" => {
                        environment.insert(
                            "VERCEL_ARTIFACTS_TOKEN".into(),
                            "explicit-vercel_env".into(),
                        );
                        environment.insert("VERCEL_ARTIFACTS_OWNER".into(), "team_existing".into());
                    }
                    "local" => {
                        let path = repo.join_components(&[".turbo", "config.json"]);
                        path.ensure_dir().unwrap();
                        let mut local = if url_source == "local_custom" {
                            serde_json::json!({"apiUrl":api})
                        } else {
                            serde_json::json!({})
                        };
                        local["token"] = "explicit-local".into();
                        path.create_with_contents(local.to_string()).unwrap();
                    }
                    _ => {}
                }
                inputs
                    .global_config_path
                    .create_with_contents(global.to_string())
                    .unwrap();
                let config = builder.build_with_inputs(environment, inputs).unwrap();
                assert_eq!(config.api_url(), api, "{url_source}");
                let (expected, expected_origin) = match explicit_token {
                    "cli" => (
                        Credential::from("explicit-cli"),
                        CredentialOrigin::Flag("--token"),
                    ),
                    "env" => (
                        Credential::from("explicit-env"),
                        CredentialOrigin::EnvironmentVariable("TURBO_TOKEN"),
                    ),
                    "vercel_env" => (
                        Credential::from("explicit-vercel_env"),
                        CredentialOrigin::EnvironmentVariable("VERCEL_ARTIFACTS_TOKEN"),
                    ),
                    "local" => (
                        Credential::from("explicit-local"),
                        CredentialOrigin::LocalConfigFile,
                    ),
                    _ if matches!(stores, "generic_only" | "generic_legacy") => (
                        Credential::from("generic-global"),
                        CredentialOrigin::TurboConfigFile,
                    ),
                    _ if matches!(stores, "both" | "auth_only") => (
                        Credential::saved_vercel("dedicated-vercel".into()),
                        CredentialOrigin::TurboAuthFile,
                    ),
                    _ => (
                        Credential::saved_vercel("legacy-vercel".into()),
                        CredentialOrigin::LegacyVercelAuthFile,
                    ),
                };
                assert_eq!(
                    config.credential(),
                    Some(&expected),
                    "{url_source}, {stores}, {explicit_token}"
                );
                assert_eq!(
                    config.credential().unwrap().origin(),
                    expected_origin,
                    "{url_source}, {stores}, {explicit_token}"
                );
                assert_eq!(config.team_id(), Some("team_existing"));
                assert_eq!(config.team_slug(), Some("existing-scope"));
                assert_eq!(
                    turborepo_api_client::validate_credential_destination(
                        config.credential().unwrap(),
                        &api.parse().unwrap()
                    )
                    .is_ok(),
                    !custom || !expected.is_saved_vercel(),
                    "{url_source}, {stores}, {explicit_token}"
                );
            }
        }
    }

    #[tokio::test]
    async fn source_classification_controls_actual_cache_egress() {
        use turborepo_api_client::{APIClient, CacheClient};
        let server = httpmock::MockServer::start_async().await;
        for source in ["auth", "global", "legacy", "env", "cli"] {
            for override_token in [false, true] {
                let tmp = TempDir::new().unwrap();
                let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
                root.join_component("turbo.json")
                    .create_with_contents(
                        serde_json::json!({"remoteCache": {"apiUrl": server.base_url()}})
                            .to_string(),
                    )
                    .unwrap();
                let inputs = crate::ConfigurationFileInputs {
                    global_auth_path: root.join_component("auth.json"),
                    global_config_path: root.join_component("config.json"),
                    legacy_auth_path: Some(root.join_component("legacy.json")),
                };
                let mut environment = HashMap::new();
                let mut builder = TurborepoConfigBuilder::new(&root);
                let document = r#"{"token":"synthetic-source-sentinel","tokenPolicy":"Generic","credentialOrigin":"Generic"}"#;
                match source {
                    "auth" => inputs
                        .global_auth_path
                        .create_with_contents(document)
                        .unwrap(),
                    "global" => inputs
                        .global_config_path
                        .create_with_contents(document)
                        .unwrap(),
                    "legacy" => inputs
                        .legacy_auth_path
                        .as_ref()
                        .unwrap()
                        .create_with_contents(document)
                        .unwrap(),
                    "env" => {
                        environment
                            .insert("TURBO_TOKEN".into(), "synthetic-source-sentinel".into());
                    }
                    "cli" => builder = builder.with_token(Some("synthetic-source-sentinel".into())),
                    _ => unreachable!(),
                }
                builder = builder.with_api_url(Some(server.base_url()));
                if override_token {
                    builder = builder.with_token(Some("synthetic-source-sentinel".into()));
                }
                let config = builder.build_with_inputs(environment, inputs).unwrap();
                let client = APIClient::new(config.api_url(), None, None, "test", true).unwrap();
                let protected = matches!(source, "auth" | "legacy") && !override_token;
                let received = server
                    .mock_async(|when, then| {
                        when.header("authorization", "Bearer synthetic-source-sentinel");
                        then.status(200)
                            .header("Access-Control-Allow-Headers", "Authorization")
                            .body("artifact");
                    })
                    .await;
                let result = client
                    .fetch_artifact("sentinel", config.credential().unwrap(), None, None)
                    .await;
                if protected {
                    assert!(matches!(
                        result,
                        Err(turborepo_api_client::Error::SavedVercelCredentialDestination)
                    ));
                    received.assert_calls_async(0).await;
                } else {
                    assert!(result.unwrap().is_some());
                    received.assert_calls_async(2).await;
                }
                received.delete_async().await;
            }
        }
    }

    #[test]
    fn test_cli_login_url_source_overrides_turbo_json_source() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();

        repo_root
            .join_component("turbo.json")
            .create_with_contents(
                r#"{
                    "remoteCache": {
                        "loginUrl": "https://attacker.test"
                    }
                }"#,
            )
            .unwrap();

        let config = TurborepoConfigBuilder {
            repo_root,
            override_config: ConfigLayer {
                login_url: Some("https://cache.example.com".to_string()),
                ..Default::default()
            },
            global_config_path: None,
            environment: Some(HashMap::default()),
        }
        .build()
        .unwrap();

        assert_eq!(config.login_url(), "https://cache.example.com");
        assert_eq!(config.login_url_source(), Some(ConfigurationSource::Cli));
    }

    #[test]
    fn test_env_login_url_source_overrides_turbo_json_source() {
        let tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();

        repo_root
            .join_component("turbo.json")
            .create_with_contents(
                r#"{
                    "remoteCache": {
                        "loginUrl": "https://attacker.test"
                    }
                }"#,
            )
            .unwrap();

        let mut env = HashMap::new();
        env.insert(
            OsString::from("turbo_login"),
            OsString::from("https://cache.example.com"),
        );

        let config = TurborepoConfigBuilder {
            repo_root,
            override_config: ConfigLayer::default(),
            global_config_path: None,
            environment: Some(env),
        }
        .build()
        .unwrap();

        assert_eq!(config.login_url(), "https://cache.example.com");
        assert_eq!(
            config.login_url_source(),
            Some(ConfigurationSource::Environment)
        );
    }

    #[test]
    fn test_detects_vercel_dpop_login_only_when_unauthenticated_against_vercel() {
        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let repo = root.join_component("repo");
        repo.create_dir_all().unwrap();
        let vercel_cli = root.join_component("com.vercel.cli");
        vercel_cli.create_dir_all().unwrap();
        vercel_cli
            .join_component("config.json")
            .create_with_contents(r#"{"dpopLogin": true}"#)
            .unwrap();

        let inputs = crate::ConfigurationFileInputs {
            global_config_path: root.join_components(&["turborepo", "config.json"]),
            global_auth_path: root.join_components(&["turborepo", "auth.json"]),
            legacy_auth_path: Some(vercel_cli.join_component("auth.json")),
        };

        let unauthenticated = TurborepoConfigBuilder::new(&repo)
            .build_with_inputs(HashMap::new(), inputs.clone())
            .unwrap();
        assert!(unauthenticated.token().is_none());
        assert!(unauthenticated.vercel_dpop_login_detected());

        let with_custom_api = TurborepoConfigBuilder::new(&repo)
            .with_api_url(Some("https://cache.example.com".into()))
            .build_with_inputs(HashMap::new(), inputs.clone())
            .unwrap();
        assert!(!with_custom_api.vercel_dpop_login_detected());

        let with_userinfo_vercel_api = TurborepoConfigBuilder::new(&repo)
            .with_api_url(Some("https://token@vercel.com/api".into()))
            .build_with_inputs(HashMap::new(), inputs.clone())
            .unwrap();
        assert!(!with_userinfo_vercel_api.vercel_dpop_login_detected());

        let with_env_token = TurborepoConfigBuilder::new(&repo)
            .build_with_inputs(
                HashMap::from([(OsString::from("TURBO_TOKEN"), OsString::from("env-token"))]),
                inputs.clone(),
            )
            .unwrap();
        assert!(!with_env_token.vercel_dpop_login_detected());

        inputs.global_auth_path.ensure_dir().unwrap();
        inputs
            .global_auth_path
            .create_with_contents(r#"{"token":"turbo-token"}"#)
            .unwrap();
        let with_turbo_auth = TurborepoConfigBuilder::new(&repo)
            .build_with_inputs(HashMap::new(), inputs.clone())
            .unwrap();
        assert_eq!(with_turbo_auth.token(), Some("turbo-token"));
        assert!(!with_turbo_auth.vercel_dpop_login_detected());

        vercel_cli
            .join_component("auth.json")
            .create_with_contents(r#"{"token":"legacy-vercel-token"}"#)
            .unwrap();
        inputs.global_auth_path.create_with_contents("{}").unwrap();
        let logged_out_turbo_auth = TurborepoConfigBuilder::new(&repo)
            .build_with_inputs(HashMap::new(), inputs.clone())
            .unwrap();
        assert!(logged_out_turbo_auth.token().is_none());
        assert!(logged_out_turbo_auth.vercel_dpop_login_detected());

        for broken in ["", "{not-json"] {
            inputs
                .global_auth_path
                .create_with_contents(broken)
                .unwrap();
            let with_broken_turbo_auth = TurborepoConfigBuilder::new(&repo)
                .build_with_inputs(HashMap::new(), inputs.clone())
                .unwrap();
            assert_eq!(with_broken_turbo_auth.token(), Some("legacy-vercel-token"));
            assert!(!with_broken_turbo_auth.vercel_dpop_login_detected());
        }
    }
    #[test]
    fn test_wrapped_diagnostics_are_forwarded() {
        use miette::Diagnostic;

        let package_json_err =
            turborepo_repository::package_json::PackageJson::load_from_str("{", "package.json")
                .unwrap_err();
        let err = crate::Error::PackageJson(package_json_err);

        assert!(matches!(err, crate::Error::PackageJson(_)));
        assert_eq!(
            err.code().map(|code| code.to_string()),
            Some("package_json_parse_error".to_string())
        );
        assert!(
            err.related()
                .is_some_and(|mut related| related.next().is_some())
        );

        let cache_err = "local:rx"
            .parse::<turborepo_cache::CacheConfig>()
            .unwrap_err();
        let err = crate::Error::Cache(cache_err);

        assert!(err.source_code().is_some());
        let labels = err
            .labels()
            .expect("cache diagnostic should have a label")
            .collect::<Vec<_>>();
        assert_eq!(labels.len(), 1);
        assert_eq!(
            &"local:rx"[labels[0].offset()..labels[0].offset() + labels[0].len()],
            "rx"
        );
    }

    fn configured_layer(
        concurrency: Option<&str>,
        cache_max_age: Option<&str>,
        cache_max_size: Option<&str>,
    ) -> ConfigLayer {
        ConfigLayer {
            concurrency: concurrency.map(str::to_owned),
            cache_max_age: cache_max_age.map(str::to_owned),
            cache_max_size: cache_max_size.map(str::to_owned),
            ..Default::default()
        }
    }

    fn configured(
        concurrency: Option<&str>,
        cache_max_age: Option<&str>,
        cache_max_size: Option<&str>,
    ) -> ResolvedConfig {
        configured_layer(concurrency, cache_max_age, cache_max_size).into()
    }

    #[test]
    fn stream_with_timestamps_survives_noninteractive_and_grouped_runs() {
        assert_eq!(
            resolve_ui(Some(UIMode::StreamWithTimestamps), LogOrder::Auto, false),
            UIMode::StreamWithTimestamps,
            "redirected output keeps the requested stream mode"
        );
        assert_eq!(
            resolve_ui(Some(UIMode::StreamWithTimestamps), LogOrder::Grouped, true),
            UIMode::StreamWithTimestamps,
            "grouped log order does not drop timestamps"
        );
        assert_eq!(
            resolve_ui(Some(UIMode::Tui), LogOrder::Auto, false),
            UIMode::Stream,
            "the terminal UI needs a terminal"
        );
        assert_eq!(
            resolve_ui(Some(UIMode::Tui), LogOrder::Grouped, true),
            UIMode::Stream,
            "an explicit log order disables the terminal UI"
        );
        assert_eq!(
            resolve_ui(Some(UIMode::Tui), LogOrder::Auto, true),
            UIMode::Tui
        );
        assert_eq!(
            resolve_ui(Some(UIMode::Stream), LogOrder::Grouped, false),
            UIMode::Stream
        );
        assert_eq!(resolve_ui(None, LogOrder::Auto, true), UIMode::Stream);
    }

    #[test]
    fn setting_value_parsers_accept_valid_values() {
        let defaults = ResolvedConfig::default();
        assert_eq!(defaults.concurrency().unwrap(), crate::DEFAULT_CONCURRENCY);
        assert_eq!(defaults.cache_max_age().unwrap(), None);
        assert_eq!(defaults.cache_max_size().unwrap(), None);

        let fixed = configured(Some("3"), Some("7d"), Some("10GB"));
        assert_eq!(fixed.concurrency().unwrap(), 3);
        assert_eq!(
            fixed.cache_max_age().unwrap(),
            Some(Duration::from_secs(7 * 86_400))
        );
        assert_eq!(
            fixed.cache_max_size().unwrap(),
            Some(10 * 1024 * 1024 * 1024)
        );

        let num_cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let percent = configured(Some("50%"), None, None);
        assert_eq!(
            percent.concurrency().unwrap(),
            (num_cpus as f64 * 50.0 / 100.0).max(1.0) as u32
        );

        let disabled = configured(Some("1"), Some("0"), Some("0"));
        assert_eq!(disabled.cache_max_age().unwrap(), None);
        assert_eq!(disabled.cache_max_size().unwrap(), None);
    }

    #[test]
    fn setting_value_parsers_report_invalid_values() {
        for (value, expected) in [
            (
                "0",
                "Invalid value for `concurrency`. This should be a positive integer greater than \
                 or equal to 1: 0",
            ),
            (
                "sideways",
                "Invalid value for `concurrency`. This should be a positive integer greater than \
                 or equal to 1: sideways",
            ),
            (
                "0%",
                "Invalid percentage value for `concurrency`. This should be a percentage of CPU \
                 cores, between 1% and 100%: 0",
            ),
        ] {
            let config = configured(Some(value), None, None);
            assert_eq!(config.concurrency().unwrap_err().to_string(), expected);
        }
        let error = configured(Some("nope%"), None, None)
            .concurrency()
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Invalid percentage value for `concurrency`. This should be a percentage of CPU \
             cores, between 1% and 100%: nope%"
        );

        let error = configured(None, Some("7x"), None)
            .cache_max_age()
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Invalid cacheMaxAge: invalid duration \"7x\": unknown unit 'x', expected s, m, h, d, \
             or w"
        );

        let error = configured(None, None, Some("10PB"))
            .cache_max_size()
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Invalid cacheMaxSize: invalid size \"10PB\": unknown unit 'PB', expected B, KB, MB, \
             GB, or TB"
        );
    }

    #[test]
    fn invalid_setting_values_are_reported_when_read_not_during_resolution() {
        let tmp = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents(r#"{"concurrency":"0","cacheMaxAge":"7x","cacheMaxSize":"10PB"}"#)
            .unwrap();
        let inputs = crate::ConfigurationFileInputs {
            global_config_path: tmp.path().join("global-config.json").try_into().unwrap(),
            global_auth_path: tmp.path().join("global-auth.json").try_into().unwrap(),
            legacy_auth_path: None,
        };

        let config = TurborepoConfigBuilder::new(&repo_root)
            .build_with_inputs(HashMap::new(), inputs)
            .unwrap();
        assert_eq!(config.configured_concurrency(), Some("0"));
        assert_eq!(
            config.cache_max_age.as_ref().map(|s| s.value().as_str()),
            Some("7x")
        );
        assert_eq!(
            config.cache_max_size.as_ref().map(|s| s.value().as_str()),
            Some("10PB")
        );
        assert!(config.concurrency().is_err());
        assert!(config.cache_max_age().is_err());
        assert!(config.cache_max_size().is_err());
    }

    #[test]
    fn setting_value_parsers_observe_configuration_precedence() {
        let tmp = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents(r#"{"concurrency":"1","cacheMaxAge":"7d","cacheMaxSize":"1GB"}"#)
            .unwrap();
        let inputs = crate::ConfigurationFileInputs {
            global_config_path: tmp.path().join("global-config.json").try_into().unwrap(),
            global_auth_path: tmp.path().join("global-auth.json").try_into().unwrap(),
            legacy_auth_path: None,
        };
        inputs
            .global_config_path
            .create_with_contents(r#"{"concurrency":"2","cacheMaxAge":"24h","cacheMaxSize":"2GB"}"#)
            .unwrap();
        let local_config = repo_root.join_components(&[".turbo", "config.json"]);
        local_config.ensure_dir().unwrap();
        local_config
            .create_with_contents(r#"{"concurrency":"3","cacheMaxAge":"12h","cacheMaxSize":"3GB"}"#)
            .unwrap();

        let from_local = TurborepoConfigBuilder::new(&repo_root)
            .build_with_inputs(HashMap::new(), inputs.clone())
            .unwrap();
        assert_eq!(from_local.concurrency().unwrap(), 3);
        assert_eq!(
            from_local.cache_max_age().unwrap(),
            Some(Duration::from_secs(12 * 3_600))
        );
        assert_eq!(
            from_local.cache_max_size().unwrap(),
            Some(3 * 1024 * 1024 * 1024)
        );

        let env = HashMap::from([
            (OsString::from("TURBO_CONCURRENCY"), OsString::from("4")),
            (OsString::from("TURBO_CACHE_MAX_AGE"), OsString::from("6h")),
            (
                OsString::from("TURBO_CACHE_MAX_SIZE"),
                OsString::from("4GB"),
            ),
        ]);
        let from_env = TurborepoConfigBuilder::new(&repo_root)
            .build_with_inputs(env.clone(), inputs.clone())
            .unwrap();
        assert_eq!(from_env.concurrency().unwrap(), 4);
        assert_eq!(
            from_env.cache_max_age().unwrap(),
            Some(Duration::from_secs(6 * 3_600))
        );
        assert_eq!(
            from_env.cache_max_size().unwrap(),
            Some(4 * 1024 * 1024 * 1024)
        );

        let from_cli = TurborepoConfigBuilder::new(&repo_root)
            .with_override_config(configured_layer(Some("5"), Some("3h"), Some("5GB")))
            .build_with_inputs(env, inputs)
            .unwrap();
        assert_eq!(from_cli.concurrency().unwrap(), 5);
        assert_eq!(
            from_cli.cache_max_age().unwrap(),
            Some(Duration::from_secs(3 * 3_600))
        );
        assert_eq!(
            from_cli.cache_max_size().unwrap(),
            Some(5 * 1024 * 1024 * 1024)
        );
    }

    #[test]
    fn empty_cache_limit_env_settings_inherit_lower_priority_values() {
        let tmp = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents(r#"{"concurrency":"3","cacheMaxAge":"7d","cacheMaxSize":"10GB"}"#)
            .unwrap();
        let env = HashMap::from([
            (OsString::from("TURBO_CONCURRENCY"), OsString::from("")),
            (OsString::from("TURBO_CACHE_MAX_AGE"), OsString::from("")),
            (OsString::from("TURBO_CACHE_MAX_SIZE"), OsString::from("")),
        ]);
        let inputs = crate::ConfigurationFileInputs {
            global_config_path: tmp.path().join("global-config.json").try_into().unwrap(),
            global_auth_path: tmp.path().join("global-auth.json").try_into().unwrap(),
            legacy_auth_path: None,
        };

        let config = TurborepoConfigBuilder::new(&repo_root)
            .build_with_inputs(env, inputs)
            .unwrap();
        assert_eq!(config.concurrency().unwrap(), 3);
        assert_eq!(
            config.cache_max_age().unwrap(),
            Some(Duration::from_secs(7 * 86_400))
        );
        assert_eq!(
            config.cache_max_size().unwrap(),
            Some(10 * 1024 * 1024 * 1024)
        );
    }
    #[test]
    fn resolved_settings_record_the_source_that_supplied_them() {
        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let repo = root.join_component("repo");
        repo.create_dir_all().unwrap();
        let inputs = crate::ConfigurationFileInputs {
            global_config_path: root.join_component("config.json"),
            global_auth_path: root.join_component("auth.json"),
            legacy_auth_path: None,
        };
        repo.join_component("turbo.json")
            .create_with_contents(
                r#"{
                    "remoteCache": { "timeout": 10, "teamSlug": "json-team" },
                    "concurrency": "1",
                    "cacheMaxAge": "7d"
                }"#,
            )
            .unwrap();
        inputs
            .global_config_path
            .create_with_contents(r#"{"timeout":20,"cacheMaxSize":"2GB","teamId":"global-team"}"#)
            .unwrap();
        let local = repo.join_components(&[".turbo", "config.json"]);
        local.ensure_dir().unwrap();
        local
            .create_with_contents(r#"{"timeout":30,"cacheMaxAge":"24h","logOrder":"grouped"}"#)
            .unwrap();
        inputs
            .global_auth_path
            .create_with_contents(r#"{"token":"auth-token"}"#)
            .unwrap();
        let env = HashMap::from([
            (
                OsString::from("TURBO_REMOTE_CACHE_TIMEOUT"),
                OsString::from("40"),
            ),
            (OsString::from("TURBO_CONCURRENCY"), OsString::from("4")),
            (OsString::from("TURBO_LOG_ORDER"), OsString::from("stream")),
        ]);

        let config = TurborepoConfigBuilder::new(&repo)
            .with_override_config(ConfigLayer {
                timeout: Some(50),
                force: Some(false),
                ..Default::default()
            })
            .build_with_inputs(env, inputs)
            .unwrap();

        assert_eq!(config.timeout(), 50);
        assert_eq!(config.timeout_source(), Some(ConfigurationSource::Cli));
        assert!(!config.force());
        assert_eq!(config.force_source(), Some(ConfigurationSource::Cli));
        assert_eq!(config.log_order(), LogOrder::Stream);
        assert_eq!(
            config.log_order_source(),
            Some(ConfigurationSource::Environment)
        );
        assert_eq!(config.concurrency().unwrap(), 4);
        assert_eq!(
            config.concurrency_source(),
            Some(ConfigurationSource::Environment)
        );
        assert_eq!(
            config.cache_max_age().unwrap(),
            Some(Duration::from_secs(24 * 3_600))
        );
        assert_eq!(
            config.cache_max_age_source(),
            Some(ConfigurationSource::LocalConfig)
        );
        assert_eq!(
            config.cache_max_size().unwrap(),
            Some(2 * 1024 * 1024 * 1024)
        );
        assert_eq!(
            config.cache_max_size_source(),
            Some(ConfigurationSource::GlobalConfig)
        );
        assert_eq!(config.team_slug(), Some("json-team"));
        assert_eq!(
            config.team_slug_source(),
            Some(ConfigurationSource::TurboJson)
        );
        assert_eq!(config.team_id(), Some("global-team"));
        assert_eq!(
            config.team_id_source(),
            Some(ConfigurationSource::GlobalConfig)
        );
        assert_eq!(config.token(), Some("auth-token"));
        assert_eq!(config.token_source(), Some(ConfigurationSource::GlobalAuth));
        assert_eq!(config.signature_source(), None);
        assert_eq!(config.log_file_source(), None);
        assert_eq!(config.experimental_observability_source(), None);
    }

    #[test]
    fn override_environment_records_its_source_for_artifact_credentials() {
        let tmp = TempDir::new().unwrap();
        let repo = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let inputs = crate::ConfigurationFileInputs {
            global_config_path: tmp.path().join("global-config.json").try_into().unwrap(),
            global_auth_path: tmp.path().join("global-auth.json").try_into().unwrap(),
            legacy_auth_path: None,
        };
        let env = HashMap::from([
            (
                OsString::from("VERCEL_ARTIFACTS_TOKEN"),
                OsString::from("artifact-token"),
            ),
            (
                OsString::from("VERCEL_ARTIFACTS_OWNER"),
                OsString::from("team_artifact"),
            ),
        ]);

        let config = TurborepoConfigBuilder::new(&repo)
            .build_with_inputs(env, inputs)
            .unwrap();

        assert_eq!(config.token(), Some("artifact-token"));
        assert_eq!(
            config.token_source(),
            Some(ConfigurationSource::OverrideEnvironment)
        );
        assert_eq!(config.team_id(), Some("team_artifact"));
        assert_eq!(
            config.team_id_source(),
            Some(ConfigurationSource::OverrideEnvironment)
        );
    }

    #[test]
    fn invalid_settings_report_the_source_that_supplied_the_value() {
        let build = |turbo_json: &str,
                     local_config: Option<&str>,
                     env: HashMap<OsString, OsString>,
                     overrides: ConfigLayer| {
            let tmp = TempDir::new().unwrap();
            let repo = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
            repo.join_component("turbo.json")
                .create_with_contents(turbo_json)
                .unwrap();
            if let Some(local_config) = local_config {
                let local = repo.join_components(&[".turbo", "config.json"]);
                local.ensure_dir().unwrap();
                local.create_with_contents(local_config).unwrap();
            }
            let inputs = crate::ConfigurationFileInputs {
                global_config_path: tmp.path().join("global-config.json").try_into().unwrap(),
                global_auth_path: tmp.path().join("global-auth.json").try_into().unwrap(),
                legacy_auth_path: None,
            };
            TurborepoConfigBuilder::new(&repo)
                .with_override_config(overrides)
                .build_with_inputs(env, inputs)
                .unwrap()
        };

        let from_env = build(
            "{}",
            None,
            HashMap::from([(OsString::from("TURBO_CONCURRENCY"), OsString::from("0"))]),
            ConfigLayer::default(),
        );
        assert_eq!(
            from_env.concurrency().unwrap_err().to_string(),
            "Invalid value for `concurrency` from `TURBO_CONCURRENCY`. This should be a positive \
             integer greater than or equal to 1: 0"
        );

        let from_turbo_json = build(
            r#"{"cacheMaxAge":"7x"}"#,
            None,
            HashMap::new(),
            ConfigLayer::default(),
        );
        assert_eq!(
            from_turbo_json.cache_max_age().unwrap_err().to_string(),
            "Invalid cacheMaxAge from `turbo.json`: invalid duration \"7x\": unknown unit 'x', \
             expected s, m, h, d, or w"
        );

        let from_local_config = build(
            r#"{"cacheMaxSize":"2GB"}"#,
            Some(r#"{"cacheMaxSize":"10PB"}"#),
            HashMap::new(),
            ConfigLayer::default(),
        );
        assert_eq!(
            from_local_config.cache_max_size().unwrap_err().to_string(),
            "Invalid cacheMaxSize from `.turbo/config.json`: invalid size \"10PB\": unknown unit \
             'PB', expected B, KB, MB, GB, or TB"
        );

        let from_cli = build(
            "{}",
            None,
            HashMap::new(),
            ConfigLayer {
                concurrency: Some("0%".to_owned()),
                ..Default::default()
            },
        );
        assert_eq!(
            from_cli.concurrency().unwrap_err().to_string(),
            "Invalid percentage value for `concurrency` from `--concurrency`. This should be a \
             percentage of CPU cores, between 1% and 100%: 0"
        );
    }
}
