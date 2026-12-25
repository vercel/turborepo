//! Raw turbo.json structures for parsing
//!
//! These structures represent the raw parsed form of turbo.json before
//! any processing or validation has been applied.

use std::{collections::BTreeMap, sync::Arc};

use biome_deserialize_macros::Deserializable;
use schemars::JsonSchema;
use serde::Serialize;
use ts_rs::TS;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, MAX_CONFIG_FILE_BYTES};
use turborepo_repository::package_graph::ROOT_PKG_NAME;
use turborepo_spanned::{Spanned, WithMetadata};
use turborepo_task_id::TaskName;
use turborepo_types::{EnvMode, ExperimentalCIConfig, OutputLogsMode, UIMode};
use turborepo_unescape::UnescapedString;

use crate::{
    boundaries::BoundariesConfig,
    error::Error,
    future_flags::FutureFlags,
    processed::{Inheritable, ProcessedCommand, ProcessedInputs},
    setup::{RawSetupPolicy, SetupPolicy},
    task_fields::{DependsOnEntry, EnvPattern, Glob},
};

/// This is a relative Unix-style path (e.g. `./src/index.ts` or
/// `src/index.ts`).  Absolute paths (e.g. `/tmp/foo`) are not valid.
#[allow(dead_code)]
#[derive(JsonSchema)]
#[schemars(rename = "RelativeUnixPath")]
struct RelativeUnixPathSchema(String);

#[allow(dead_code)]
#[derive(JsonSchema)]
#[schemars(rename = "EnvWildcard")]
struct EnvWildcardSchema(String);

