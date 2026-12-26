//! Shared types for Turborepo
//!
//! This crate contains types that are used across multiple crates in the
//! turborepo ecosystem. It serves as a foundation layer to avoid circular
//! dependencies between higher-level crates.
//!
//! # Traits for Cross-Crate Abstraction
//!
//! This crate defines traits that allow higher-level crates to depend on
//! abstractions rather than concrete implementations:
//!
//! - [`EngineInfo`]: Provides access to task definitions and dependencies
//! - [`HashTrackerInfo`]: Provides access to task hash information

pub mod output_plan;
pub mod task_input_matching;

use std::{fmt, str::FromStr, sync::Arc};

use biome_deserialize_macros::Deserializable;
use globwalk::{GlobError, ValidatedGlob};
pub use output_plan::{OutputPlan, OutputRequest, StructuredOutput};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ts_rs::TS;
use turbopath::{
    AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf, RelativeUnixPath,
    RelativeUnixPathBuf,
};
use turborepo_secret::Credential;
use turborepo_spanned::Spanned;
use turborepo_task_id::{TaskId, TaskName};

/// Configuration file names.
pub const CONFIG_FILE: &str = "turbo.json";
pub const CONFIG_FILE_JSONC: &str = "turbo.jsonc";
/// All supported configuration file names, in JSON then JSONC order.
pub const CONFIG_FILES: [&str; 2] = [CONFIG_FILE, CONFIG_FILE_JSONC];

#[test]
fn config_files_preserve_names_and_order() {
    assert_eq!(CONFIG_FILES, ["turbo.json", "turbo.jsonc"]);
}

/// Turborepo's Environment Modes allow you to control which environment
/// variables are available to a task at runtime.
///
/// - `strict`: Filter environment variables to only those that are specified in
///   the `env` and `globalEnv` keys in `turbo.json`.
/// - `loose`: Allow all environment variables for the process to be available.
///
/// Documentation: https://turborepo.dev/docs/reference/configuration#envmode
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Serialize,
    Deserialize,
    Eq,
    Deserializable,
    JsonSchema,
    TS,
)]
#[serde(rename_all = "lowercase")]
#[schemars(rename_all = "lowercase")]
#[ts(export)]
pub enum EnvMode {
    /// Allow all environment variables for the process to be available.
    Loose,
    /// Filter environment variables to only those that are specified in the
    /// `env` and `globalEnv` keys in `turbo.json`.
    #[default]
    Strict,
}

impl fmt::Display for EnvMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            EnvMode::Loose => "loose",
            EnvMode::Strict => "strict",
        })
    }
}

impl FromStr for EnvMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "loose" => Ok(Self::Loose),
            "strict" => Ok(Self::Strict),
            _ => Err("expected one of: loose, strict".into()),
        }
    }
}

/// Signals that task execution should stop.
///
/// This is used to communicate back to the engine whether dependent tasks
/// should continue or stop after a task completes or fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopExecution {
    /// Stop all tasks (used for hard failures)
    AllTasks,
    /// Stop only dependent tasks (used for soft failures with
    /// continue-on-error)
    DependentTasks,
}

/// Output mode for the task.
///
/// - `full`: Displays all output
/// - `hash-only`: Show only the hashes of the tasks
/// - `new-only`: Only show output from cache misses
/// - `errors-only`: Only show output from task failures
/// - `none`: Hides all task output
///
/// Documentation: https://turborepo.dev/docs/reference/run#--output-logs-option
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Deserializable, Serialize, JsonSchema, TS)]
#[schemars(rename = "OutputLogs")]
#[ts(export, rename = "OutputLogs")]
pub enum OutputLogsMode {
    /// Displays all output.
    #[serde(rename = "full")]
    #[default]
    Full,
    /// Hides all task output.
    #[serde(rename = "none")]
    None,
    /// Show only the hashes of the tasks.
    #[serde(rename = "hash-only")]
    HashOnly,
    /// Only show output from cache misses.
    #[serde(rename = "new-only")]
    NewOnly,
    /// Only show output from task failures.
    #[serde(rename = "errors-only")]
    ErrorsOnly,
}

impl fmt::Display for OutputLogsMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            OutputLogsMode::Full => "full",
            OutputLogsMode::None => "none",
            OutputLogsMode::HashOnly => "hash-only",
            OutputLogsMode::NewOnly => "new-only",
            OutputLogsMode::ErrorsOnly => "errors-only",
        })
    }
}

impl FromStr for OutputLogsMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "full" => Ok(Self::Full),
            "none" => Ok(Self::None),
            "hash-only" => Ok(Self::HashOnly),
            "new-only" => Ok(Self::NewOnly),
            "errors-only" => Ok(Self::ErrorsOnly),
            _ => Err(format!("invalid output logs mode: {value}")),
        }
    }
}

/// Dry run output mode.
///
/// Controls the format of dry run output:
/// - `Text`: Human-readable text output
/// - `Json`: Machine-readable JSON output
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize)]
pub enum DryRunMode {
    Text,
    Json,
}

impl fmt::Display for DryRunMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DryRunMode::Text => "text",
            DryRunMode::Json => "json",
        })
    }
}

impl FromStr for DryRunMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            _ => Err(format!("invalid dry-run mode: {value}")),
        }
    }
}

/// Enable use of the UI for `turbo`.
///
/// Documentation: https://turborepo.dev/docs/reference/configuration#ui
#[derive(
    Serialize,
    Deserialize,
    Debug,
    Default,
    Copy,
    Clone,
    Deserializable,
    PartialEq,
    Eq,
    JsonSchema,
    TS,
)]
#[serde(rename_all = "camelCase")]
#[schemars(rename = "UI", rename_all = "camelCase")]
#[ts(export, rename = "UI")]
pub enum UIMode {
    /// Use the terminal user interface.
    #[default]
    Tui,
    /// Use the standard output stream.
    Stream,
    /// Use the standard output stream with timestamps.
    /// Note: This feature is experimental and may change or be removed at any
    /// time.
    #[serde(rename = "stream-with-experimental-timestamps")]
    #[schemars(rename = "stream-with-experimental-timestamps")]
    StreamWithTimestamps,
}

impl fmt::Display for UIMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UIMode::Tui => write!(f, "tui"),
            UIMode::Stream => write!(f, "stream"),
            UIMode::StreamWithTimestamps => write!(f, "stream-with-experimental-timestamps"),
        }
    }
}

impl FromStr for UIMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "tui" => Ok(Self::Tui),
            "stream" => Ok(Self::Stream),
            "stream-with-experimental-timestamps" => Ok(Self::StreamWithTimestamps),
            _ => Err(format!("invalid UI mode: {value}")),
        }
    }
}

impl UIMode {
    pub fn use_tui(&self) -> bool {
        matches!(self, Self::Tui)
    }

    /// Whether this mode prefixes rendered output lines with timestamps.
    pub fn should_include_timestamps(&self) -> bool {
        matches!(self, Self::StreamWithTimestamps)
    }
}

/// Log ordering mode for task output.
///
/// Controls the order in which task logs are displayed:
/// - `Auto`: System decides based on context
/// - `Stream`: Logs are streamed as they arrive
/// - `Grouped`: Logs are grouped by task
#[derive(Copy, Clone, Debug, Default, PartialEq, Serialize, Deserialize, Eq)]
pub enum LogOrder {
    #[serde(rename = "auto")]
    #[default]
    Auto,
    #[serde(rename = "stream")]
    Stream,
    #[serde(rename = "grouped")]
    Grouped,
}

impl fmt::Display for LogOrder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            LogOrder::Auto => "auto",
            LogOrder::Stream => "stream",
            LogOrder::Grouped => "grouped",
        })
    }
}

impl FromStr for LogOrder {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "stream" => Ok(Self::Stream),
            "grouped" => Ok(Self::Grouped),
            _ => Err(format!("invalid log order: {value}")),
        }
    }
}