/// An object representing the task dependency graph of your project.
///
/// turbo interprets these conventions to schedule, execute, and cache the
/// outputs of tasks in your project.
///
/// Documentation: https://turborepo.dev/docs/reference/configuration#tasks
#[derive(Serialize, Default, Debug, PartialEq, Clone, JsonSchema)]
#[serde(transparent)]
pub struct Pipeline(pub BTreeMap<TaskName<'static>, Spanned<RawTaskDefinition>>);

/// Custom TS implementation for Pipeline to generate Record<string, Pipeline>
/// where "Pipeline" here refers to RawTaskDefinition (the task config).
/// This is needed because Pipeline is a transparent wrapper around BTreeMap,
/// and we need to produce a TypeScript indexed object type.
impl TS for Pipeline {
    type WithoutGenerics = Self;
    type OptionInnerType = Self;

    fn name() -> String {
        // Don't emit a named type - inline it instead
        String::new()
    }

    fn inline() -> String {
        // Inline as an indexed object type: { [script: string]: Pipeline }
        // Note: "Pipeline" in TS refers to RawTaskDefinition due to the rename
        "{ [script: string]: Pipeline }".to_string()
    }

    fn inline_flattened() -> String {
        Self::inline()
    }

    fn decl() -> String {
        // No separate declaration needed - it's inlined
        String::new()
    }

    fn decl_concrete() -> String {
        String::new()
    }

    fn dependencies() -> Vec<ts_rs::Dependency> {
        // Depends on RawTaskDefinition (exported as "Pipeline")
        vec![]
    }
}

impl Pipeline {
    pub fn insert(&mut self, key: TaskName<'static>, value: Spanned<RawTaskDefinition>) {
        self.0.insert(key, value);
    }
}

impl std::ops::Deref for Pipeline {
    type Target = BTreeMap<TaskName<'static>, Spanned<RawTaskDefinition>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for Pipeline {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl IntoIterator for Pipeline {
    type Item = (TaskName<'static>, Spanned<RawTaskDefinition>);
    type IntoIter =
        <BTreeMap<TaskName<'static>, Spanned<RawTaskDefinition>> as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

/// Trait to check if a task definition has any configuration beyond just the
/// `extends` field. This is used to determine if a task definition with
/// `extends: false` should actually skip inheritance or if it's just an
/// empty marker.
pub trait HasConfigBeyondExtends {
    fn has_config_beyond_extends(&self) -> bool;
}

/// Configuration options that control how turbo interfaces with the remote
/// cache.
///
/// Documentation: https://turborepo.dev/docs/core-concepts/remote-caching
#[derive(Clone, Debug, Default, Serialize, Deserializable, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[schemars(rename = "RemoteCache", rename_all = "camelCase")]
#[ts(export, rename = "RemoteCache")]
pub struct RawRemoteCacheOptions {
    /// Set endpoint for API calls to the remote cache.
    ///
    /// Documentation: https://turborepo.dev/docs/core-concepts/remote-caching#self-hosting
    ///
    /// @defaultValue `"https://vercel.com/api"`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub api_url: Option<Spanned<String>>,

    /// Set endpoint for requesting tokens during `turbo login`.
    ///
    /// Documentation: https://turborepo.dev/docs/core-concepts/remote-caching#self-hosting
    ///
    /// @defaultValue `"https://vercel.com"`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub login_url: Option<Spanned<String>>,

    /// The slug of the Remote Cache team.
    ///
    /// Value will be passed as `slug` in the querystring for all Remote
    /// Cache HTTP calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub team_slug: Option<Spanned<String>>,

    /// The ID of the Remote Cache team.
    ///
    /// Value will be passed as `teamId` in the querystring for all Remote
    /// Cache HTTP calls. Must start with `team_` or it will not be used.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub team_id: Option<Spanned<String>>,

    /// Indicates if signature verification is enabled for requests to the
    /// remote cache.
    ///
    /// When `true`, Turborepo will sign every uploaded artifact using the
    /// value of the environment variable `TURBO_REMOTE_CACHE_SIGNATURE_KEY`.
    /// Turborepo will reject any downloaded artifacts that have an invalid
    /// signature or are missing a signature.
    ///
    /// @defaultValue `false`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub signature: Option<Spanned<bool>>,

    /// When enabled, any HTTP request will be preceded by an OPTIONS request
    /// to determine if the request is supported by the endpoint.
    ///
    /// Documentation: https://developer.mozilla.org/en-US/docs/Web/HTTP/CORS#preflighted_requests
    ///
    /// @defaultValue `false`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub preflight: Option<Spanned<bool>>,

    /// Sets a timeout for remote cache operations.
    ///
    /// Value is given in seconds and only whole values are accepted.
    /// If `0` is passed, then there is no timeout for any cache operations.
    ///
    /// @defaultValue `30`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number | null")]
    pub timeout: Option<Spanned<u64>>,

    /// Indicates if the remote cache is enabled.
    ///
    /// When `false`, Turborepo will disable all remote cache operations,
    /// even if the repo has a valid token. If `true`, remote caching is
    /// enabled, but still requires the user to login and link their repo
    /// to a remote cache.
    ///
    /// Documentation: https://turborepo.dev/docs/core-concepts/remote-caching
    ///
    /// @defaultValue `true`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub enabled: Option<Spanned<bool>>,

    /// Sets a timeout for remote cache uploads.
    ///
    /// Value is given in seconds and only whole values are accepted.
    /// If `0` is passed, then there is no timeout for any remote cache uploads.
    ///
    /// @defaultValue `60`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number | null")]
    pub upload_timeout: Option<Spanned<u64>>,
}

/// OpenTelemetry exporter configuration
#[derive(Serialize, Default, Debug, Clone, Deserializable)]
#[serde(rename_all = "camelCase")]
pub struct RawObservabilityOtel {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<Spanned<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<Spanned<UnescapedString>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<Spanned<UnescapedString>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<Spanned<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval_ms: Option<Spanned<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<RawObservabilityOtelMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_remote_cache_token: Option<Spanned<bool>>,
}

/// Experimental observability configuration
#[derive(Serialize, Default, Debug, Clone, Deserializable)]
#[serde(rename_all = "camelCase")]
pub struct RawExperimentalObservability {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otel: Option<RawObservabilityOtel>,
}

/// OTel metrics configuration
#[derive(Serialize, Default, Debug, Clone, Deserializable)]
#[serde(rename_all = "camelCase")]
pub struct RawObservabilityOtelMetrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_summary: Option<Spanned<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_details: Option<Spanned<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_attributes: Option<RawObservabilityOtelRunAttributes>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_attributes: Option<RawObservabilityOtelTaskAttributes>,
}

/// OTel run attribute configuration for run-level metrics.
#[derive(Serialize, Default, Debug, Clone, Deserializable)]
#[serde(rename_all = "camelCase")]
pub struct RawObservabilityOtelRunAttributes {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Spanned<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scm_revision: Option<Spanned<bool>>,
}

/// OTel task attribute configuration for task detail metrics.
#[derive(Serialize, Default, Debug, Clone, Deserializable)]
#[serde(rename_all = "camelCase")]
pub struct RawObservabilityOtelTaskAttributes {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Spanned<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hashes: Option<Spanned<bool>>,
}

// When adding a new global field, also update:
// 1. The corresponding top-level field on `RawTurboJson`
// 2. `resolve_global_config()` on `RawTurboJson`
// 3. `validate_no_top_level_global_keys()` in this file
// 4. `WithMetadata` impl in `parser.rs`
/// Global configuration that applies to all tasks in the monorepo.
///
/// When `futureFlags.globalConfiguration` is enabled, these fields live
/// under the top-level `"global"` key instead of being scattered across
/// the root of turbo.json.
#[derive(Serialize, Default, Debug, Clone, Deserializable, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[schemars(rename = "GlobalConfig", rename_all = "camelCase")]
#[ts(export, rename = "GlobalConfig")]
#[deserializable(unknown_fields = "deny")]
pub struct RawGlobalConfig {
    /// A list of globs for files that implicitly affect all tasks.
    ///
    /// These files are prepended to every task's `inputs` instead of being
    /// included in the global hash. Tasks can exclude specific files via
    /// negation globs (e.g. `"inputs": ["$TURBO_DEFAULT$",
    /// "!$TURBO_ROOT$/tsconfig.json"]`).
    ///
    /// Replaces `globalDependencies` when `futureFlags.globalConfiguration` is
    /// enabled.
    ///
    /// @defaultValue `[]`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub inputs: Option<Vec<Spanned<UnescapedString>>>,

    /// A list of environment variables for implicit global hash dependencies.
    ///
    /// Unlike `inputs` (which become per-task inputs), these variables are
    /// included in the global hash and affect all task hashes uniformly.
    ///
    /// Replaces `globalEnv` when `futureFlags.globalConfiguration` is enabled.
    ///
    /// @defaultValue `[]`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<Vec<EnvWildcardSchema>>")]
    #[ts(optional)]
    pub env: Option<Vec<Spanned<UnescapedString>>>,

    /// An allowlist of environment variables that should be made available to
    /// all tasks, but should not contribute to the task's cache key.
    ///
    /// Replaces `globalPassThroughEnv` when `futureFlags.globalConfiguration`
    /// is enabled.
    ///
    /// @defaultValue `null`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<Vec<EnvWildcardSchema>>")]
    #[ts(optional)]
    pub pass_through_env: Option<Vec<Spanned<UnescapedString>>>,

    /// Enable use of the UI for `turbo`.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#ui
    ///
    /// @defaultValue `"stream"`
    #[serde(skip_serializing_if = "Option::is_none", rename = "ui")]
    #[ts(optional)]
    pub ui: Option<Spanned<UIMode>>,

    /// Disable package manager declaration checks in root `package.json`.
    ///
    /// @defaultValue `false`
    #[serde(
        skip_serializing_if = "Option::is_none",
        rename = "dangerouslyDisablePackageManagerCheck"
    )]
    #[deserializable(rename = "dangerouslyDisablePackageManagerCheck")]
    #[ts(optional, rename = "dangerouslyDisablePackageManagerCheck")]
    pub allow_no_package_manager: Option<Spanned<bool>>,

    /// Deprecated: The daemon is no longer used for `turbo run`.
    ///
    /// @defaultValue `false`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub daemon: Option<Spanned<bool>>,

    /// Turborepo's Environment Modes allow you to control which environment
    /// variables are available to a task at runtime.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#envmode
    ///
    /// @defaultValue `"strict"`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub env_mode: Option<Spanned<EnvMode>>,

    /// Specify the filesystem cache directory.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#cachedir
    ///
    /// @defaultValue `".turbo/cache"`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<RelativeUnixPathSchema>")]
    #[ts(optional)]
    pub cache_dir: Option<Spanned<UnescapedString>>,

    /// When set to `true`, disables the update notification that appears when
    /// a new version of `turbo` is available.
    ///
    /// @defaultValue `false`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub no_update_notifier: Option<Spanned<bool>>,

    /// Set/limit the maximum concurrency for task execution.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#concurrency
    ///
    /// @defaultValue `"10"`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub concurrency: Option<Spanned<String>>,

    /// Configuration options that control how turbo interfaces with the remote
    /// cache.
    ///
    /// Documentation: https://turborepo.dev/docs/core-concepts/remote-caching
    ///
    /// @defaultValue `{}`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub remote_cache: Option<RawRemoteCacheOptions>,

    /// Maximum age of local cache entries before automatic eviction.
    ///
    /// Accepts a human-readable duration string (e.g. `"7d"`, `"24h"`,
    /// `"2w"`). Set to `"0"` to disable eviction (the default).
    /// Entries older than this value are removed at the start of each run.
    ///
    /// @defaultValue `"0"`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cache_max_age: Option<Spanned<UnescapedString>>,

    /// Maximum total size of the local filesystem cache.
    ///
    /// Accepts a human-readable size string (e.g. `"10GB"`, `"500MB"`).
    /// When exceeded, the oldest entries are evicted until the cache is
    /// under the limit. Set to `"0"` to disable (the default).
    ///
    /// @defaultValue `"0"`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cache_max_size: Option<Spanned<UnescapedString>>,

    /// Experimental observability configuration for OpenTelemetry export.
    /// Excluded from JSON Schema and TypeScript types (`#[ts(skip)]`)
    /// because this is gated behind a separate `experimentalObservability`
    /// future flag.
    #[serde(rename = "experimentalObservability")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[deserializable(rename = "experimentalObservability")]
    #[schemars(skip)]
    #[ts(skip)]
    pub experimental_observability: Option<RawExperimentalObservability>,
}

// Root turbo.json
#[derive(Default, Debug, Clone, Deserializable)]
pub struct RawRootTurboJson {
    pub span: Spanned<()>,

    #[deserializable(rename = "$schema")]
    pub schema: Option<UnescapedString>,
    /// Controls whether turbo maintains a root `AGENTS.md` block for AI agents.
    pub agent_guidance: Option<Spanned<bool>>,
    // Global root filesystem dependencies
    pub global_dependencies: Option<Vec<Spanned<UnescapedString>>>,
    pub global_env: Option<Vec<Spanned<UnescapedString>>>,
    pub global_pass_through_env: Option<Vec<Spanned<UnescapedString>>>,
    // Tasks is a map of task entries which define the task graph
    // and cache behavior on a per task or per package-task basis.
    pub tasks: Option<Pipeline>,
    pub pipeline: Option<Spanned<Pipeline>>,
    // Configuration options when interfacing with the remote cache
    pub remote_cache: Option<RawRemoteCacheOptions>,
    pub ui: Option<Spanned<UIMode>>,
    #[deserializable(rename = "dangerouslyDisablePackageManagerCheck")]
    pub allow_no_package_manager: Option<Spanned<bool>>,
    pub daemon: Option<Spanned<bool>>,
    pub env_mode: Option<Spanned<EnvMode>>,
    pub no_update_notifier: Option<Spanned<bool>>,
    pub cache_dir: Option<Spanned<UnescapedString>>,
    pub cache_max_age: Option<Spanned<UnescapedString>>,
    pub cache_max_size: Option<Spanned<UnescapedString>>,
    pub concurrency: Option<Spanned<String>>,
    pub tags: Option<Spanned<Vec<Spanned<String>>>>,
    pub boundaries: Option<Spanned<BoundariesConfig>>,

    pub future_flags: Option<Spanned<FutureFlags>>,
    #[deserializable(rename = "experimentalObservability")]
    pub experimental_observability: Option<RawExperimentalObservability>,

    pub global: Option<Spanned<RawGlobalConfig>>,
    pub setup: Option<Spanned<RawSetupPolicy>>,

    #[deserializable(rename = "//")]
    pub _comment: Option<String>,
}

// Package turbo.json
/// A `turbo.json` file in a package in the monorepo (not the root)
#[derive(Default, Debug, Clone, Deserializable)]
pub struct RawPackageTurboJson {
    pub span: Spanned<()>,
    #[deserializable(rename = "$schema")]
    pub schema: Option<UnescapedString>,
    pub extends: Option<Spanned<Vec<UnescapedString>>>,
    pub tasks: Option<Pipeline>,
    pub pipeline: Option<Spanned<Pipeline>>,
    pub tags: Option<Spanned<Vec<Spanned<String>>>>,
    pub boundaries: Option<Spanned<BoundariesConfig>>,
    // Parsed only to reject it with a root-only diagnostic.
    pub setup: Option<Spanned<RawSetupPolicy>>,
    #[deserializable(rename = "//")]
    pub _comment: Option<String>,
}

/// Configuration schema for turbo.json.
///
/// An object representing the task dependency graph of your project.
/// turbo interprets these conventions to schedule, execute, and cache
/// the outputs of tasks in your project.
///
/// Documentation: https://turborepo.dev/docs/reference/configuration
#[derive(Serialize, Default, Debug, Clone, Deserializable, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[schemars(rename_all = "camelCase")]
#[ts(export)]
pub struct RawTurboJson {
    // Internal field - excluded from schema
    #[serde(skip)]
    #[schemars(skip)]
    #[ts(skip)]
    pub span: Spanned<()>,

    /// JSON Schema URL for validation.
    ///
    /// @defaultValue `https://turborepo.dev/schema.v2.json`
    #[serde(rename = "$schema", skip_serializing_if = "Option::is_none")]
    #[ts(optional, rename = "$schema")]
    pub schema: Option<UnescapedString>,

    /// Controls whether turbo maintains a root `AGENTS.md` block for AI agents.
    ///
    /// Defaults to `false`. Set to `true` to opt in to future automatic
    /// updates.
    ///
    /// @defaultValue `false`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub agent_guidance: Option<Spanned<bool>>,

    /// This key is only available in Workspace Configs and cannot be used in
    /// your root turbo.json.
    ///
    /// Tells turbo to extend your root `turbo.json` and overrides with the
    /// keys provided in your Workspace Configs. Currently, only the `"//"`
    /// value is allowed.
    ///
    /// @defaultValue `["//"]`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub extends: Option<Spanned<Vec<UnescapedString>>>,

    /// A list of globs to include in the set of implicit global hash
    /// dependencies.
    ///
    /// The contents of these files will be included in the global hashing
    /// algorithm and affect the hashes of all tasks.
    ///
    /// This is useful for busting the cache based on:
    /// - `.env` files (not in Git)
    /// - Any root level file that impacts package tasks that are not
    ///   represented in the traditional dependency graph (e.g. a root
    ///   `tsconfig.json`, `jest.config.ts`, `.eslintrc`, etc.)
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#globaldependencies
    ///
    /// @defaultValue `[]`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub global_dependencies: Option<Vec<Spanned<UnescapedString>>>,

    /// A list of environment variables for implicit global hash dependencies.
    ///
    /// The variables included in this list will affect all task hashes.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#globalenv
    ///
    /// @defaultValue `[]`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<Vec<EnvWildcardSchema>>")]
    #[ts(optional)]
    pub global_env: Option<Vec<Spanned<UnescapedString>>>,

    /// An allowlist of environment variables that should be made available to
    /// all tasks, but should not contribute to the task's cache key, e.g.
    /// `AWS_SECRET_KEY`.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#globalpassthroughenv
    ///
    /// @defaultValue `null`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<Vec<EnvWildcardSchema>>")]
    #[ts(optional)]
    pub global_pass_through_env: Option<Vec<Spanned<UnescapedString>>>,

    /// An object representing the task dependency graph of your project.
    ///
    /// turbo interprets these conventions to schedule, execute, and cache the
    /// outputs of tasks in your project.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#tasks
    ///
    /// @defaultValue `{}`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub tasks: Option<Pipeline>,

    // Deprecated field - excluded from schema
    #[serde(skip_serializing)]
    #[schemars(skip)]
    #[ts(skip)]
    pub pipeline: Option<Spanned<Pipeline>>,

    /// Configuration options that control how turbo interfaces with the remote
    /// cache.
    ///
    /// Documentation: https://turborepo.dev/docs/core-concepts/remote-caching
    ///
    /// @defaultValue `{}`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub remote_cache: Option<RawRemoteCacheOptions>,