impl LogOrder {
    pub fn compatible_with_tui(&self) -> bool {
        // If the user requested a specific order to the logs, then this isn't
        // compatible with the TUI and means we cannot use it.
        matches!(self, Self::Auto)
    }
}

/// Continue mode for task execution.
///
/// Controls how task execution continues after failures:
/// - `Never`: Stop on first failure
/// - `DependenciesSuccessful`: Continue if dependencies succeeded
/// - `Always`: Always continue regardless of failures
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ContinueMode {
    #[default]
    Never,
    DependenciesSuccessful,
    Always,
}

impl fmt::Display for ContinueMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ContinueMode::Never => "never",
            ContinueMode::DependenciesSuccessful => "dependencies-successful",
            ContinueMode::Always => "always",
        })
    }
}

impl FromStr for ContinueMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "never" => Ok(Self::Never),
            "dependencies-successful" => Ok(Self::DependenciesSuccessful),
            "always" => Ok(Self::Always),
            _ => Err(format!("invalid continue mode: {value}")),
        }
    }
}

/// Log prefix mode for task output.
///
/// Controls how task output lines are prefixed:
/// - `Auto`: System decides based on context
/// - `None`: No prefix
/// - `Task`: Prefix with task name
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub enum LogPrefix {
    #[serde(rename = "auto")]
    #[default]
    Auto,
    #[serde(rename = "none")]
    None,
    #[serde(rename = "task")]
    Task,
}

impl fmt::Display for LogPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            LogPrefix::Auto => "auto",
            LogPrefix::None => "none",
            LogPrefix::Task => "task",
        })
    }
}

impl FromStr for LogPrefix {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "auto" => Ok(Self::Auto),
            "none" => Ok(Self::None),
            "task" => Ok(Self::Task),
            _ => Err(format!("invalid log prefix: {value}")),
        }
    }
}

/// Resolved log ordering mode for task output.
///
/// This is the resolved version of [`LogOrder`] after the `Auto` variant
/// has been resolved to a concrete value based on the execution context.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub enum ResolvedLogOrder {
    Stream,
    Grouped,
}

/// Resolved log prefix mode for task output.
///
/// This is the resolved version of [`LogPrefix`] after the `Auto` variant
/// has been resolved to a concrete value based on the execution context.
#[derive(Debug, Clone, Copy, Serialize)]
pub enum ResolvedLogPrefix {
    Task,
    None,
}

impl From<LogPrefix> for ResolvedLogPrefix {
    fn from(value: LogPrefix) -> Self {
        match value {
            // We default to task-prefixed logs
            LogPrefix::Auto | LogPrefix::Task => ResolvedLogPrefix::Task,
            LogPrefix::None => ResolvedLogPrefix::None,
        }
    }
}

/// Options for graph output.
///
/// Controls where the task graph is written:
/// - `Stdout`: Print to standard output
/// - `File`: Write to the specified file path
#[derive(Clone, Debug, Serialize)]
pub enum GraphOpts {
    Stdout,
    File(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ConfigurationSource {
    Cli,
    Environment,
    OverrideEnvironment,
    LocalConfig,
    GlobalAuth,
    GlobalConfig,
    TurboJson,
}

/// API client configuration options.
///
/// Contains all settings needed to connect to the Turborepo remote cache API,
/// including authentication, timeouts, and server URLs.
#[derive(Debug, Clone, Serialize)]
pub struct APIClientOpts {
    /// Base URL for the Turborepo API
    pub api_url: String,
    /// Source that provided the API URL, if explicitly configured.
    pub api_url_source: Option<ConfigurationSource>,
    /// Request timeout in seconds
    pub timeout: u64,
    /// Upload-specific timeout in seconds
    pub upload_timeout: u64,
    /// Authentication token (if authenticated).
    /// Keeps the secret and its runtime destination restriction together.
    /// Skipped during serialization.
    #[serde(skip)]
    pub token: Option<Credential>,
    /// Team ID for the remote cache
    pub team_id: Option<String>,
    /// Team slug for the remote cache
    pub team_slug: Option<String>,
    /// Login URL for authentication flow
    pub login_url: String,
    /// Source that provided the login URL, if explicitly configured.
    pub login_url_source: Option<ConfigurationSource>,
    /// Whether to use preflight requests
    pub preflight: bool,
    /// Port for SSO login callback (non-Vercel flows only)
    pub sso_login_callback_port: Option<u16>,
    /// Whether no Turborepo/legacy token was found and Vercel CLI has a
    /// device-bound DPoP login.
    #[serde(skip)]
    pub vercel_dpop_login_detected: bool,
}

/// Repository options.
///
/// Contains settings that control how Turborepo interacts with the repository,
/// including configuration file paths and package manager requirements.
#[derive(Debug, Clone, Serialize)]
pub struct RepoOpts {
    /// Path to the root turbo.json configuration file
    pub root_turbo_json_path: AbsoluteSystemPathBuf,
    /// Allow running without a package manager
    pub allow_no_package_manager: bool,
    /// Allow running without a turbo.json file
    pub allow_no_turbo_json: bool,
}

/// TUI (Terminal User Interface) options.
///
/// Contains settings for the terminal UI display.
#[derive(Clone, Debug, Serialize)]
pub struct TuiOpts {
    /// Number of lines to keep in the scrollback buffer
    pub scrollback_length: u64,
}

/// Options for configuring the run cache behavior.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct RunCacheOpts {
    /// Override for task output logs mode
    pub task_output_logs_override: Option<OutputLogsMode>,
    /// When using `outputLogs: "errors-only"`, show task hashes when tasks
    /// complete successfully. Controlled by the `errorsOnlyShowHash` future
    /// flag.
    pub errors_only_show_hash: bool,
}

/// Options for scope resolution.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ScopeOpts {
    /// Root for package inference (from cwd)
    pub pkg_inference_root: Option<AnchoredSystemPathBuf>,
    /// Global dependencies that affect all packages
    pub global_deps: Vec<String>,
    /// Filter patterns from --filter flag
    pub filter_patterns: Vec<String>,
    /// Git range for affected detection (from_ref, to_ref)
    pub affected_range: Option<(Option<String>, Option<String>)>,
}

impl ScopeOpts {
    /// Returns the raw `--filter` patterns as provided on the CLI.
    ///
    /// Strings may include `!` prefixes for exclusion and other filter
    /// microsyntax (e.g., `{dir}`, `[gitref]`, `...`). Use
    /// `TargetSelector::from_str` for structured parsing.
    pub fn get_filters(&self) -> &[String] {
        &self.filter_patterns
    }
}

/// How packages were resolved by the scope filter.
///
/// Returned alongside the filtered package set from `resolve_packages`
/// so the caller can decide whether to inject root tasks without
/// re-parsing raw filter strings.
///
/// See `RunBuilder::calculate_filtered_packages` in `turborepo-run` for
/// how these variants control root task injection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterMode {
    /// No filter was specified — all workspace packages selected.
    AllPackages,
    /// Only exclude filters were used (e.g. `--filter=!docs`).
    /// Semantically equivalent to "all packages minus the excluded ones".
    ///
    /// `root_excluded` is true when any exclude selector targets the root
    /// package (e.g. `--filter=!//` or `--filter=!{.}`).
    ExcludeOnly { root_excluded: bool },
    /// Include filters were present (possibly with excludes too),
    /// or package inference / --affected was active.
    ExplicitSelection,
}

/// Projection of run options that only includes information necessary to
/// compute pass through args for tasks.
///
/// This struct provides a lightweight view into the run configuration
/// specifically for determining which arguments should be passed through
/// to individual tasks.
#[derive(Debug)]
pub struct TaskArgs<'a> {
    pass_through_args: &'a [String],
    tasks: &'a [String],
}

impl<'a> TaskArgs<'a> {
    /// Creates a new TaskArgs instance.
    pub fn new(pass_through_args: &'a [String], tasks: &'a [String]) -> Self {
        TaskArgs {
            pass_through_args,
            tasks,
        }
    }