    /// Enable use of the UI for `turbo`.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#ui
    ///
    /// @defaultValue `"stream"`
    #[serde(skip_serializing_if = "Option::is_none", rename = "ui")]
    #[ts(optional)]
    pub ui: Option<Spanned<UIMode>>,

    /// Disable package manager declaration checks in root `package.json`.
    ///
    /// This is highly discouraged as it leaves `turbo` dependent on system
    /// configuration to infer the correct package manager. Some turbo features
    /// are disabled if this is set to true.
    ///
    /// @defaultValue `false`
    #[serde(
        skip_serializing_if = "Option::is_none",
        rename = "dangerouslyDisablePackageManagerCheck"
    )]
    #[ts(optional, rename = "dangerouslyDisablePackageManagerCheck")]
    pub allow_no_package_manager: Option<Spanned<bool>>,

    /// Deprecated: The daemon is no longer used for `turbo run` and this
    /// option will be removed in version 3.0.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#daemon
    ///
    /// @defaultValue `false`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub daemon: Option<Spanned<bool>>,

    /// Turborepo's Environment Modes allow you to control which environment
    /// variables are available to a task at runtime:
    ///
    /// - `"strict"`: Filter environment variables to only those that are
    ///   specified in the `env` and `globalEnv` keys in `turbo.json`.
    /// - `"loose"`: Allow all environment variables for the process to be
    ///   available.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#envmode
    ///
    /// @defaultValue `"strict"`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub env_mode: Option<Spanned<EnvMode>>,

    /// Specify the filesystem cache directory.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#cachedir
    ///
    /// @defaultValue `".turbo/cache"`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<RelativeUnixPathSchema>")]
    #[ts(optional)]
    pub cache_dir: Option<Spanned<UnescapedString>>,

    /// Maximum age of local cache entries before automatic eviction.
    ///
    /// Accepts a human-readable duration string (e.g. `"7d"`, `"24h"`,
    /// `"2w"`). Set to `"0"` to disable eviction (the default).
    /// Entries older than this value are removed at the start of each run.
    ///
    /// @defaultValue `"0"`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cache_max_age: Option<Spanned<UnescapedString>>,

    /// Maximum total size of the local filesystem cache.
    ///
    /// Accepts a human-readable size string (e.g. `"10GB"`, `"500MB"`).
    /// When exceeded, the oldest entries are evicted until the cache is
    /// under the limit. Set to `"0"` to disable (the default).
    ///
    /// @defaultValue `"0"`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cache_max_size: Option<Spanned<UnescapedString>>,

    /// When set to `true`, disables the update notification that appears when
    /// a new version of `turbo` is available.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#noupdatenotifier
    ///
    /// @defaultValue `false`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub no_update_notifier: Option<Spanned<bool>>,

    /// Arbitrary string labels for this package. In the root configuration,
    /// these labels apply to the root package.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub tags: Option<Spanned<Vec<Spanned<String>>>>,

    /// Configuration for `turbo boundaries`. Allows users to restrict a
    /// package's dependencies and dependents.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub boundaries: Option<Spanned<BoundariesConfig>>,

    /// Set/limit the maximum concurrency for task execution. Must be an
    /// integer greater than or equal to `1` or a percentage value like `50%`.
    ///
    /// - Use `1` to force serial execution (one task at a time).
    /// - Use `100%` to use all available logical processors.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#concurrency
    ///
    /// @defaultValue `"10"`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub concurrency: Option<Spanned<String>>,

    /// Opt into breaking changes prior to major releases, experimental
    /// features, and beta features.
    ///
    /// @defaultValue `{}`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub future_flags: Option<Spanned<FutureFlags>>,

    /// Experimental observability configuration for OpenTelemetry export.
    #[serde(rename = "experimentalObservability")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(skip)]
    #[ts(skip)]
    pub experimental_observability: Option<RawExperimentalObservability>,

    /// Global configuration block.
    ///
    /// When `futureFlags.globalConfiguration` is enabled, global settings
    /// like `inputs`, `env`, `ui`, etc. are placed here instead of at the
    /// top level.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub global: Option<Spanned<RawGlobalConfig>>,

    /// Repository policy for `turbo setup`. Only allowed in the root
    /// turbo.json and requires `futureFlags.experimentalSetup`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "SetupPolicy")]
    pub setup: Option<Spanned<RawSetupPolicy>>,

    // Internal field - excluded from schema
    #[deserializable(rename = "//")]
    #[serde(skip)]
    #[schemars(skip)]
    #[ts(skip)]
    pub _comment: Option<String>,
}

#[derive(Serialize, Default, Debug, PartialEq, Clone, Deserializable, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[schemars(rename = "StructuredInput", rename_all = "camelCase")]
#[ts(export, rename = "StructuredInput")]
#[deserializable(unknown_fields = "deny")]
pub struct RawStructuredInput {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub mode: Option<Spanned<UnescapedString>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub globs: Option<Vec<Spanned<UnescapedString>>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub with_defaults: Option<Spanned<bool>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub from: Option<Vec<Spanned<UnescapedString>>>,
}

#[derive(Serialize, Debug, PartialEq, Clone, JsonSchema, TS)]
#[serde(untagged)]
#[schemars(rename = "TaskInput")]
#[ts(export, rename = "TaskInput")]
pub enum RawTaskInput {
    String(UnescapedString),
    Structured(RawStructuredInput),
}

/// The command a task runs, replacing the toolchain's own resolution
/// (package.json scripts, Cargo verb tables). Gated behind
/// `futureFlags.experimentalTaskCommand`.
///
/// Three JSON shapes, dispatched in the `Deserializable` impl (parser.rs):
///
/// - an argv array — executed directly, no shell: `["cargo", "nextest",
///   "run"]`. An empty array is an explicit opt-out, like `null`.
/// - `null` — explicitly no command; the task is a no-op for this package. Only
///   meaningful in package-scoped positions.
/// - a per-toolchain map — only meaningful on unscoped root tasks: `{ "rust":
///   [...], "javascript": [...] }`.
#[derive(Debug, PartialEq, Clone)]
pub enum RawCommand {
    /// `null` or `[]`: explicitly no command.
    OptOut,
    /// The argv to execute: program first, arguments after.
    Argv(Vec<Spanned<UnescapedString>>),
    /// Per-toolchain argv defaults, keyed by toolchain id. Entries keep
    /// their source order and key spans for diagnostics; duplicate and
    /// alias-conflicting keys are rejected during processing.
    PerToolchain(Vec<(Spanned<String>, Vec<Spanned<UnescapedString>>)>),
}

impl Serialize for RawCommand {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self {
            RawCommand::OptOut => serializer.serialize_none(),
            RawCommand::Argv(items) => items.serialize(serializer),
            RawCommand::PerToolchain(entries) => {
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (key, argv) in entries {
                    map.serialize_entry(key.as_inner(), argv)?;
                }
                map.end()
            }
        }
    }
}

macro_rules! task_definition {
    (
        $(#[$extends_attr:meta])*
        extends: $extends_raw:ty => $extends_config:ty
        $(,
            $(#[$attr:meta])*
            $field:ident: $raw_ty:ty => $config_ty:ty
        )+ $(,)?
    ) => {
        /// Configuration for a pipeline task.
        ///
        /// The name of a task that can be executed by turbo. If turbo finds a
        /// workspace package with a `package.json` scripts object with a matching
        /// key, it will apply the pipeline task configuration to that npm script
        /// during execution.
        #[derive(Serialize, Default, Debug, PartialEq, Clone, Deserializable, JsonSchema, TS)]
        #[serde(rename_all = "camelCase")]
        #[schemars(rename = "Pipeline", rename_all = "camelCase")]
        #[ts(export, rename = "Pipeline")]
        #[deserializable(unknown_fields = "deny")]
        pub struct RawTaskDefinition {
            $(#[$extends_attr])*
            pub extends: $extends_raw,
            $(
                $(#[$attr])*
                pub $field: $raw_ty,
            )+
        }

        /// A task definition after its keys are parsed, before inheritance is
        /// resolved.
        #[derive(Debug, Clone, PartialEq, Default)]
        pub struct TaskConfig {
            pub extends: $extends_config,
            $(
                pub $field: $config_ty,
            )+
        }

        impl WithMetadata for RawTaskDefinition {
            fn add_text(&mut self, text: Arc<str>) {
                self.extends.add_text(text.clone());
                $( self.$field.add_text(text.clone()); )+
                if let Some(depends_on) = &mut self.depends_on {
                    depends_on.value.add_text(text);
                }
            }

            fn add_path(&mut self, path: Arc<str>) {
                self.extends.add_path(path.clone());
                $( self.$field.add_path(path.clone()); )+
                if let Some(depends_on) = &mut self.depends_on {
                    depends_on.value.add_path(path);
                }
            }
        }

        impl TaskConfig {
            /// Merges `other` into `self`. Fields that recorded `$TURBO_EXTENDS$`
            /// extend the inherited value; every other field replaces it.
            pub fn merge(&mut self, other: TaskConfig) {
                $( $crate::extend::MergeField::merge_field(
                    &mut self.$field,
                    other.$field,
                ); )+
            }
        }

        impl HasConfigBeyondExtends for RawTaskDefinition {
            fn has_config_beyond_extends(&self) -> bool {
                false $( || self.$field.is_some() )+
            }
        }

        impl HasConfigBeyondExtends for TaskConfig {
            fn has_config_beyond_extends(&self) -> bool {
                false $( || self.$field.is_some() )+
            }
        }
    };
}

task_definition! {
    // Internal field - excluded from schema
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(skip)]
    #[ts(skip)]
    extends: Option<Spanned<bool>> => Option<Spanned<bool>>,

    /// A human-readable description of what this task does.
    ///
    /// This field is for documentation purposes only and does not affect
    /// task execution or caching behavior.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    description: Option<Spanned<UnescapedString>> => Option<Spanned<UnescapedString>>,

    /// Arbitrary string labels for this task. Package configurations replace
    /// inherited tags by default; an empty array clears them. Include
    /// `$TURBO_EXTENDS$` to append labels to inherited tags.
    ///
    /// @defaultValue `[]`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    tags: Option<Vec<Spanned<UnescapedString>>> => Option<Inheritable<Vec<String>>>,

    /// Whether or not to cache the outputs of the task.
    ///
    /// Setting cache to false is useful for long-running "watch" or
    /// development mode tasks.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#cache
    ///
    /// @defaultValue `true`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    cache: Option<Spanned<bool>> => Option<Spanned<bool>>,

    /// The list of tasks that this task depends on.
    ///
    /// Prefixing an item in `dependsOn` with a `^` prefix tells turbo that
    /// this task depends on the package's topological dependencies completing
    /// the task first. (e.g. "A package's build tasks should only run once
    /// all of its workspace dependencies have completed their own build
    /// commands.")
    ///
    /// Items in `dependsOn` without a `^` prefix express the relationships
    /// between tasks within the same package (e.g. "A package's test and lint
    /// commands depend on its own build being completed first.")
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#dependson
    ///
    /// @defaultValue `[]`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    depends_on: Option<Spanned<Vec<Spanned<UnescapedString>>>> => Option<Inheritable<Vec<Spanned<DependsOnEntry>>>>,

    /// A list of environment variables that this task depends on.
    ///
    /// Note: If you are migrating from a turbo version 1.5 or below, you may
    /// be used to prefixing your variables with a `$`. You no longer need to
    /// use the `$` prefix. (e.g. `$GITHUB_TOKEN` → `GITHUB_TOKEN`)
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#env
    ///
    /// @defaultValue `[]`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<Vec<EnvWildcardSchema>>")]
    #[ts(optional)]
    env: Option<Vec<Spanned<UnescapedString>>> => Option<Inheritable<Vec<EnvPattern>>>,

    /// The set of glob patterns to consider as inputs to this task.
    ///
    /// Changes to files covered by these globs will cause a cache miss and
    /// the task will be rerun. If a file has been changed that is **not**
    /// included in the set of globs, it will not cause a cache miss.
    /// If omitted or empty, all files in the package are considered as inputs.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#inputs
    ///
    /// @defaultValue `[]`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    inputs: Option<Vec<Spanned<RawTaskInput>>> => Option<Inheritable<ProcessedInputs>>,

    /// An allowlist of environment variables that should be made available
    /// in this task's environment, but should not contribute to the task's
    /// cache key, e.g. `AWS_SECRET_KEY`.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#passthroughenv
    ///
    /// @defaultValue `null`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<Vec<EnvWildcardSchema>>")]
    #[ts(optional)]
    pass_through_env: Option<Vec<Spanned<UnescapedString>>> => Option<Inheritable<Vec<EnvPattern>>>,

    /// Indicates whether the task exits or not.
    ///
    /// Setting `persistent` to `true` tells turbo that this is a long-running
    /// task and will ensure that other tasks cannot depend on it.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#persistent
    ///
    /// @defaultValue `false`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    persistent: Option<Spanned<bool>> => Option<Spanned<bool>>,

    /// Label a persistent task as interruptible to allow it to be restarted
    /// by `turbo watch`.
    ///
    /// `turbo watch` watches for changes to your packages and automatically
    /// restarts tasks that are affected. However, if a task is persistent,
    /// it will not be restarted by default. To enable restarting persistent
    /// tasks, set `interruptible` to `true`.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#interruptible
    ///
    /// @defaultValue `false`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    interruptible: Option<Spanned<bool>> => Option<Spanned<bool>>,

    /// The set of glob patterns indicating a task's cacheable filesystem
    /// outputs.
    ///
    /// Turborepo captures task logs for all tasks. This enables us to cache
    /// tasks whose runs produce no artifacts other than logs (such as linters).
    /// Logs are always treated as a cacheable artifact and never need to be
    /// specified.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#outputs
    ///
    /// @defaultValue `[]`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    outputs: Option<Vec<Spanned<UnescapedString>>> => Option<Inheritable<Vec<Glob>>>,

    /// Output mode for the task.
    ///
    /// "full": Displays all output
    ///
    /// "hash-only": Show only the hashes of the tasks
    ///
    /// "new-only": Only show output from cache misses
    ///
    /// "errors-only": Only show output from task failures
    ///
    /// "none": Hides all task output
    ///
    /// Documentation: https://turborepo.dev/docs/reference/run#--output-logs-option
    ///
    /// @defaultValue `"full"`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    output_logs: Option<Spanned<OutputLogsMode>> => Option<Spanned<OutputLogsMode>>,

    /// Mark a task as interactive allowing it to receive input from stdin.
    ///
    /// Interactive tasks must be marked with `"cache": false` as the input
    /// they receive from stdin can change the outcome of the task.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#interactive
    ///
    /// @defaultValue `false`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    interactive: Option<Spanned<bool>> => Option<Spanned<bool>>,

    // Internal field - excluded from schema
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(skip)]
    #[ts(skip)]
    env_mode: Option<Spanned<EnvMode>> => Option<Spanned<EnvMode>>,

    /// A list of tasks that will run alongside this task.
    ///
    /// Tasks in this list will not be run until completion before this task
    /// starts execution.
    ///
    /// Documentation: https://turborepo.dev/docs/reference/configuration#with
    ///
    /// @defaultValue `[]`
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "with")]
    #[ts(optional)]
    with: Option<Vec<Spanned<UnescapedString>>> => Option<Inheritable<Vec<Spanned<TaskName<'static>>>>>,

    #[serde(rename = "experimentalCI")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[deserializable(rename = "experimentalCI")]
    #[schemars(skip)]
    #[ts(skip)]
    experimental_ci: Option<Spanned<ExperimentalCIConfig>> => Option<Spanned<ExperimentalCIConfig>>,

    /// The command this task runs, replacing the toolchain's own resolution
    /// (package.json scripts, Cargo verb tables). See [`RawCommand`].
    ///
    /// Experimental, gated behind `futureFlags.experimentalTaskCommand`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(skip)]
    #[ts(skip)]
    command: Option<Spanned<RawCommand>> => Option<ProcessedCommand>,
}