    /// Returns the pass-through arguments for a specific task if applicable.
    ///
    /// Arguments are returned if:
    /// 1. There are pass-through arguments configured
    /// 2. The task is one of the explicitly requested tasks
    ///
    /// # Arguments
    /// * `task_id` - The task ID to get arguments for
    ///
    /// # Returns
    /// `Some(&[String])` if arguments should be passed through, `None`
    /// otherwise
    pub fn args_for_task(&self, task_id: &TaskId) -> Option<&'a [String]> {
        if !self.pass_through_args.is_empty()
            && self
                .tasks
                .iter()
                .any(|task| TaskName::from(task.as_str()).task() == task_id.task())
        {
            Some(self.pass_through_args)
        } else {
            None
        }
    }
}

/// TaskOutputs represents the patterns for including and excluding files from
/// outputs.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct TaskOutputs {
    pub inclusions: Vec<String>,
    pub exclusions: Vec<String>,
}

/// File selections that feed a task hash. Output exclusions apply only to
/// tracked outputs, independently of authored and derived input selections.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EffectiveTaskInputs<'a> {
    pub declared: &'a TaskInputs,
    pub tracked_outputs: &'a TaskOutputs,
}

/// Changed paths and the subset originating from tracked files. Keeping the
/// provenance separate prevents generated outputs from becoming task inputs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskInputChanges {
    pub files: std::collections::HashSet<AnchoredSystemPathBuf>,
    pub tracked: std::collections::HashSet<AnchoredSystemPathBuf>,
}

impl TaskInputChanges {
    pub fn from_tracked(files: std::collections::HashSet<AnchoredSystemPathBuf>) -> Self {
        Self {
            tracked: files.clone(),
            files,
        }
    }
}

/// TaskInputs represents the input file patterns for a task.
///
/// Contains glob patterns for files that the task depends on, and a flag
/// indicating whether to include default inputs ($TURBO_DEFAULT$).
///
/// # Affected detection semantics
///
/// When both `globs` is empty and `default` is false (which is what
/// `Default::default()` produces, representing either `inputs: []` or a
/// missing `inputs` key), affected detection treats all files in the
/// package as inputs. This matches turbo's existing hashing behavior
/// where an omitted `inputs` key means "hash everything."
#[derive(Debug, PartialEq, Clone, Eq, Hash)]
pub struct TaskInputs {
    /// Configured and global eager input patterns.
    pub globs: Vec<String>,
    /// Automatic toolchain eager input patterns.
    pub derived_globs: Vec<String>,
    /// Set when $TURBO_DEFAULT$ is in inputs
    pub default: bool,
    /// Glob patterns for files that should be hashed after task dependencies
    /// complete.
    pub jit_globs: Vec<String>,
    /// Set when structured JIT inputs include default package files.
    pub jit_default: bool,
    pub dependency_outputs: Option<DependencyOutputsInput>,
    /// Whether eager file hashing should run. This is false for JIT-only
    /// inputs.
    pub eager: bool,
}

#[derive(Debug, PartialEq, Clone, Eq, Hash)]
pub struct DependencyOutputsInput {
    pub from: Option<Vec<String>>,
    pub globs: Vec<String>,
}

impl Default for TaskInputs {
    fn default() -> Self {
        Self {
            globs: Vec::new(),
            derived_globs: Vec::new(),
            default: false,
            jit_globs: Vec::new(),
            jit_default: false,
            dependency_outputs: None,
            eager: true,
        }
    }
}

impl TaskInputs {
    pub fn all_globs(&self) -> impl Iterator<Item = &str> {
        self.globs
            .iter()
            .chain(&self.derived_globs)
            .map(String::as_str)
    }

    /// Authored inputs can override automatic exclusions, but never authored
    /// exclusions.
    pub fn explicit_override_globs(&self) -> Option<&[String]> {
        (self.derived_globs.iter().any(|glob| glob.starts_with('!'))
            && self.globs.iter().any(|glob| !glob.starts_with('!')))
        .then_some(self.globs.as_slice())
    }

    /// Creates a new TaskInputs with the given globs and default set to false
    pub fn new(globs: Vec<String>) -> Self {
        Self {
            globs,
            derived_globs: Vec::new(),
            default: false,
            jit_globs: Vec::new(),
            jit_default: false,
            dependency_outputs: None,
            eager: true,
        }
    }

    /// Sets the default flag and returns self for method chaining
    pub fn with_default(mut self, default: bool) -> Self {
        self.default = default;
        self
    }

    pub fn has_jit_inputs(&self) -> bool {
        self.jit_default || !self.jit_globs.is_empty()
    }

    pub fn has_dependency_outputs(&self) -> bool {
        self.dependency_outputs.is_some()
    }