impl RawTurboJson {
    fn from_root(root: RawRootTurboJson) -> Result<(Self, SetupPolicy), Error> {
        let future_flags = root
            .future_flags
            .as_ref()
            .map(|ff| *ff.as_inner())
            .unwrap_or_default();
        let setup_policy = SetupPolicy::from_raw(root.setup.as_ref(), &future_flags)?;
        let global_config_enabled = future_flags.global_configuration;

        let raw = if global_config_enabled {
            validate_no_top_level_global_keys(&root)?;

            RawTurboJson {
                span: root.span,
                schema: root.schema,
                agent_guidance: root.agent_guidance,
                tasks: root.tasks,
                pipeline: root.pipeline,
                tags: root.tags,
                boundaries: root.boundaries,
                future_flags: root.future_flags,
                global: root.global,
                setup: root.setup,
                _comment: root._comment,
                extends: None,
                global_dependencies: None,
                global_env: None,
                global_pass_through_env: None,
                remote_cache: None,
                ui: None,
                allow_no_package_manager: None,
                daemon: None,
                env_mode: None,
                cache_dir: None,
                cache_max_age: None,
                cache_max_size: None,
                no_update_notifier: None,
                concurrency: None,
                experimental_observability: None,
            }
        } else {
            if let Some(global) = &root.global {
                let (span, text) = global.span_and_text("turbo.json");
                return Err(Error::GlobalKeyWithoutFlag { span, text });
            }

            RawTurboJson {
                span: root.span,
                schema: root.schema,
                agent_guidance: root.agent_guidance,
                global_dependencies: root.global_dependencies,
                global_env: root.global_env,
                global_pass_through_env: root.global_pass_through_env,
                tasks: root.tasks,
                pipeline: root.pipeline,
                remote_cache: root.remote_cache,
                ui: root.ui,
                allow_no_package_manager: root.allow_no_package_manager,
                daemon: root.daemon,
                env_mode: root.env_mode,
                cache_dir: root.cache_dir,
                cache_max_age: root.cache_max_age,
                cache_max_size: root.cache_max_size,
                no_update_notifier: root.no_update_notifier,
                tags: root.tags,
                boundaries: root.boundaries,
                concurrency: root.concurrency,
                future_flags: root.future_flags,
                experimental_observability: root.experimental_observability,
                setup: root.setup,
                _comment: root._comment,
                extends: None,
                global: None,
            }
        };

        Ok((raw, setup_policy))
    }

    fn clear_flattened_global_fields(&mut self) {
        self.global_dependencies = None;
        self.global_env = None;
        self.global_pass_through_env = None;
        self.ui = None;
        self.allow_no_package_manager = None;
        self.daemon = None;
        self.env_mode = None;
        self.cache_dir = None;
        self.cache_max_age = None;
        self.cache_max_size = None;
        self.no_update_notifier = None;
        self.concurrency = None;
        self.remote_cache = None;
        self.experimental_observability = None;
    }
}

impl TryFrom<RawRootTurboJson> for RawTurboJson {
    type Error = Error;

    fn try_from(root: RawRootTurboJson) -> Result<Self, Error> {
        Self::from_root(root).map(|(raw, _)| raw)
    }
}

/// Returns an error if any top-level global key is set when the
/// `globalConfiguration` future flag is enabled.
fn validate_no_top_level_global_keys(root: &RawRootTurboJson) -> Result<(), Error> {
    // For Spanned<T> fields we can point at the exact location.
    macro_rules! check_spanned {
        ($field:expr, $key:literal, $hint:literal) => {
            if let Some(val) = &$field {
                let (span, text) = val.span_and_text("turbo.json");
                return Err(Error::TopLevelGlobalKeyWithFlag {
                    key: $key,
                    rename_hint: $hint.to_string(),
                    span,
                    text,
                });
            }
        };
    }

    // For non-Spanned fields (Vecs, plain structs) we report without a span.
    macro_rules! check_present {
        ($field:expr, $key:literal, $hint:literal) => {
            if $field.is_some() {
                let (span, text) = root.span.span_and_text("turbo.json");
                return Err(Error::TopLevelGlobalKeyWithFlag {
                    key: $key,
                    rename_hint: $hint.to_string(),
                    span,
                    text,
                });
            }
        };
    }

    check_present!(
        root.global_dependencies,
        "globalDependencies",
        " as \"inputs\""
    );
    check_present!(root.global_env, "globalEnv", " as \"env\"");
    check_present!(
        root.global_pass_through_env,
        "globalPassThroughEnv",
        " as \"passThroughEnv\""
    );
    check_spanned!(root.ui, "ui", "");
    check_spanned!(
        root.allow_no_package_manager,
        "dangerouslyDisablePackageManagerCheck",
        ""
    );
    check_spanned!(root.daemon, "daemon", "");
    check_spanned!(root.env_mode, "envMode", "");
    check_spanned!(root.cache_dir, "cacheDir", "");
    check_spanned!(root.cache_max_age, "cacheMaxAge", "");
    check_spanned!(root.cache_max_size, "cacheMaxSize", "");
    check_spanned!(root.no_update_notifier, "noUpdateNotifier", "");
    check_spanned!(root.concurrency, "concurrency", "");
    check_present!(root.remote_cache, "remoteCache", "");
    check_present!(
        root.experimental_observability,
        "experimentalObservability",
        ""
    );

    Ok(())
}

impl From<RawPackageTurboJson> for RawTurboJson {
    fn from(pkg: RawPackageTurboJson) -> Self {
        RawTurboJson {
            span: pkg.span,
            schema: pkg.schema,
            extends: pkg.extends,
            tasks: pkg.tasks,
            pipeline: pkg.pipeline,
            boundaries: pkg.boundaries,
            tags: pkg.tags,
            setup: pkg.setup,
            _comment: pkg._comment,
            ..Default::default()
        }
    }
}

impl RawTurboJson {
    /// Resolves the `global` config block into the top-level fields.
    ///
    /// After calling this, reading code can use the top-level fields
    /// (e.g. `global_dependencies`, `ui`) regardless of whether the
    /// original turbo.json used the `global` key or top-level keys.
    ///
    /// Idempotent: uses `Option::take()`, so a second call is a no-op.
    ///
    /// Call on **reading** paths only — NOT before serialization, so that
    /// `serde_json::to_string_pretty` preserves the original format.
    pub fn resolve_global_config(&mut self) {
        if let Some(global) = self.global.take() {
            let g = global.into_inner();
            self.global_dependencies = g.inputs;
            self.global_env = g.env;
            self.global_pass_through_env = g.pass_through_env;
            self.ui = g.ui;
            self.allow_no_package_manager = g.allow_no_package_manager;
            self.daemon = g.daemon;
            self.env_mode = g.env_mode;
            self.cache_dir = g.cache_dir;
            self.cache_max_age = g.cache_max_age;
            self.cache_max_size = g.cache_max_size;
            self.no_update_notifier = g.no_update_notifier;
            self.concurrency = g.concurrency;
            self.remote_cache = g.remote_cache;
            self.experimental_observability = g.experimental_observability;
        }
    }
}

impl RawTurboJson {
    pub fn read(
        repo_root: &AbsoluteSystemPath,
        path: &AbsoluteSystemPath,
        is_root: bool,
    ) -> Result<Option<RawTurboJson>, Error> {
        Self::read_with_root_check(repo_root, path, || is_root)
    }

    /// Resolve the schema only after successfully reading the file contents.
    pub(crate) fn read_with_root_check(
        repo_root: &AbsoluteSystemPath,
        path: &AbsoluteSystemPath,
        is_root: impl FnOnce() -> bool,
    ) -> Result<Option<RawTurboJson>, Error> {
        let Some(contents) = path
            .read_existing_to_string_bounded(MAX_CONFIG_FILE_BYTES)
            .map_err(|source| Error::Io {
                operation: "read_with_root_check",
                source,
            })?
        else {
            return Ok(None);
        };

        // Anchoring the path can fail if the path resides outside of the repository
        // Just display absolute path in that case.
        let root_relative_path = repo_root.anchor(path).map_or_else(
            |_| path.as_str().to_owned(),
            |relative| relative.to_string(),
        );

        Ok(Some(if is_root() {
            RootConfig::load(repo_root, path, &contents)?.raw
        } else {
            RawTurboJson::from(RawPackageTurboJson::parse(&contents, &root_relative_path)?)
        }))
    }

    /// Produces a new turbo.json without any tasks that reference non-existent
    /// workspaces
    pub fn prune_tasks<S: AsRef<str>>(&self, workspaces: &[S]) -> Self {
        let mut this = self.clone();
        if let Some(pipeline) = &mut this.tasks {
            pipeline.0.retain(|task_name, _| {
                task_name.in_workspace(ROOT_PKG_NAME)
                    || workspaces
                        .iter()
                        .any(|workspace| task_name.in_workspace(workspace.as_ref()))
            })
        }

        this
    }

    // NOTE: This method depends on turborepo-task-access types
    // (`TaskAccessTraceFile`) and has been commented out for now. It will be
    // re-enabled when the dependency structure is resolved.
    //
    // pub fn from_task_access_trace(trace: &HashMap<String, TaskAccessTraceFile>)
    // -> Option<Self> {     if trace.is_empty() {
    //         return None;
    //     }
    //
    //     let mut pipeline = Pipeline::default();
    //
    //     for (task_name, trace_file) in trace {
    //         let spanned_outputs: Vec<Spanned<UnescapedString>> = trace_file
    //             .outputs
    //             .iter()
    //             .map(|output| Spanned::new(output.clone()))
    //             .collect();
    //         let task_definition = RawTaskDefinition {
    //             outputs: Some(spanned_outputs),
    //             env: Some(
    //                 trace_file
    //                     .accessed
    //                     .env_var_keys
    //                     .iter()
    //                     .map(|unescaped_string|
    // Spanned::new(unescaped_string.clone()))                     .collect(),
    //             ),
    //             ..Default::default()
    //         };
    //
    //         let name = TaskName::from(task_name.as_str());
    //         let root_task = name.into_root_task();
    //         pipeline.insert(root_task, Spanned::new(task_definition.clone()));
    //     }
    //
    //     Some(RawTurboJson {
    //         tasks: Some(pipeline),
    //         ..RawTurboJson::default()
    //     })
    // }
}

/// A root `turbo.json` (or `turbo.jsonc`) that has been read from disk and
/// parsed. The source path is retained so later stages (for example the task
/// loader) can reuse the parsed value without reading the file again.
#[derive(Debug, Clone)]
pub struct RootConfig {
    /// Absolute path of the root configuration file as read from disk.
    pub path: AbsoluteSystemPathBuf,
    /// The parsed root configuration with any `global` block flattened into
    /// top-level fields for reading paths.
    pub raw: RawTurboJson,
    setup_policy: Box<SetupPolicy>,
    unflattened_global: Option<Box<Spanned<RawGlobalConfig>>>,
}

impl RootConfig {
    /// Reads and parses the root configuration from `path` on disk, returning
    /// `Ok(None)` when the file does not exist.
    pub fn read(
        repo_root: &AbsoluteSystemPath,
        path: &AbsoluteSystemPath,
    ) -> Result<Option<RootConfig>, Error> {
        let Some(contents) = path
            .read_existing_to_string_bounded(MAX_CONFIG_FILE_BYTES)
            .map_err(|source| Error::Io {
                operation: "read",
                source,
            })?
        else {
            return Ok(None);
        };
        Self::load(repo_root, path, &contents).map(Some)
    }