    pub fn has_deferred_inputs(&self) -> bool {
        self.has_jit_inputs() || self.has_dependency_outputs()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_mode_display() {
        assert_eq!(format!("{}", EnvMode::Loose), "loose");
        assert_eq!(format!("{}", EnvMode::Strict), "strict");
    }

    #[test]
    fn output_logs_mode_display() {
        assert_eq!(format!("{}", OutputLogsMode::Full), "full");
        assert_eq!(format!("{}", OutputLogsMode::None), "none");
        assert_eq!(format!("{}", OutputLogsMode::HashOnly), "hash-only");
        assert_eq!(format!("{}", OutputLogsMode::NewOnly), "new-only");
        assert_eq!(format!("{}", OutputLogsMode::ErrorsOnly), "errors-only");
    }

    #[test]
    fn output_logs_mode_default() {
        assert_eq!(OutputLogsMode::default(), OutputLogsMode::Full);
    }

    #[test]
    fn env_mode_default() {
        assert_eq!(EnvMode::default(), EnvMode::Strict);
    }

    #[test]
    fn enums_parse_known_values_and_reject_unknown() {
        assert_eq!("never".parse(), Ok(ContinueMode::Never));
        assert_eq!(
            "dependencies-successful".parse(),
            Ok(ContinueMode::DependenciesSuccessful)
        );
        assert_eq!("always".parse(), Ok(ContinueMode::Always));
        assert_eq!(
            "sometimes".parse::<ContinueMode>(),
            Err("invalid continue mode: sometimes".into())
        );

        assert_eq!("loose".parse(), Ok(EnvMode::Loose));
        assert_eq!("strict".parse(), Ok(EnvMode::Strict));
        assert_eq!(
            "unknown".parse::<EnvMode>(),
            Err("expected one of: loose, strict".into())
        );

        assert_eq!("auto".parse(), Ok(LogOrder::Auto));
        assert_eq!("stream".parse(), Ok(LogOrder::Stream));
        assert_eq!("grouped".parse(), Ok(LogOrder::Grouped));
        assert_eq!("StReAm".parse(), Ok(LogOrder::Stream));
        assert_eq!("GROUPED".parse(), Ok(LogOrder::Grouped));
        assert_eq!(
            "sideways".parse::<LogOrder>(),
            Err("invalid log order: sideways".into())
        );

        assert_eq!("auto".parse(), Ok(LogPrefix::Auto));
        assert_eq!("none".parse(), Ok(LogPrefix::None));
        assert_eq!("task".parse(), Ok(LogPrefix::Task));
        assert_eq!(
            "blah".parse::<LogPrefix>(),
            Err("invalid log prefix: blah".into())
        );

        assert_eq!("full".parse(), Ok(OutputLogsMode::Full));
        assert_eq!("none".parse(), Ok(OutputLogsMode::None));
        assert_eq!("hash-only".parse(), Ok(OutputLogsMode::HashOnly));
        assert_eq!("new-only".parse(), Ok(OutputLogsMode::NewOnly));
        assert_eq!("errors-only".parse(), Ok(OutputLogsMode::ErrorsOnly));
        assert_eq!(
            "everything".parse::<OutputLogsMode>(),
            Err("invalid output logs mode: everything".into())
        );

        assert_eq!("tui".parse(), Ok(UIMode::Tui));
        assert_eq!("stream".parse(), Ok(UIMode::Stream));
        assert_eq!(
            "stream-with-experimental-timestamps".parse(),
            Ok(UIMode::StreamWithTimestamps)
        );
        assert!(!UIMode::Tui.should_include_timestamps());
        assert!(!UIMode::Stream.should_include_timestamps());
        assert!(UIMode::StreamWithTimestamps.should_include_timestamps());
        assert_eq!(
            "fancy".parse::<UIMode>(),
            Err("invalid UI mode: fancy".into())
        );

        assert_eq!("text".parse(), Ok(DryRunMode::Text));
        assert_eq!("json".parse(), Ok(DryRunMode::Json));
        assert_eq!(
            "yaml".parse::<DryRunMode>(),
            Err("invalid dry-run mode: yaml".into())
        );
    }

    #[test]
    fn task_outputs_default() {
        let outputs = TaskOutputs::default();
        assert!(outputs.inclusions.is_empty());
        assert!(outputs.exclusions.is_empty());
    }

    #[test]
    fn explicit_override_requires_authored_inclusions_and_derived_exclusions() {
        let mut inputs = TaskInputs::default();
        assert!(inputs.explicit_override_globs().is_none());
        inputs.derived_globs = vec!["../lib/**".into(), "!../lib/node_modules/**".into()];
        assert!(inputs.explicit_override_globs().is_none());
        inputs.globs.push("!excluded/**".into());
        assert!(inputs.explicit_override_globs().is_none());
        inputs.globs.push("../lib/node_modules/data.json".into());
        assert_eq!(
            inputs.explicit_override_globs(),
            Some(inputs.globs.as_slice())
        );
        inputs.derived_globs.pop();
        assert!(inputs.explicit_override_globs().is_none());
    }

    #[test]
    fn task_inputs_default() {
        let inputs = TaskInputs::default();
        assert!(inputs.globs.is_empty());
        assert!(!inputs.default);
    }

    #[test]
    fn task_inputs_new() {
        let inputs = TaskInputs::new(vec!["src/**".to_string()]);
        assert_eq!(inputs.globs, vec!["src/**".to_string()]);
        assert!(!inputs.default);
    }

    #[test]
    fn task_inputs_with_default() {
        let inputs = TaskInputs::new(vec!["src/**".to_string()]).with_default(true);
        assert_eq!(inputs.globs, vec!["src/**".to_string()]);
        assert!(inputs.default);
    }

    #[test]
    fn test_task_log_filename() {
        assert_eq!(task_log_filename("build"), "turbo-build.log");
        assert_eq!(
            task_log_filename("build:prod"),
            "turbo-build$colon$prod.log"
        );
        assert_eq!(
            task_log_filename("build:prod:extra"),
            "turbo-build$colon$prod$colon$extra.log"
        );
    }

    #[test]
    fn test_sharable_workspace_relative_log_file() {
        let path = sharable_workspace_relative_log_file("build", None);
        assert_eq!(path.as_str(), ".turbo/turbo-build.log");

        let path = sharable_workspace_relative_log_file("build:prod", None);
        assert_eq!(path.as_str(), ".turbo/turbo-build$colon$prod.log");
    }

    #[test]
    fn scoped_task_logs_are_bounded_portable_and_identity_specific() {
        let long_name = "long/".repeat(1000);
        let names = [
            "@scope/pkg",
            "example.com/module",
            "//",
            "CON",
            "con",
            "..",
            "a/b",
            "a\\b",
            "a-b",
            "root",
            "unnamed",
            "a:*?<>|[]{}",
            "trailing. ",
            "unicodé/包",
            long_name.as_str(),
        ];
        let mut paths = std::collections::HashSet::new();
        for name in names {
            for task in [
                "build",
                "build:prod",
                "build$colon$prod",
                "../CON",
                long_name.as_str(),
            ] {
                let unix = sharable_workspace_relative_log_file(task, Some(name));
                assert_eq!(unix, sharable_workspace_relative_log_file(task, Some(name)));
                let (directory, file) = unix.as_str().rsplit_once('/').unwrap();
                assert_eq!(directory, ".turbo");
                assert!(is_scoped_task_log_filename(file));
                assert!(
                    file.len()
                        <= SCOPED_LOG_PREFIX.len()
                            + SCOPED_LOG_LABEL_MAX_LEN * 2
                            + 2
                            + SCOPED_LOG_DIGEST_LEN
                            + 4
                );
                let digest = file
                    .strip_suffix(".log")
                    .unwrap()
                    .rsplit_once('-')
                    .unwrap()
                    .1;
                assert_eq!(digest.len(), SCOPED_LOG_DIGEST_LEN);
                assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
                assert!(paths.insert(unix.as_str().to_lowercase()), "{name}#{task}");
            }
        }
        // Delimiter-like names must not alias a different identity tuple.
        assert_ne!(
            sharable_workspace_relative_log_file("bc", Some("a")),
            sharable_workspace_relative_log_file("c", Some("ab")),
        );
        let task = TaskDefinition::default();
        assert_ne!(
            task.hashable_outputs("build", None),
            task.hashable_outputs("build", Some("app"))
        );
        assert_ne!(
            task.hashable_outputs("build", Some("app")),
            task.hashable_outputs("build", Some("other"))
        );
    }

    #[test]
    fn scoped_task_log_names_are_readable_and_disambiguated() {
        assert_eq!(
            sharable_workspace_relative_log_file("build", Some("@repo/js")).as_str(),
            ".turbo/turbo-build-repo-js-444eee26cd60b933.log",
        );
        assert!(
            sharable_workspace_relative_log_file("build:prod", Some("example.com/module"))
                .as_str()
                .starts_with(".turbo/turbo-build-prod-example-com-module-")
        );
        assert!(
            sharable_workspace_relative_log_file("build", Some("//"))
                .as_str()
                .starts_with(".turbo/turbo-build-root-")
        );
        let long_prefix = "a".repeat(80);
        for (left, right) in [
            ("a/b".to_string(), "a-b".to_string()),
            (format!("{long_prefix}/one"), format!("{long_prefix}/two")),
        ] {
            assert_eq!(scoped_log_label(&left), scoped_log_label(&right));
            assert_ne!(
                sharable_workspace_relative_log_file("build", Some(&left)),
                sharable_workspace_relative_log_file("build", Some(&right)),
            );
        }
        for ordinary in [
            "notes.log",
            "turbo-build.log",
            "turbo-build-app-not-a-digest.log",
            "turbo-build/app-444eee26cd60b933.log",
            "turbo--444eee26cd60b933.log",
        ] {
            assert!(!is_scoped_task_log_filename(ordinary), "{ordinary}");
        }
    }

    #[test]
    fn test_hashable_outputs_includes_log_file() {
        let task_def = TaskDefinition {
            outputs: TaskOutputs {
                inclusions: vec!["dist/**".to_string()],
                exclusions: vec!["dist/temp".to_string()],
            },
            ..Default::default()
        };

        let result = task_def.hashable_outputs("build", None);

        // Log file should be included and outputs should be sorted
        assert!(
            result
                .inclusions
                .contains(&".turbo/turbo-build.log".to_string())
        );
        assert!(result.inclusions.contains(&"dist/**".to_string()));
        assert_eq!(result.exclusions, vec!["dist/temp".to_string()]);
    }

    #[test]
    fn test_hashable_outputs_sorts_outputs() {
        let task_def = TaskDefinition {
            outputs: TaskOutputs {
                inclusions: vec!["z-output".to_string(), "a-output".to_string()],
                exclusions: vec!["z-exclude".to_string(), "a-exclude".to_string()],
            },
            ..Default::default()
        };

        let result = task_def.hashable_outputs("build", None);

        // Should be sorted
        assert_eq!(
            result.inclusions,
            vec![
                ".turbo/turbo-build.log".to_string(),
                "a-output".to_string(),
                "z-output".to_string(),
            ]
        );
        assert_eq!(
            result.exclusions,
            vec!["a-exclude".to_string(), "z-exclude".to_string(),]
        );
    }

    #[test]
    fn test_hashable_outputs_escapes_colons() {
        let task_def = TaskDefinition::default();
        let result = task_def.hashable_outputs("build:prod", None);

        assert!(
            result
                .inclusions
                .contains(&".turbo/turbo-build$colon$prod.log".to_string())
        );
    }

    #[test]
    fn test_task_outputs_ext_is_empty() {
        let outputs = TaskOutputs {
            inclusions: vec![],
            exclusions: vec![],
        };
        assert!(outputs.is_empty());

        let outputs = TaskOutputs {
            inclusions: vec!["dist/**".to_string()],
            exclusions: vec![],
        };
        assert!(!outputs.is_empty());

        let outputs = TaskOutputs {
            inclusions: vec![],
            exclusions: vec!["node_modules".to_string()],
        };
        assert!(!outputs.is_empty());
    }

    #[test]
    fn centralized_task_log_spec_is_bounded_portable_and_identity_specific() {
        let long_name = "long/".repeat(1000);
        let pkg_dir = AnchoredSystemPath::new("apps/web").unwrap();
        let names = [
            "@scope/pkg",
            "example.com/module",
            "my-crate",
            "my_python_pkg",
            "//",
            "CON",
            "con",
            "PRN",
            "AUX",
            "NUL",
            "COM1",
            "LPT1",
            "..",
            "a/b",
            "a\\b",
            "a-b",
            "root",
            "unnamed",
            "a:*?<>|[]{}",
            "trailing. ",
            "unicodé/包",
            long_name.as_str(),
        ];
        let mut disk_paths = std::collections::HashSet::new();
        for name in names {
            for task in [
                "build",
                "build:prod",
                "build$colon$prod",
                "../CON",
                long_name.as_str(),
            ] {
                let spec = TaskLogSpec::new(name, pkg_dir, task, Some(name));
                assert_eq!(spec, TaskLogSpec::new(name, pkg_dir, task, Some(name)));
                let unix = spec.disk_unix_path().as_str();
                let (directory, file) = unix.rsplit_once('/').unwrap();
                assert_eq!(directory, ".turbo/task-logs");
                assert!(is_centralized_task_log_filename(file), "{file}");
                assert!(file.starts_with(SCOPED_LOG_PREFIX));
                assert!(
                    file.len()
                        <= SCOPED_LOG_PREFIX.len()
                            + SCOPED_LOG_LABEL_MAX_LEN * 2
                            + 2
                            + SCOPED_LOG_DIGEST_LEN
                            + 4
                );
                let digest = file
                    .strip_suffix(".log")
                    .unwrap()
                    .rsplit_once('-')
                    .unwrap()
                    .1;
                assert_eq!(digest.len(), SCOPED_LOG_DIGEST_LEN);
                assert!(
                    digest
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                );
                assert!(disk_paths.insert(unix.to_lowercase()), "{name}#{task}");
                assert_eq!(spec.disk_path().to_unix(), spec.disk_unix_path().to_owned());
                assert_eq!(
                    spec.archive_path().to_unix(),
                    spec.archive_unix_path().to_owned()
                );
            }
        }

        assert_ne!(
            TaskLogSpec::new("a", pkg_dir, "bc", None).disk_unix_path(),
            TaskLogSpec::new("ab", pkg_dir, "c", None).disk_unix_path(),
        );

        let root_spec = TaskLogSpec::new("//", AnchoredSystemPath::empty(), "build:prod", None);
        assert!(
            root_spec
                .disk_unix_path()
                .as_str()
                .starts_with(".turbo/task-logs/turbo-root-build-prod-")
        );
        assert_eq!(
            root_spec.archive_unix_path().as_str(),
            ".turbo/turbo-build$colon$prod.log"
        );

        let unshared = TaskLogSpec::new("@scope/web", pkg_dir, "build", None);
        assert!(
            unshared
                .disk_unix_path()
                .as_str()
                .starts_with(".turbo/task-logs/turbo-scope-web-build-")
        );
        assert_eq!(
            unshared.archive_unix_path().as_str(),
            "apps/web/.turbo/turbo-build.log"
        );

        let shared = TaskLogSpec::new("@repo/js", pkg_dir, "build", Some("@repo/js"));
        assert_eq!(
            shared.archive_unix_path().as_str(),
            "apps/web/.turbo/turbo-build-repo-js-444eee26cd60b933.log"
        );

        for ordinary in [
            "notes.log",
            "turbo-build.log",
            "turbo-pkg-build-not-a-digest.log",
            "turbo-pkg/build-444eee26cd60b933.log",
            "turbo--444eee26cd60b933.log",
        ] {
            assert!(!is_centralized_task_log_filename(ordinary), "{ordinary}");
        }

        assert_eq!(
            centralized_task_log_dir().to_unix().as_str(),
            ".turbo/task-logs"
        );
    }

    #[test]
    fn test_repo_relative_user_outputs() {
        let task_def = TaskDefinition {
            outputs: TaskOutputs {
                inclusions: vec!["z-dist/**".to_string(), "a-dist/**".to_string()],
                exclusions: vec!["z-dist/tmp".to_string(), "a-dist/tmp".to_string()],
            },
            ..Default::default()
        };

        let root_outputs = task_def.repo_relative_user_outputs(AnchoredSystemPath::empty());
        assert_eq!(
            root_outputs,
            TaskOutputs {
                inclusions: vec!["a-dist/**".to_string(), "z-dist/**".to_string()],
                exclusions: vec!["a-dist/tmp".to_string(), "z-dist/tmp".to_string()],
            }
        );

        let sep = std::path::MAIN_SEPARATOR;
        let ws_str = format!("apps{sep}web");
        let ws = AnchoredSystemPath::new(&ws_str).unwrap();
        let pkg_outputs = task_def.repo_relative_user_outputs(ws);
        assert_eq!(
            pkg_outputs,
            TaskOutputs {
                inclusions: vec![
                    format!("apps{sep}web{sep}a-dist/**"),
                    format!("apps{sep}web{sep}z-dist/**"),
                ],
                exclusions: vec![
                    format!("apps{sep}web{sep}a-dist/tmp"),
                    format!("apps{sep}web{sep}z-dist/tmp"),
                ],
            }
        );
    }

    #[test]
    fn test_task_outputs_ext_validated_globs() {
        let outputs = TaskOutputs {
            inclusions: vec!["dist/**".to_string(), "build/**/*.js".to_string()],
            exclusions: vec!["dist/temp".to_string()],
        };

        let inclusions = outputs.validated_inclusions().unwrap();
        assert_eq!(inclusions.len(), 2);

        let exclusions = outputs.validated_exclusions().unwrap();
        assert_eq!(exclusions.len(), 1);
    }
}

/// Configuration for the experimental `experimentalCI` task key.
///
/// The key accepts either a boolean toggle or an object with arbitrary
/// options. Turborepo does not interpret the contents; the value is parsed
/// and carried through task resolution so that external tooling can read
/// the fully resolved configuration (e.g. via `turbo query`).
#[derive(Debug, PartialEq, Clone, Serialize)]
#[serde(untagged)]
pub enum ExperimentalCIConfig {
    Enabled(bool),
    Options(serde_json::Map<String, serde_json::Value>),
}

// `serde_json::Value` is not `Eq` because JSON numbers may be floats, but
// values parsed from JSON text are never NaN, so equality is reflexive in
// practice.
impl Eq for ExperimentalCIConfig {}

impl biome_deserialize::Deserializable for ExperimentalCIConfig {
    fn deserialize(
        value: &impl biome_deserialize::DeserializableValue,
        name: &str,
        diagnostics: &mut Vec<biome_deserialize::DeserializationDiagnostic>,
    ) -> Option<Self> {
        value.deserialize(ExperimentalCIConfigVisitor, name, diagnostics)
    }
}

struct ExperimentalCIConfigVisitor;

impl biome_deserialize::DeserializationVisitor for ExperimentalCIConfigVisitor {
    type Output = ExperimentalCIConfig;

    const EXPECTED_TYPE: biome_deserialize::VisitableType =
        biome_deserialize::VisitableType::BOOL.union(biome_deserialize::VisitableType::MAP);

    fn visit_bool(
        self,
        value: bool,
        _range: biome_deserialize::TextRange,
        _name: &str,
        _diagnostics: &mut Vec<biome_deserialize::DeserializationDiagnostic>,
    ) -> Option<Self::Output> {
        Some(ExperimentalCIConfig::Enabled(value))
    }

    fn visit_map(
        self,
        members: impl Iterator<
            Item = Option<(
                impl biome_deserialize::DeserializableValue,
                impl biome_deserialize::DeserializableValue,
            )>,
        >,
        _range: biome_deserialize::TextRange,
        _name: &str,
        diagnostics: &mut Vec<biome_deserialize::DeserializationDiagnostic>,
    ) -> Option<Self::Output> {
        let entries = members
            .filter_map(|entry| {
                let (key, value) = entry?;
                let key = <String as biome_deserialize::Deserializable>::deserialize(
                    &key,
                    "",
                    diagnostics,
                )?;
                let value = <serde_json::Value as biome_deserialize::Deserializable>::deserialize(
                    &value,
                    "",
                    diagnostics,
                )?;
                Some((key, value))
            })
            .collect();

        Some(ExperimentalCIConfig::Options(entries))
    }
}

/// Library test targets for a Cargo shard. `--lib` alone skips doctests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CargoLibraryTests {
    pub doctests: bool,
}