    /// Parses the root configuration from `contents` as read from `path`,
    /// retaining the source path. The caller reads the file so read failures
    /// map to the caller's error type.
    pub fn load(
        repo_root: &AbsoluteSystemPath,
        path: &AbsoluteSystemPath,
        contents: &str,
    ) -> Result<RootConfig, Error> {
        // Anchoring the path can fail if the path resides outside of the
        // repository; display the absolute path in that case.
        let root_relative_path = repo_root.anchor(path).map_or_else(
            |_| path.as_str().to_owned(),
            |relative| relative.to_string(),
        );

        let (mut raw, setup_policy) =
            RawTurboJson::from_root(RawRootTurboJson::parse(contents, &root_relative_path)?)?;
        let unflattened_global = raw.global.clone();
        // Flatten the `global` key into the top-level fields once at load time,
        // so settings derivation reads the flattened fields directly. This is a
        // reading path; a later call is a no-op.
        raw.resolve_global_config();

        Ok(RootConfig {
            path: path.to_owned(),
            raw,
            setup_policy: Box::new(setup_policy),
            unflattened_global: unflattened_global.map(Box::new),
        })
    }

    /// Returns the future flags declared in this root configuration, or
    /// defaults when none were set.
    pub fn future_flags(&self) -> FutureFlags {
        self.raw
            .future_flags
            .as_ref()
            .map(|flags| *flags.as_inner())
            .unwrap_or_default()
    }

    /// Returns the validated `setup` policy declared in this root
    /// configuration.
    pub fn setup_policy(&self) -> &SetupPolicy {
        &self.setup_policy
    }

    /// Produces a serializable `RawTurboJson` without tasks referencing
    /// workspaces outside `workspaces`, preserving the `global` block format
    /// when `futureFlags.globalConfiguration` is enabled.
    pub fn prune_tasks<S: AsRef<str>>(&self, workspaces: &[S]) -> RawTurboJson {
        let mut pruned = self.raw.prune_tasks(workspaces);
        if let Some(global) = &self.unflattened_global {
            pruned.global = Some((**global).clone());
            pruned.clear_flattened_global_fields();
        }
        pruned
    }
}

#[cfg(test)]
mod test {
    use tempfile::TempDir;
    use turbopath::AbsoluteSystemPath;

    use super::{RawTurboJson, RootConfig};

    // A checkout can commit `turbo.json` as a link to a host stream. Reading it
    // is refused instead of read until memory runs out, and a command that found
    // no configuration before the fix now reports the file it cannot read.
    #[cfg(unix)]
    #[test]
    fn read_refuses_a_config_linked_to_a_device() -> Result<(), Box<dyn std::error::Error>> {
        if !std::path::Path::new("/dev/zero").exists() {
            return Ok(());
        }
        let dir = TempDir::with_prefix("turbo_raw_json")?;
        let root = AbsoluteSystemPath::from_std_path(dir.path())?;
        let path = root.join_component("turbo.json");
        std::os::unix::fs::symlink("/dev/zero", path.as_std_path())?;

        let error = RawTurboJson::read(root, &path, true).expect_err("a stream is refused");
        assert!(
            error.to_string().contains("is not a regular file"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn read_reports_a_missing_config_as_absent() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_raw_json")?;
        let root = AbsoluteSystemPath::from_std_path(dir.path())?;

        assert!(RawTurboJson::read(root, &root.join_component("turbo.json"), true)?.is_none());
        Ok(())
    }

    #[test]
    fn root_config_load_parses_and_retains_path() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_root_config")?;
        let root = AbsoluteSystemPath::from_std_path(dir.path())?;
        let path = root.join_component("turbo.json");

        let config = RootConfig::load(root, &path, r#"{"daemon": false}"#)?;
        assert_eq!(config.path, path);
        assert_eq!(
            config.raw.daemon.map(|daemon| *daemon.as_inner()),
            Some(false)
        );
        Ok(())
    }

    #[test]
    fn root_config_validates_setup_policy_and_preserves_toolchain_precedence()
    -> Result<(), Box<dyn std::error::Error>> {
        use turborepo_repository::toolchain::ToolchainId;

        use crate::setup::{DependencyPolicy, ToolPolicy};

        let dir = TempDir::with_prefix("turbo_root_config_setup")?;
        let root = AbsoluteSystemPath::from_std_path(dir.path())?;
        let path = root.join_component("turbo.json");

        let valid = RootConfig::load(
            root,
            &path,
            r#"{
                "futureFlags": {
                    "experimentalSetup": true,
                    "experimentalCargoWorkspaces": true
                },
                "setup": {
                    "tools": "managed",
                    "dependencies": "locked",
                    "rust": { "dependencies": "skip" }
                }
            }"#,
        )?;
        let js = valid.setup_policy().toolchain(&ToolchainId::JAVASCRIPT);
        assert_eq!(js.tools, Some(ToolPolicy::Managed));
        assert_eq!(js.dependencies, Some(DependencyPolicy::Locked));
        let rust = valid.setup_policy().toolchain(&ToolchainId::RUST);
        assert_eq!(rust.tools, Some(ToolPolicy::Managed));
        assert_eq!(rust.dependencies, Some(DependencyPolicy::Skip));

        let invalid = RootConfig::load(root, &path, r#"{"setup": {"tools": "managed"}}"#);
        assert!(matches!(
            invalid,
            Err(crate::Error::SetupRequiresFlag { .. })
        ));
        Ok(())
    }

    #[test]
    fn root_config_prune_tasks_preserves_global_block_format()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_root_config_prune")?;
        let root = AbsoluteSystemPath::from_std_path(dir.path())?;
        let path = root.join_component("turbo.json");

        let config = RootConfig::load(
            root,
            &path,
            r#"{
                "futureFlags": { "globalConfiguration": true },
                "global": {
                    "inputs": ["global.txt"],
                    "noUpdateNotifier": true
                },
                "tasks": {
                    "web#build": {},
                    "api#build": {}
                }
            }"#,
        )?;
        assert_eq!(
            config
                .raw
                .no_update_notifier
                .as_ref()
                .map(|flag| *flag.as_inner()),
            Some(true)
        );

        let pruned = config.prune_tasks(&["web"]);
        let serialized = serde_json::to_string_pretty(&pruned)?;
        let value: serde_json::Value = serde_json::from_str(&serialized)?;
        assert_eq!(value["global"]["inputs"][0], "global.txt");
        assert_eq!(value["global"]["noUpdateNotifier"], true);
        assert!(value.get("globalDependencies").is_none());
        assert!(value.get("noUpdateNotifier").is_none());
        assert!(value["tasks"].get("web#build").is_some());
        assert!(value["tasks"].get("api#build").is_none());

        let reloaded = RootConfig::load(root, &path, &serialized)?;
        assert_eq!(
            reloaded
                .raw
                .no_update_notifier
                .as_ref()
                .map(|flag| *flag.as_inner()),
            Some(true)
        );
        Ok(())
    }
}