/// Constructed from a RawTaskDefinition, this represents the fully resolved
/// configuration for a task.
#[derive(Debug, PartialEq, Clone, Eq)]
pub struct TaskDefinition {
    /// Arbitrary task labels, preserving configured order and duplicates.
    pub tags: Vec<String>,
    pub outputs: TaskOutputs,
    pub cache: bool,

    // This field is custom-marshalled from `env` and `depends_on`
    pub env: Vec<String>,

    pub pass_through_env: Option<Vec<String>>,

    // TopologicalDependencies are tasks from package dependencies.
    // E.g. "build" is a topological dependency in:
    // dependsOn: ['^build'].
    // This field is custom-marshalled from rawTask.DependsOn
    pub topological_dependencies: Vec<Spanned<TaskName<'static>>>,

    // TaskDependencies are anything that is not a topological dependency
    // E.g. both something and //whatever are TaskDependencies in:
    // dependsOn: ['something', '//whatever']
    // This field is custom-marshalled from rawTask.DependsOn
    pub task_dependencies: Vec<Spanned<TaskName<'static>>>,

    // Inputs indicate the list of files this Task depends on. If any of those files change
    // we can conclude that any cached outputs or logs for this Task should be invalidated.
    pub inputs: TaskInputs,

    // OutputMode determines how we should log the output.
    pub output_logs: OutputLogsMode,

    // Persistent indicates whether the Task is expected to exit or not
    // Tasks marked Persistent do not exit (e.g. watch mode or dev servers)
    pub persistent: bool,

    // Indicates whether a persistent task can be interrupted in the middle of execution
    // by watch mode
    pub interruptible: bool,

    // Interactive marks that a task can have its stdin written to.
    // Tasks that take stdin input cannot be cached as their outputs may depend on the
    // input.
    pub interactive: bool,

    // Override for global env mode setting
    pub env_mode: Option<EnvMode>,

    // Tasks that will get added to the graph if this one is
    // It contains no guarantees regarding ordering, just that this will also get run.
    // It will also not affect the task's hash aside from the definition getting folded into the
    // hash.
    pub with: Option<Vec<Spanned<TaskName<'static>>>>,

    // Experimental CI configuration. Not interpreted by turborepo; carried
    // through resolution so tooling can read it (e.g. via `turbo query`).
    pub experimental_ci: Option<ExperimentalCIConfig>,

    // The task's resolved `command` override, when one applies to this
    // package. `None` means the toolchain resolves the command as usual;
    // per-toolchain map defaults have already been fanned out to their
    // packages by the engine builder.
    pub command: Option<TaskCommandOverride>,

    // Arguments the run adds to the command the toolchain resolves, after the
    // command's own arguments and before the pass-through arguments: what
    // narrows `cargo test --workspace` to the crates whose tests a change can
    // affect. Never from turbo.json, and never with an argv `command`. Part
    // of the task's hash.
    pub added_args: Vec<String>,

    /// Dry-run information for Cargo shards. Missing packages require all
    /// targets. Only selectors in `added_args` change this task's execution.
    pub cargo_test_binaries: std::collections::BTreeMap<String, Vec<String>>,
    pub cargo_test_libraries: std::collections::BTreeMap<String, CargoLibraryTests>,
}

/// A task's resolved `command` override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskCommandOverride {
    /// Explicitly no command: the task is a no-op for this package.
    OptOut,
    /// Replaces the process argv the toolchain would have constructed: program
    /// first, arguments after, executed directly with no shell. The toolchain
    /// still owns the working directory and serial grouping, but its derived
    /// inputs, outputs, and hash environment do not apply; turbo.json is
    /// authoritative for the arbitrary command's task-level hash wiring.
    Argv(Vec<String>),
}

impl Default for TaskDefinition {
    fn default() -> Self {
        Self {
            tags: Default::default(),
            cache: true,
            outputs: Default::default(),
            env: Default::default(),
            pass_through_env: Default::default(),
            topological_dependencies: Default::default(),
            task_dependencies: Default::default(),
            inputs: Default::default(),
            output_logs: Default::default(),
            persistent: Default::default(),
            interruptible: Default::default(),
            interactive: Default::default(),
            env_mode: Default::default(),
            with: Default::default(),
            experimental_ci: Default::default(),
            command: Default::default(),
            added_args: Default::default(),
            cargo_test_binaries: Default::default(),
            cargo_test_libraries: Default::default(),
        }
    }
}

/// Directory where turbo stores task logs
pub const LOG_DIR: &str = ".turbo";

/// Subdirectory under [`LOG_DIR`] at the repository root where centralized task
/// logs live.
pub const TASK_LOG_SUBDIR: &str = "task-logs";

/// Filename prefix for identity-isolated logs in shared package directories.
pub const SCOPED_LOG_PREFIX: &str = "turbo-";
const SCOPED_LOG_LABEL_MAX_LEN: usize = 32;
const SCOPED_LOG_DIGEST_LEN: usize = 16;

pub fn centralized_task_log_dir() -> AnchoredSystemPathBuf {
    let dir = match RelativeUnixPathBuf::new(LOG_DIR) {
        Ok(dir) => dir.join_component(TASK_LOG_SUBDIR),
        Err(_) => unreachable!("LOG_DIR is a valid relative unix path"),
    };
    dir.to_anchored_system_path_buf()
}

/// A readable, bounded ASCII label. The digest, not this lossy label,
/// identifies the original package and task names.
fn scoped_log_label(name: &str) -> String {
    let mut label = String::with_capacity(SCOPED_LOG_LABEL_MAX_LEN);
    for byte in name.bytes() {
        if label.len() == SCOPED_LOG_LABEL_MAX_LEN {
            break;
        }
        if byte.is_ascii_alphanumeric() || byte == b'_' {
            label.push(char::from(byte.to_ascii_lowercase()));
        } else if !label.is_empty() && !label.ends_with('-') {
            label.push('-');
        }
    }
    if label.ends_with('-') {
        label.pop();
    }
    if label.is_empty() {
        label.push_str("unnamed");
    }
    label
}

/// Recognize the managed scoped-log filename shape. Keep this alongside the
/// generator so cache filtering and output-watcher registration cannot drift.
pub fn is_scoped_task_log_filename(filename: &str) -> bool {
    let Some(stem) = filename
        .strip_prefix(SCOPED_LOG_PREFIX)
        .and_then(|name| name.strip_suffix(".log"))
    else {
        return false;
    };
    let Some((labels, digest)) = stem.rsplit_once('-') else {
        return false;
    };
    labels.len() <= SCOPED_LOG_LABEL_MAX_LEN * 2 + 1
        && !labels.starts_with('-')
        && !labels.ends_with('-')
        && labels.contains('-')
        && labels
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        && digest.len() == SCOPED_LOG_DIGEST_LEN
        && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn is_centralized_task_log_filename(filename: &str) -> bool {
    is_scoped_task_log_filename(filename)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskLogSpec {
    disk_path: AnchoredSystemPathBuf,
    disk_unix_path: RelativeUnixPathBuf,
    archive_path: AnchoredSystemPathBuf,
    archive_unix_path: RelativeUnixPathBuf,
}

impl TaskLogSpec {
    pub fn new(
        package_name: &str,
        package_dir: &AnchoredSystemPath,
        task_name: &str,
        log_namespace: Option<&str>,
    ) -> Self {
        let hash = Sha256::new()
            .chain_update(b"turborepo-centralized-task-log-v1\0")
            .chain_update((package_name.len() as u64).to_le_bytes())
            .chain_update(package_name.as_bytes())
            .chain_update((task_name.len() as u64).to_le_bytes())
            .chain_update(task_name.as_bytes())
            .finalize();
        let digest = format!("{hash:x}");
        let pkg_label = scoped_log_label(if package_name == "//" {
            "root"
        } else {
            package_name
        });
        let task_label = scoped_log_label(task_name);
        let filename = format!(
            "{SCOPED_LOG_PREFIX}{pkg_label}-{task_label}-{}.log",
            &digest[..SCOPED_LOG_DIGEST_LEN],
        );
        let disk_unix_path = match RelativeUnixPathBuf::new(LOG_DIR) {
            Ok(dir) => dir
                .join_component(TASK_LOG_SUBDIR)
                .join_component(&filename),
            Err(_) => unreachable!("LOG_DIR is a valid relative unix path"),
        };
        let disk_path = disk_unix_path.to_anchored_system_path_buf();

        let ws_log = sharable_workspace_relative_log_file(task_name, log_namespace);
        let archive_unix_path = if package_dir.as_str().is_empty() {
            ws_log
        } else {
            let pkg_unix = package_dir.to_unix();
            let trimmed = pkg_unix.as_str().trim_end_matches('/');
            match RelativeUnixPathBuf::new(format!("{trimmed}/{}", ws_log.as_str())) {
                Ok(path) => path,
                Err(_) => unreachable!("anchored package dir joined with ws_log is relative"),
            }
        };
        let archive_path = archive_unix_path.to_anchored_system_path_buf();

        Self {
            disk_path,
            disk_unix_path,
            archive_path,
            archive_unix_path,
        }
    }

    pub fn disk_path(&self) -> &AnchoredSystemPath {
        &self.disk_path
    }

    pub fn disk_unix_path(&self) -> &RelativeUnixPath {
        &self.disk_unix_path
    }

    pub fn archive_path(&self) -> &AnchoredSystemPath {
        &self.archive_path
    }

    pub fn archive_unix_path(&self) -> &RelativeUnixPath {
        &self.archive_unix_path
    }
}

/// Generate the log filename for a task, escaping colons in the task name.
///
/// # Example
/// ```
/// use turborepo_types::task_log_filename;
/// assert_eq!(task_log_filename("build"), "turbo-build.log");
/// assert_eq!(task_log_filename("build:prod"), "turbo-build$colon$prod.log");
/// ```
pub fn task_log_filename(task_name: &str) -> String {
    format!("turbo-{}.log", task_name.replace(':', "$colon$"))
}

/// Get the workspace-relative path to the log file for a task as a
/// `RelativeUnixPathBuf`. This is used for cache hash computation and is
/// platform-independent. Pass the authoritative package context's log namespace
/// for shared directories; `None` retains the legacy filename and hash bytes.
///
/// # Example
/// ```
/// use turborepo_types::sharable_workspace_relative_log_file;
/// let path = sharable_workspace_relative_log_file("build", None);
/// assert_eq!(path.as_str(), ".turbo/turbo-build.log");
/// ```
pub fn sharable_workspace_relative_log_file(
    task_name: &str,
    namespace: Option<&str>,
) -> RelativeUnixPathBuf {
    let log_dir = match RelativeUnixPathBuf::new(LOG_DIR) {
        Ok(log_dir) => log_dir,
        Err(_) => unreachable!("LOG_DIR is a valid relative unix path"),
    };
    match namespace {
        None => log_dir.join_component(&task_log_filename(task_name)),
        Some(namespace) => {
            // Length framing makes the original identity tuple unambiguous.
            // Readable labels are sanitized and bounded; the short digest
            // disambiguates sanitization, truncation, and case-folding aliases.
            let hash = Sha256::new()
                .chain_update(b"turborepo-task-log-v1\0")
                .chain_update((namespace.len() as u64).to_le_bytes())
                .chain_update(namespace.as_bytes())
                .chain_update(task_name.as_bytes())
                .finalize();
            let digest = format!("{hash:x}");
            let task = scoped_log_label(task_name);
            let package = scoped_log_label(if namespace == "//" { "root" } else { namespace });
            log_dir.join_component(&format!(
                "{SCOPED_LOG_PREFIX}{task}-{package}-{}.log",
                &digest[..SCOPED_LOG_DIGEST_LEN],
            ))
        }
    }
}

impl TaskDefinition {
    /// Returns the hashable outputs for this task, including the log file.
    ///
    /// This is the canonical implementation used for cache key computation.
    /// The outputs are sorted to ensure deterministic hash computation.
    ///
    /// # Arguments
    /// * `task_name` - The task name (e.g., "build" or "build:prod")
    /// * `namespace` - The package context's log namespace, if its directory is
    ///   shared
    ///
    /// # Returns
    /// A `TaskOutputs` with:
    /// - The log file path prepended to inclusions
    /// - All inclusions sorted
    /// - All exclusions sorted
    pub fn hashable_outputs(&self, task_name: &str, namespace: Option<&str>) -> TaskOutputs {
        let mut inclusion_outputs =
            vec![sharable_workspace_relative_log_file(task_name, namespace).to_string()];
        inclusion_outputs.extend_from_slice(&self.outputs.inclusions[..]);

        let mut hashable = TaskOutputs {
            inclusions: inclusion_outputs,
            exclusions: self.outputs.exclusions.clone(),
        };

        hashable.inclusions.sort();
        hashable.exclusions.sort();

        hashable
    }
}

// ============================================================================
// Extension Traits for TaskDefinition and TaskOutputs
// ============================================================================
//
// These extension traits provide additional functionality for TaskDefinition
// and TaskOutputs that requires dependencies not available in the core type
// definitions. They are defined here in turborepo-types so they can be used
// across multiple crates.

/// Extension trait for TaskDefinition providing path and output methods.
pub trait TaskDefinitionExt {
    /// Get the hashable outputs for a task (delegates to the inherent method)
    fn hashable_outputs_for_task(&self, task_name: &TaskId, namespace: Option<&str>)
    -> TaskOutputs;

    fn repo_relative_user_outputs(&self, workspace_dir: &AnchoredSystemPath) -> TaskOutputs;
}

impl TaskDefinitionExt for TaskDefinition {
    fn hashable_outputs_for_task(
        &self,
        task_name: &TaskId,
        namespace: Option<&str>,
    ) -> TaskOutputs {
        TaskDefinition::hashable_outputs(self, task_name.task(), namespace)
    }

    fn repo_relative_user_outputs(&self, workspace_dir: &AnchoredSystemPath) -> TaskOutputs {
        let make_glob_repo_relative = |glob: &str| -> String {
            if workspace_dir.as_str().is_empty() {
                return glob.to_owned();
            }
            let mut repo_relative_glob = workspace_dir.to_string();
            repo_relative_glob.push(std::path::MAIN_SEPARATOR);
            repo_relative_glob.push_str(glob);
            repo_relative_glob
        };

        let mut inclusions: Vec<String> = self
            .outputs
            .inclusions
            .iter()
            .map(|glob| make_glob_repo_relative(glob))
            .collect();
        let mut exclusions: Vec<String> = self
            .outputs
            .exclusions
            .iter()
            .map(|glob| make_glob_repo_relative(glob))
            .collect();
        inclusions.sort();
        exclusions.sort();

        TaskOutputs {
            inclusions,
            exclusions,
        }
    }
}

/// Extension trait for TaskOutputs providing glob validation methods.
pub trait TaskOutputsExt {
    fn is_empty(&self) -> bool;

    fn validated_inclusions(&self) -> Result<Vec<ValidatedGlob>, GlobError>;

    fn validated_exclusions(&self) -> Result<Vec<ValidatedGlob>, GlobError>;
}

impl TaskOutputsExt for TaskOutputs {
    fn is_empty(&self) -> bool {
        self.inclusions.is_empty() && self.exclusions.is_empty()
    }

    fn validated_inclusions(&self) -> Result<Vec<ValidatedGlob>, GlobError> {
        self.inclusions
            .iter()
            .map(|i| ValidatedGlob::from_str(i))
            .collect()
    }

    fn validated_exclusions(&self) -> Result<Vec<ValidatedGlob>, GlobError> {
        self.exclusions
            .iter()
            .map(|e| ValidatedGlob::from_str(e))
            .collect()
    }
}

// ============================================================================
// Cross-Crate Abstraction Traits
// ============================================================================
//
// These traits define interfaces that allow higher-level crates (like
// turborepo-run-summary) to depend on abstractions rather than concrete
// implementations from lower-level crates (like turborepo-task-graph,
// turborepo-task-hash). This enables proper dependency direction where
// infrastructure crates don't need to depend on reporting/presentation crates.

/// Trait for accessing engine information (task definitions, dependencies).
///
/// This trait abstracts the task execution engine to allow crates like
/// `turborepo-run-summary` to generate summaries without depending on the
/// full engine implementation.
///
/// # Implementors
/// - `TaskGraph<Built, TaskDefinition>` from `turborepo-task-graph`
///
/// # Associated Types
/// - `TaskIter`: An iterator over task IDs for dependencies/dependents.
///
/// # Example
/// ```ignore
/// impl EngineInfo for MyEngine {
///     type TaskIter<'a> = /* iterator type */;
///     fn task_definition(&self, task_id: &TaskId<'static>) -> Option<&TaskDefinition> { ... }
///     fn dependencies(&self, task_id: &TaskId<'static>) -> Option<Self::TaskIter<'_>> { ... }
///     fn dependents(&self, task_id: &TaskId<'static>) -> Option<Self::TaskIter<'_>> { ... }
/// }
/// ```
pub trait EngineInfo {
    /// Iterator type for task dependencies/dependents
    type TaskIter<'a>: Iterator<Item = &'a TaskId<'static>>
    where
        Self: 'a;

    /// Returns the task definition for a given task ID
    fn task_definition(&self, task_id: &TaskId<'static>) -> Option<&TaskDefinition>;
    /// Returns an iterator over the task's dependencies (tasks it depends on)
    fn dependencies(&self, task_id: &TaskId<'static>) -> Option<Self::TaskIter<'_>>;
    /// Returns an iterator over the task's dependents (tasks that depend on it)
    fn dependents(&self, task_id: &TaskId<'static>) -> Option<Self::TaskIter<'_>>;
}

/// Trait for accessing task hash tracking information.
///
/// Provides access to computed hashes, environment variables, cache status,
/// and expanded inputs/outputs for tasks during run summary generation.
///
/// # Implementors
/// - `TaskHashTracker` from `turborepo-task-hash`
///
/// # Note
/// The `DetailedMap` type is from `turborepo-env`. Implementors should
/// re-export or use a compatible type.
pub trait HashTrackerInfo {
    /// Returns the computed hash for a task
    fn hash(&self, task_id: &TaskId) -> Option<Arc<str>>;
    /// Returns the detailed environment variable map for a task
    fn env_vars(&self, task_id: &TaskId) -> Option<HashTrackerDetailedMap>;
    /// Returns the cache hit metadata for a task
    fn cache_status(&self, task_id: &TaskId) -> Option<HashTrackerCacheHitMetadata>;
    /// Returns the expanded output paths for a task
    fn expanded_outputs(&self, task_id: &TaskId) -> Option<Vec<AnchoredSystemPathBuf>>;
    /// Returns the detected framework for a task
    fn framework(&self, task_id: &TaskId) -> Option<String>;
    /// Returns the expanded input file hashes for a task, sorted by path.
    fn expanded_inputs(&self, task_id: &TaskId) -> Option<Vec<(RelativeUnixPathBuf, String)>>;
}

/// Detailed environment variable map for hash tracking.
///
/// This is a type alias placeholder - actual implementations should use
/// their crate's DetailedMap type.
#[derive(Debug, Clone, Default)]
pub struct HashTrackerDetailedMap {
    /// Environment variables from explicit configuration
    pub explicit: Vec<String>,
    /// Environment variables from framework inference
    pub matching: Vec<String>,
}

/// Cache hit metadata for hash tracking.
///
/// Indicates where a cache hit was found (local or remote).
#[derive(Debug, Clone)]
pub struct HashTrackerCacheHitMetadata {
    /// Whether the cache hit was from local cache
    pub local: bool,
    /// Whether the cache hit was from remote cache
    pub remote: bool,
    /// Time saved by the cache hit in milliseconds
    pub time_saved: u64,
    /// The HEAD commit SHA that produced this cache entry
    pub sha: Option<String>,
    /// A hash of uncommitted changes when this cache entry was produced
    pub dirty_hash: Option<String>,
}

/// Trait for types that provide task definition information needed for hashing.
///
/// This allows task_hash to be decoupled from the full TaskDefinition type
/// while still having access to the fields it needs for hash computation.
///
/// # Implementors
/// - `TaskDefinition` (implemented below)
pub trait TaskDefinitionHashInfo {
    /// Returns the task-level environment mode override, if any.
    fn env_mode(&self) -> Option<EnvMode> {
        None
    }
    /// Returns the list of environment variable patterns for this task
    fn env(&self) -> &[String];
    /// Returns the task's resolved `command` override, if any. Participates
    /// in the task hash: changing what a task runs must invalidate its
    /// cached results.
    fn command(&self) -> Option<&TaskCommandOverride>;
    /// Returns the arguments the run adds to the command the toolchain
    /// resolves. Participates in the task hash, as `command` does.
    fn added_args(&self) -> &[String] {
        &[]
    }
    /// Returns the resolved experimental CI configuration, if any.
    fn experimental_ci(&self) -> Option<&ExperimentalCIConfig>;
    /// Returns the pass-through environment variables
    fn pass_through_env(&self) -> Option<&[String]>;
    /// Returns the task inputs configuration
    fn inputs(&self) -> &TaskInputs;
    /// Returns the task outputs configuration
    fn outputs(&self) -> &TaskOutputs;
    /// Returns the hashable outputs for this task (includes log file)
    fn hashable_outputs(&self, task_id: &TaskId, namespace: Option<&str>) -> TaskOutputs;
}

impl TaskDefinitionHashInfo for TaskDefinition {
    fn env_mode(&self) -> Option<EnvMode> {
        self.env_mode
    }

    fn env(&self) -> &[String] {
        &self.env
    }

    fn command(&self) -> Option<&TaskCommandOverride> {
        self.command.as_ref()
    }

    fn added_args(&self) -> &[String] {
        &self.added_args
    }

    fn experimental_ci(&self) -> Option<&ExperimentalCIConfig> {
        self.experimental_ci.as_ref()
    }

    fn pass_through_env(&self) -> Option<&[String]> {
        self.pass_through_env.as_deref()
    }

    fn inputs(&self) -> &TaskInputs {
        &self.inputs
    }

    fn outputs(&self) -> &TaskOutputs {
        &self.outputs
    }

    fn hashable_outputs(&self, task_id: &TaskId, namespace: Option<&str>) -> TaskOutputs {
        // Delegate to the canonical implementation in TaskDefinition
        TaskDefinition::hashable_outputs(self, task_id.task(), namespace)
    }
}
