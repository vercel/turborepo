use std::{ffi::OsString, fmt, io::Write, str::FromStr};

use camino::{Utf8Path, Utf8PathBuf};
use miette::{Diagnostic, Report, SourceSpan};
use serde::Serialize;
use thiserror::Error;
use tracing::{error, log::warn};
use turborepo_run_opts::{DEFAULT_CACHE_WORKERS, ExecutionSelector, RunSelector};
use turborepo_telemetry::{
    events::{EventType, command::CommandEventBuilder, generic::GenericEventBuilder},
    track_usage,
};
use turborepo_types::{
    ContinueMode, DryRunMode, EnvMode, LogOrder, LogPrefix, OutputLogsMode, UIMode,
};
use usage::{Args as UsageArgs, Cli, Subcommands, ValueEnum};

use super::{configuration, exit_with_heap_profile, flag_names, observability};
use crate::{commands::prune, get_version, invocation::Invocation};
const SUPPORTED_GRAPH_FILE_EXTENSIONS: [&str; 8] =
    ["svg", "png", "jpg", "pdf", "json", "html", "mermaid", "dot"];

/// The parsed arguments from the command line. In general we should avoid using
/// or mutating this directly, and instead use the fully canonicalized `Opts`
/// struct.
#[derive(Cli, Clone, Default, Debug, PartialEq)]
#[usage(about = "The build system that makes ship happen")]
#[usage(disable_help_subcommand = true)]
#[usage(disable_version_flag = true)]
#[usage(
    unknown_flags = "error",
    args_override_self = false,
    default_subcommand = "run",
    completion
)]
#[usage(arg_required_else_help = true)]
#[usage(name = "turbo")]
pub struct Args {
    #[usage(long, global = true)]
    pub version: bool,
    #[usage(long, global = true)]
    /// Skip any attempts to infer which version of Turbo the project is
    /// configured to use
    pub skip_infer: bool,
    /// Disable the turbo update notification
    #[usage(long, global = true)]
    pub no_update_notifier: bool,
    /// Override the endpoint for API calls
    #[usage(long, global = true)]
    pub api: Option<String>,
    /// Force color usage in the terminal
    #[usage(long, global = true)]
    pub color: bool,
    /// The directory in which to run turbo
    #[usage(long, global = true)]
    pub cwd: Option<Utf8PathBuf>,
    /// Specify a file to save a pprof heap profile
    #[usage(long, global = true)]
    pub heap: Option<String>,
    /// Specify whether to use the streaming UI or TUI
    #[usage(long, global = true)]
    pub ui: Option<UiModeArg>,
    /// Override the login endpoint
    #[usage(long, global = true)]
    pub login: Option<String>,
    /// Suppress color usage in the terminal
    #[usage(long, global = true)]
    pub no_color: bool,
    /// When enabled, turbo will precede HTTP requests with an OPTIONS request
    /// for authorization
    #[usage(long, global = true)]
    pub preflight: bool,
    /// Set a timeout for all HTTP requests.
    #[usage(long, value_name = "TIMEOUT", global = true)]
    pub remote_cache_timeout: Option<u64>,
    /// Set the team slug for API calls
    #[usage(long, global = true)]
    pub team: Option<String>,
    /// Set the auth token for API calls
    #[usage(long, global = true)]
    pub token: Option<String>,
    /// Specify a file to save a pprof trace
    #[usage(long, global = true)]
    pub trace: Option<String>,
    /// verbosity
    #[usage(flatten)]
    pub verbosity: Verbosity,
    #[usage(flatten)]
    pub experimental_otel_args: observability::ExperimentalOtelCliArgs,
    /// Force a check for a new version of turbo
    #[usage(long, global = true, hide = true)]
    pub check_for_update: bool,
    #[usage(long = "__test-run", global = true, hide = true)]
    pub test_run: bool,
    /// Allow for missing `packageManager` in `package.json`.
    ///
    /// `turbo` will use hints from codebase to guess which package manager
    /// should be used.
    #[usage(long, global = true)]
    pub dangerously_disable_package_manager_check: bool,
    #[usage(long = "experimental-allow-no-turbo-json", hide = true, global = true)]
    pub allow_no_turbo_json: bool,
    /// Use the `turbo.json` located at the provided path instead of one at the
    /// root of the repository.
    #[usage(long, global = true)]
    pub root_turbo_json: Option<Utf8PathBuf>,
    /// The legacy flag is stripped before usage-rs parsing. Non-run commands
    /// use this field because they have no command-local `ExecutionArgs`.
    #[usage(skip)]
    pub(crate) single_package: bool,
    #[usage(skip)]
    pub(crate) config_execution_args: Option<ExecutionArgs>,
    #[usage(skip)]
    pub(crate) config_run_args: Option<RunArgs>,
    #[usage(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, UsageArgs, Clone, Copy, PartialEq, Eq, Default)]
pub struct Verbosity {
    #[usage(
        long = "verbosity",
        global = true,
        conflicts = "v",
        value_name = "COUNT"
    )]
    /// Verbosity level. Useful when debugging Turborepo or creating logs for
    /// issue reports
    pub verbosity: Option<u8>,
    #[usage(
        short = 'v',
        count,
        global = true,
        hide = true,
        conflicts = "verbosity"
    )]
    pub v: u8,
}

impl From<Verbosity> for u8 {
    fn from(val: Verbosity) -> Self {
        let Verbosity { verbosity, v } = val;
        verbosity.unwrap_or(v)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ContinueModeArg {
    #[default]
    Never,
    DependenciesSuccessful,
    Always,
}
impl FromStr for ContinueModeArg {
    type Err = String;
    fn from_str(v: &str) -> Result<Self, String> {
        match v {
            "never" => Ok(Self::Never),
            "dependencies-successful" => Ok(Self::DependenciesSuccessful),
            "always" => Ok(Self::Always),
            _ => Err(format!("invalid continue mode: {v}")),
        }
    }
}
impl From<ContinueModeArg> for ContinueMode {
    fn from(v: ContinueModeArg) -> Self {
        match v {
            ContinueModeArg::Never => Self::Never,
            ContinueModeArg::DependenciesSuccessful => Self::DependenciesSuccessful,
            ContinueModeArg::Always => Self::Always,
        }
    }
}
impl fmt::Display for ContinueModeArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Never => "never",
            Self::DependenciesSuccessful => "dependencies-successful",
            Self::Always => "always",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvModeArg {
    Loose,
    Strict,
}
impl FromStr for EnvModeArg {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "loose" => Ok(Self::Loose),
            "strict" => Ok(Self::Strict),
            _ => Err("expected one of: loose, strict".into()),
        }
    }
}
impl From<EnvModeArg> for EnvMode {
    fn from(v: EnvModeArg) -> Self {
        match v {
            EnvModeArg::Loose => Self::Loose,
            EnvModeArg::Strict => Self::Strict,
        }
    }
}
impl fmt::Display for EnvModeArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Loose => "loose",
            Self::Strict => "strict",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogOrderArg {
    Auto,
    Stream,
    Grouped,
}
impl FromStr for LogOrderArg {
    type Err = String;
    fn from_str(v: &str) -> Result<Self, String> {
        match v {
            "auto" => Ok(Self::Auto),
            "stream" => Ok(Self::Stream),
            "grouped" => Ok(Self::Grouped),
            _ => Err(format!("invalid log order: {v}")),
        }
    }
}
impl From<LogOrderArg> for LogOrder {
    fn from(v: LogOrderArg) -> Self {
        match v {
            LogOrderArg::Auto => Self::Auto,
            LogOrderArg::Stream => Self::Stream,
            LogOrderArg::Grouped => Self::Grouped,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LogPrefixArg {
    #[default]
    Auto,
    None,
    Task,
}
impl FromStr for LogPrefixArg {
    type Err = String;
    fn from_str(v: &str) -> Result<Self, String> {
        match v {
            "auto" => Ok(Self::Auto),
            "none" => Ok(Self::None),
            "task" => Ok(Self::Task),
            _ => Err(format!("invalid log prefix: {v}")),
        }
    }
}
impl From<LogPrefixArg> for LogPrefix {
    fn from(v: LogPrefixArg) -> Self {
        match v {
            LogPrefixArg::Auto => Self::Auto,
            LogPrefixArg::None => Self::None,
            LogPrefixArg::Task => Self::Task,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputLogsModeArg {
    Full,
    None,
    HashOnly,
    NewOnly,
    ErrorsOnly,
}
impl FromStr for OutputLogsModeArg {
    type Err = String;
    fn from_str(v: &str) -> Result<Self, String> {
        match v {
            "full" => Ok(Self::Full),
            "none" => Ok(Self::None),
            "hash-only" => Ok(Self::HashOnly),
            "new-only" => Ok(Self::NewOnly),
            "errors-only" => Ok(Self::ErrorsOnly),
            _ => Err(format!("invalid output logs mode: {v}")),
        }
    }
}
impl From<OutputLogsModeArg> for OutputLogsMode {
    fn from(v: OutputLogsModeArg) -> Self {
        match v {
            OutputLogsModeArg::Full => Self::Full,
            OutputLogsModeArg::None => Self::None,
            OutputLogsModeArg::HashOnly => Self::HashOnly,
            OutputLogsModeArg::NewOnly => Self::NewOnly,
            OutputLogsModeArg::ErrorsOnly => Self::ErrorsOnly,
        }
    }
}

impl fmt::Display for LogOrderArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::Stream => "stream",
            Self::Grouped => "grouped",
        })
    }
}
impl fmt::Display for LogPrefixArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::None => "none",
            Self::Task => "task",
        })
    }
}
impl fmt::Display for OutputLogsModeArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Full => "full",
            Self::None => "none",
            Self::HashOnly => "hash-only",
            Self::NewOnly => "new-only",
            Self::ErrorsOnly => "errors-only",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiModeArg {
    Tui,
    Stream,
}
impl FromStr for UiModeArg {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "tui" => Ok(Self::Tui),
            "stream" => Ok(Self::Stream),
            _ => Err(format!("invalid UI mode: {value}")),
        }
    }
}
impl From<UiModeArg> for UIMode {
    fn from(value: UiModeArg) -> Self {
        match value {
            UiModeArg::Tui => Self::Tui,
            UiModeArg::Stream => Self::Stream,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DryRunModeArg {
    Text,
    Json,
}
impl FromStr for DryRunModeArg {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            _ => Err(format!("invalid dry-run mode: {value}")),
        }
    }
}
impl From<DryRunModeArg> for DryRunMode {
    fn from(value: DryRunModeArg) -> Self {
        match value {
            DryRunModeArg::Text => Self::Text,
            DryRunModeArg::Json => Self::Json,
        }
    }
}
impl fmt::Display for DryRunModeArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Text => "text",
            Self::Json => "json",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionShell {
    Bash,
    Elvish,
    Fish,
    PowerShell,
    Zsh,
}
impl FromStr for CompletionShell {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "bash" => Ok(Self::Bash),
            "elvish" => Ok(Self::Elvish),
            "fish" => Ok(Self::Fish),
            "powershell" => Ok(Self::PowerShell),
            "zsh" => Ok(Self::Zsh),
            _ => Err(format!("unsupported shell: {value}")),
        }
    }
}
impl From<CompletionShell> for usage::complete::Shell {
    fn from(value: CompletionShell) -> Self {
        match value {
            CompletionShell::Bash => Self::Bash,
            CompletionShell::Elvish => Self::Elvish,
            CompletionShell::Fish => Self::Fish,
            CompletionShell::PowerShell => Self::PowerShell,
            CompletionShell::Zsh => Self::Zsh,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookShell {
    Bash,
    Zsh,
    Fish,
    PowerShell,
}
impl FromStr for HookShell {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "bash" => Ok(Self::Bash),
            "zsh" => Ok(Self::Zsh),
            "fish" => Ok(Self::Fish),
            "powershell" | "pwsh" => Ok(Self::PowerShell),
            // cmd.exe has no prompt hook; `turbo exec` covers it.
            _ => Err(format!(
                "unsupported shell: {value} (supported shells: bash, zsh, fish, powershell)"
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NonEmptyPath(pub(crate) Utf8PathBuf);
impl FromStr for NonEmptyPath {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.is_empty() {
            Err("path must not be empty".into())
        } else {
            Ok(Self(value.into()))
        }
    }
}
impl AsRef<Utf8Path> for NonEmptyPath {
    fn as_ref(&self) -> &Utf8Path {
        &self.0
    }
}
impl From<NonEmptyPath> for Utf8PathBuf {
    fn from(value: NonEmptyPath) -> Self {
        value.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphOutput(pub(crate) String);
impl FromStr for GraphOutput {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if let Some(extension) = Utf8Path::new(value).extension()
            && !SUPPORTED_GRAPH_FILE_EXTENSIONS.contains(&extension)
        {
            return Err(format!(
                "Unsupported file extension: {extension}. Supported extensions are: {}",
                SUPPORTED_GRAPH_FILE_EXTENSIONS.join(", ")
            ));
        }
        Ok(Self(value.into()))
    }
}
impl AsRef<str> for GraphOutput {
    fn as_ref(&self) -> &str {
        &self.0
    }
}
impl std::ops::Deref for GraphOutput {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

#[derive(Subcommands, Copy, Clone, Debug, PartialEq)]
pub enum DaemonCommand {
    /// Restarts the turbo daemon
    Restart,
    /// Ensures that the turbo daemon is running
    Start,
    /// Reports the status of the turbo daemon
    Status {
        /// Pass --json to report status in JSON format
        #[usage(long)]
        json: bool,
    },
    /// Stops the turbo daemon
    Stop,
    /// Stops the turbo daemon if it is already running, and removes any stale
    /// daemon state
    Clean {
        /// Clean
        #[usage(long, default = "true")]
        clean_logs: bool,
    },
    /// Shows the daemon logs
    Logs,
}

#[derive(Copy, Clone, Debug, Default, ValueEnum, Serialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    /// Output in a human-readable format
    #[default]
    Pretty,
    /// Output in JSON format for direct parsing
    Json,
}

impl fmt::Display for OutputFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            OutputFormat::Pretty => "pretty",
            OutputFormat::Json => "json",
        })
    }
}

impl FromStr for OutputFormat {
    type Err = String;
    fn from_str(v: &str) -> Result<Self, String> {
        match v {
            "pretty" => Ok(Self::Pretty),
            "json" => Ok(Self::Json),
            _ => Err(format!("invalid output format: {v}")),
        }
    }
}
impl FromStr for BoundariesIgnore {
    type Err = String;
    fn from_str(v: &str) -> Result<Self, String> {
        match v {
            "all" => Ok(Self::All),
            "prompt" => Ok(Self::Prompt),
            _ => Err(format!("invalid ignore mode: {v}")),
        }
    }
}

#[derive(Subcommands, Copy, Clone, Debug, PartialEq)]
pub enum TelemetryCommand {
    /// Enables anonymous telemetry
    Enable,
    /// Disables anonymous telemetry
    Disable,
    /// Reports the status of telemetry
    Status,
}

/// A rejected command line.
///
/// Callers get the failure as a value instead of a message to match on, and
/// [`Args::new`] is the one place that prints it and exits.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum ParseError {
    /// The usage grammar rejected the arguments; already rendered.
    #[error("{0}")]
    Usage(String),
    /// A boolean switch was given a value.
    #[error("error: unexpected value for switch '{switch}'")]
    UnexpectedSwitchValue { switch: String },
    /// `--verbose` is only accepted by `turbo setup`.
    #[error(
        "error: The --verbose flag is not supported. Please use --verbosity instead.\n if you are \
         trying to pass `--verbose` as a value, use `-- --verbose`."
    )]
    VerboseOutsideSetup,
    /// `turbo exec` needs a program after `--`.
    #[error(
        "error: `turbo exec` requires a command after `--`, for example `turbo exec -- node \
         --version`"
    )]
    ExecRequiresCommand,
    /// Configuration flags before `config` did not parse as run options.
    #[error("error: expected config options to parse as run options")]
    ConfigOptionsWithoutRun,
    /// A scalar flag was given more than once.
    #[error("error: the argument '{flag}' cannot be used multiple times")]
    DuplicateFlag { flag: String },
}

#[derive(Debug, Error, Diagnostic)]
#[error("the argument '{flag}' cannot be used multiple times")]
pub(super) struct DuplicateArgument {
    flag: String,
    #[source_code]
    snippet: String,
    #[label("first flag declared here")]
    first: SourceSpan,
    #[label("but second flag declared here")]
    second: SourceSpan,
}

pub(super) fn duplicate_argument(os_args: &[OsString], flag: &str) -> Option<DuplicateArgument> {
    let mut snippet = String::new();
    let mut spans = Vec::new();

    // The rendered snippet holds the duplicated flag names and nothing else.
    // This error gets pasted into shared logs, so a `--token` or header value,
    // or anything after `--`, must not appear in it.
    for arg in os_args.iter().skip(1).take_while(|arg| *arg != "--") {
        let arg = arg.to_string_lossy();
        let is_flag = arg == flag
            || arg
                .strip_prefix(flag)
                .is_some_and(|rest| rest.starts_with('='));
        if !is_flag {
            continue;
        }
        if !snippet.is_empty() {
            snippet.push(' ');
        }
        let start = snippet.len();
        snippet.push_str(flag);
        spans.push((start, flag.len()).into());
    }

    Some(DuplicateArgument {
        flag: flag.into(),
        snippet,
        first: *spans.first()?,
        second: *spans.get(1)?,
    })
}

fn print_help(help: &str) {
    if let Err(error) = turborepo_stdio::stdout().write_all(unwrap_flag_help(help).as_bytes()) {
        error!("failed to print help: {error}");
    }
}

fn eprint_help(help: &str) {
    if let Err(error) = turborepo_stdio::stderr().write_all(unwrap_flag_help(help).as_bytes()) {
        error!("failed to print help: {error}");
    }
}

pub(super) fn unwrap_flag_help(help: &str) -> String {
    let mut output = String::with_capacity(help.len());
    let mut joining_flag = false;

    for line in help.lines() {
        let trimmed = line.trim_start();
        let is_flag = trimmed.starts_with('-');
        let is_continuation =
            joining_flag && line.starts_with("                                  ");

        if is_continuation {
            output.push(' ');
            output.push_str(trimmed);
        } else {
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(line);
        }
        joining_flag = is_flag || is_continuation;
    }
    output.push('\n');
    output
}

/// A parse outcome that leaves the process instead of running a command.
enum ParseExit {
    Help {
        text: String,
        stderr: bool,
        code: i32,
    },
    Version,
    Error(ParseError),
}

impl ParseExit {
    /// The parser's only process exit. Prints the outcome and ends the process.
    fn print_and_exit(self, os_args: &[OsString]) -> ! {
        let code = match self {
            Self::Help { text, stderr, code } => {
                if stderr {
                    eprint_help(&text);
                } else {
                    print_help(&text);
                }
                code
            }
            Self::Version => {
                // We have to override the --version flag because we use
                // `get_version` instead of a hard-coded version or the crate
                // version.
                turborepo_stdio::stdoutln!("{}", get_version());
                0
            }
            Self::Error(error) => {
                match &error {
                    ParseError::DuplicateFlag { flag } => {
                        if let Some(duplicate) = duplicate_argument(os_args, flag) {
                            turborepo_stdio::stderrln!("{:?}", Report::new(duplicate));
                        } else {
                            log_parse_error(&error);
                        }
                    }
                    _ => log_parse_error(&error),
                }
                1
            }
        };
        exit_with_heap_profile(code)
    }
}

fn log_parse_error(error: &ParseError) {
    let message = error.to_string();
    error!("{}", message.strip_prefix("error: ").unwrap_or(&message));
}

/// The words the grammar reads, and what the rewrites in front of it found.
pub(crate) struct NormalizedWords {
    /// Whether the legacy `--single-package` flag asked for single-package
    /// mode, which is stripped from the words and set on the parsed command.
    pub(crate) is_single_package: bool,
    /// Whether the line asks for the configuration the run would use.
    pub(crate) trailing_config: bool,
    pub(crate) words: Vec<OsString>,
}

impl Args {
    /// With the `turbo trace` gate off, `turbo trace ...` is what it was before
    /// the command existed: `turbo run trace ...`, a task named trace. Run
    /// flags may come first (`turbo --filter web trace`, `turbo --no-daemon
    /// trace`), so the word is found with the grammar that
    /// [`Self::normalize_leading_run_flags`] uses: root and run flags, which
    /// consume their values, before the first command or task name.
    ///
    /// Everything that classifies the command line before [`Self::new`] (the
    /// shim's managed-run check, which decides whether a repository-local
    /// turbo may run) applies it too, so that it sees the command `new` runs.
    pub(crate) fn trace_is_a_task_without_the_gate(mut os_args: Vec<OsString>) -> Vec<OsString> {
        if os_args.len() > 1
            && !crate::commands::trace::enabled()
            && Self::command_after_leading_run_flags(&os_args, "trace")
        {
            os_args.insert(1, OsString::from("run"));
        }
        os_args
    }

    /// Whether the command `name` comes after any leading root and run flags
    /// (rather than a task name, a `--`, another command or a malformed word).
    fn command_after_leading_run_flags(words: &[OsString], name: &str) -> bool {
        let root = Self::command();
        let Some(run) = root.default_subcommand else {
            return false;
        };
        let flags: Vec<_> = root.flags.iter().chain(run.flags).copied().collect();
        let probe = usage::Command {
            flags: &flags,
            args: run.args,
            default_subcommand: None,
            ..*root
        };
        let argv: Vec<_> = words.iter().skip(1).map(OsString::as_os_str).collect();
        let mut parser = usage::Parser::new(&probe, &argv);
        while let Some(event) = parser.next_event() {
            match event {
                Ok(usage::Event::Flag { .. }) => {}
                Ok(usage::Event::Command(command)) => return command.name == name,
                _ => return false,
            }
        }
        false
    }

    #[tracing::instrument(skip_all)]
    pub fn new(os_args: Vec<OsString>) -> Self {
        let os_args = Self::trace_is_a_task_without_the_gate(os_args);
        let outcome: Result<Args, ParseExit> = if os_args.len() == 1 {
            let help_args = [OsString::from("--help")];
            match Args::embedded_outcome(&help_args) {
                // `arg_required_else_help` prints help to stderr (clap parity).
                usage::embedded::Outcome::Exit(exit) => Err(ParseExit::Help {
                    text: exit.text,
                    stderr: true,
                    code: 1,
                }),
                _ => unreachable!("--help must produce an exit outcome"),
            }
        } else {
            let help_requested = os_args
                .iter()
                .take_while(|arg| *arg != "--")
                .any(|arg| matches!(arg.to_str(), Some("-h" | "--help")));
            if help_requested {
                let (_, words) = Self::remove_single_package(os_args.clone());
                let mut words: Vec<_> = words.collect();
                Self::normalize_leading_run_flags(&mut words);
                let help_args: Vec<_> = words.into_iter().skip(1).collect();
                match Args::embedded_outcome(&help_args) {
                    usage::embedded::Outcome::Exit(exit) => Err(ParseExit::Help {
                        text: exit.text,
                        stderr: false,
                        code: exit.code,
                    }),
                    _ => unreachable!("a help flag must produce an exit outcome"),
                }
            } else {
                match Args::parse_args(os_args.clone()) {
                    Ok(args) if args.version => Err(ParseExit::Version),
                    Ok(args) => Ok(args),
                    Err(error) => Err(ParseExit::Error(error)),
                }
            }
        };
        let parsed_args = match outcome {
            Ok(args) => args,
            Err(exit) => exit.print_and_exit(&os_args),
        };

        if let Some(run_args) = parsed_args.run_args() {
            if run_args.no_cache {
                warn!(
                    "--no-cache is deprecated and will be removed in a future major version. Use \
                     --cache=local:r,remote:r"
                );
            }
            if run_args.remote_only.is_some() {
                warn!(
                    "--remote-only is deprecated and will be removed in a future major version. \
                     Use --cache=remote:rw"
                );
            }
            if run_args.remote_cache_read_only.is_some() {
                warn!(
                    "--remote-cache-read-only is deprecated and will be removed in a future major \
                     version. Use --cache=local:rw,remote:r"
                );
            }
            if run_args.daemon {
                warn!(
                    "--daemon is deprecated and will be removed in version 3.0. The daemon is no \
                     longer used for `turbo run`."
                );
            }
            if run_args.no_daemon {
                warn!(
                    "--no-daemon is deprecated and will be removed in version 3.0. The daemon is \
                     no longer used for `turbo run`."
                );
            }
            if run_args.parallel {
                warn!(
                    "--parallel is deprecated and will be removed in a future major version. \
                     Instead, define task behavior in your turbo.json task definitions using \
                     `persistent` and `with`."
                );
            }
            if let Some(graph) = &run_args.graph {
                match Utf8Path::new(graph).extension() {
                    Some(ext @ ("png" | "jpg" | "pdf")) => {
                        warn!(
                            "--graph with .{ext} output is deprecated and will be removed in \
                             version 3.0. Use .svg, .html, .mermaid, or .dot instead.",
                        );
                    }
                    Some("json") => {
                        warn!(
                            "--graph with .json output is deprecated and will be removed in \
                             version 3.0. Use `turbo query` for programmatic access to the task \
                             graph."
                        );
                    }
                    _ => {}
                }
            }
        }

        if let Some(Command::Prune { ref scope, .. }) = parsed_args.command
            && scope.is_some()
        {
            warn!(
                "--scope is deprecated and will be removed in a future major version. Use \
                 positional arguments instead (e.g. `turbo prune web`)"
            );
        }

        parsed_args
    }

    /// The words the strict parse reads, after every rewrite it decides before
    /// the grammar sees them.
    ///
    /// Three of them: the legacy `--single-package` flag is stripped, a
    /// trailing `config` question is set aside as `__turbo_config_options`,
    /// and the default command is inserted for a run flag in front of it.
    /// `Args::new` and the start-up scan both read this, so neither can
    /// read a line the other does not. The trace gate's rewrite stays with
    /// those two, because it is a decision about which command was typed
    /// rather than a rewrite of the words.
    pub(crate) fn normalized_words(os_args: Vec<OsString>) -> NormalizedWords {
        let (is_single_package, single_package_free) = Self::remove_single_package(os_args);
        let mut words: Vec<OsString> = single_package_free.collect();
        let command = Invocation::named_command(&words);
        // `turbo --concurrency=5 config` asks for the configuration the run
        // would use. The word `config` is set aside before the parse so a flag
        // that reads a value cannot take it, and a flag that only selects tasks
        // leaves the line a run of a task named `config`. A line whose only word
        // is the program name has nothing to ask, and a program can be named
        // `config`.
        let flags = words
            .get(1..words.len().saturating_sub(1))
            .unwrap_or_default();
        let trailing_config = command != Some("exec")
            && words.last().is_some_and(|word| word == "config")
            && command != Some("setup")
            && flags.iter().any(|word| {
                word.to_str().is_some_and(|word| {
                    let flag = word.split_once('=').map_or(word, |(flag, _)| flag);
                    flag.strip_prefix("--")
                        .is_some_and(|flag| configuration::CONFIGURATION_FLAGS.contains(&flag))
                })
            });
        if trailing_config {
            words.pop();
            words.insert(1, OsString::from("__turbo_config_options"));
        }
        Self::normalize_leading_run_flags(&mut words);
        NormalizedWords {
            is_single_package,
            trailing_config,
            words,
        }
    }

    pub(crate) fn parse_args(os_args: Vec<OsString>) -> Result<Self, ParseError> {
        let NormalizedWords {
            is_single_package,
            trailing_config,
            words,
        } = Self::normalized_words(os_args);
        Self::reject_duplicate_scalar_flags(&words)?;
        // Arguments after `--` belong to the tasks, or to the program under
        // `turbo exec`, even when they look like turbo switches.
        let turbo_words = words
            .iter()
            .position(|word| word == "--")
            .unwrap_or(words.len());
        let switches = flag_names::switches(flag_names::root());
        for word in &words[..turbo_words] {
            if let Some(switch) = flag_names::switch_with_value(&switches, word) {
                return Err(ParseError::UnexpectedSwitchValue {
                    switch: format!("--{switch}"),
                });
            }
        }
        Self::reject_verbose_outside_setup(&words)?;
        let refs: Vec<&std::ffi::OsStr> = words.iter().map(OsString::as_os_str).collect();
        let mut args = Args::try_parse_from(&refs)
            .map_err(|error| ParseError::Usage(Args::render_failure(&refs[1..], &error)))?;
        if matches!(args.command, Some(Command::Setup { .. })) {
            // A setup control is a switch of its own command, not a global. The
            // line above answers the global ones, which `turbo setup` also takes.
            let setup_switches =
                flag_names::switches(<SetupArgs as usage::spec::CommandArgs>::META);
            for word in &words[..turbo_words] {
                if let Some(switch) = flag_names::switch_with_value(&setup_switches, word) {
                    return Err(ParseError::UnexpectedSwitchValue {
                        switch: format!("--{switch}"),
                    });
                }
            }
        }
        if let Some(Command::Exec {
            print_env: None,
            command,
        }) = &args.command
            && command.first().is_none_or(|program| program.is_empty())
        {
            return Err(ParseError::ExecRequiresCommand);
        }
        if trailing_config {
            let Some(Command::Run {
                mut execution_args,
                run_args,
            }) = args.command.take()
            else {
                return Err(ParseError::ConfigOptionsWithoutRun);
            };
            execution_args.tasks.clear();
            args.command = Some(Command::Config);
            args.config_execution_args = Some(execution_args);
            args.config_run_args = Some(run_args);
        }
        if let Some(Command::Query {
            subcommand: Some(QuerySubcommand::Affected(affected)),
            ..
        }) = args.command.as_mut()
        {
            for values in [&mut affected.packages, &mut affected.tasks]
                .into_iter()
                .flatten()
            {
                values.retain(|value| !value.is_empty());
            }
        }
        // --single-package is stripped before usage-rs parsing, so we need to
        // propagate it back. Preserve the optional global execution args;
        // creating them here conflicts with explicit run/watch arguments.
        args.single_package = is_single_package;
        if let Some(Command::Run { execution_args, .. } | Command::Watch { execution_args, .. }) =
            args.command.as_mut()
        {
            execution_args.single_package = is_single_package;
        }

        Ok(args)
    }

    /// usage-rs selects the default command on a positional, not on a flag.
    /// Restore `turbo -F web build` without making run flags global or
    /// accepting them before explicit subcommands. Let the parser consume
    /// flag values and short bundles rather than guessing which word is the
    /// task name.
    pub(crate) fn normalize_leading_run_flags(words: &mut Vec<OsString>) {
        let root = Self::command();
        let Some(run) = root.default_subcommand else {
            return;
        };
        let flags: Vec<_> = root.flags.iter().chain(run.flags).copied().collect();
        let probe = usage::Command {
            flags: &flags,
            args: run.args,
            default_subcommand: None,
            ..*root
        };
        let argv: Vec<_> = words.iter().skip(1).map(OsString::as_os_str).collect();
        let mut parser = usage::Parser::new(&probe, &argv);
        let mut leading_run_flag = false;
        while let Some(event) = parser.next_event() {
            match event {
                Ok(usage::Event::Flag { flag, .. }) => {
                    leading_run_flag |= run
                        .flags
                        .iter()
                        .any(|run_flag| std::ptr::eq(*run_flag, flag));
                }
                Ok(usage::Event::Arg { .. }) => break,
                // A named command (including an alias) must retain its own
                // flag scope. Leave malformed argv to the normal parser too.
                _ => return,
            }
        }
        if leading_run_flag && !parser.double_dash_seen() {
            words.insert(1, OsString::from("run"));
        }
    }

    fn reject_verbose_outside_setup(words: &[OsString]) -> Result<(), ParseError> {
        let before_tail = words
            .iter()
            .position(|word| word == "--")
            .unwrap_or(words.len());
        if words[..before_tail].iter().any(|word| word == "--verbose")
            && !Invocation::scan(words).is_command("setup")
        {
            return Err(ParseError::VerboseOutsideSetup);
        }
        Ok(())
    }

    fn reject_duplicate_scalar_flags(words: &[OsString]) -> Result<(), ParseError> {
        use std::collections::HashSet;

        // A flag that collects values is meant to be given again, one value per
        // occurrence, so the table that declares it is what says whether a
        // repeat is a mistake.
        let repeatable = flag_names::collecting();
        let mut seen = HashSet::new();
        for word in words.iter().skip(1).take_while(|word| *word != "--") {
            let Some(word) = word.to_str() else { continue };
            let flag = word.split_once('=').map_or(word, |(flag, _)| flag);
            let Some(name) = flag.strip_prefix("--") else {
                continue;
            };
            if repeatable.contains(name) {
                continue;
            }
            if !seen.insert(flag) {
                return Err(ParseError::DuplicateFlag {
                    flag: flag.to_string(),
                });
            }
        }
        Ok(())
    }

    pub fn track(&self, tel: &GenericEventBuilder) {
        // track usage only
        track_usage!(tel, self.skip_infer, |val| val);
        track_usage!(tel, self.no_update_notifier, |val| val);
        track_usage!(tel, self.color, |val| val);
        track_usage!(tel, self.no_color, |val| val);
        track_usage!(tel, self.preflight, |val| val);
        track_usage!(tel, &self.login, Option::is_some);
        track_usage!(tel, &self.cwd, Option::is_some);
        track_usage!(tel, &self.heap, Option::is_some);
        track_usage!(tel, &self.team, Option::is_some);
        track_usage!(tel, &self.token, Option::is_some);
        track_usage!(tel, &self.trace, Option::is_some);
        track_usage!(tel, &self.api, Option::is_some);

        // track values
        if let Some(remote_cache_timeout) = self.remote_cache_timeout {
            tel.track_arg_value(
                "remote-cache-timeout",
                remote_cache_timeout,
                turborepo_telemetry::events::EventType::NonSensitive,
            );
        }
        if self.verbosity.v > 0 {
            tel.track_arg_value(
                "v",
                self.verbosity.v,
                turborepo_telemetry::events::EventType::NonSensitive,
            );
        }
        if let Some(verbosity) = self.verbosity.verbosity {
            tel.track_arg_value(
                "verbosity",
                verbosity,
                turborepo_telemetry::events::EventType::NonSensitive,
            );
        }
    }

    /// Normalize command-specific arguments into parser-agnostic selectors.
    ///
    /// Call this after runtime CLI normalization has applied repository mode
    /// and package inference to the parsed arguments.
    pub(crate) fn selectors(&self) -> (RunSelector, ExecutionSelector) {
        let default_execution_selector = ExecutionSelector {
            single_package: self.single_package,
            ..Default::default()
        };

        match &self.command {
            Some(Command::Run {
                run_args,
                execution_args,
            }) => (run_args.into(), execution_args.into()),
            Some(Command::Watch { execution_args, .. }) => {
                (RunSelector::default(), execution_args.into())
            }
            Some(Command::Ls {
                affected, filter, ..
            }) => (
                RunSelector::default(),
                ExecutionSelector {
                    filter: filter.clone(),
                    affected: *affected,
                    ..Default::default()
                },
            ),
            Some(Command::Boundaries { filter, .. }) => (
                RunSelector::default(),
                ExecutionSelector {
                    filter: filter.clone(),
                    ..Default::default()
                },
            ),
            Some(Command::Trace {
                command: Some(TraceCommand::Affected(affected)),
            }) => (
                RunSelector::default(),
                ExecutionSelector {
                    filter: affected.filter.clone(),
                    ..default_execution_selector
                },
            ),
            Some(Command::Query {
                subcommand: Some(QuerySubcommand::Ls(ls_args)),
                ..
            }) => (
                RunSelector::default(),
                ExecutionSelector {
                    filter: ls_args.filter.clone(),
                    affected: ls_args.affected,
                    ..default_execution_selector
                },
            ),
            _ => (RunSelector::default(), default_execution_selector),
        }
    }

    /// Fetch the run args supplied to the command
    pub fn run_args(&self) -> Option<&RunArgs> {
        match &self.command {
            Some(Command::Run { run_args, .. }) => Some(run_args),
            Some(Command::Config) => self.config_run_args.as_ref(),
            _ => None,
        }
    }

    /// The arguments of `turbo trace affected`, if that is the command.
    pub fn trace_affected_args(&self) -> Option<&TraceAffectedArgs> {
        match &self.command {
            Some(Command::Trace {
                command: Some(TraceCommand::Affected(affected)),
            }) => Some(affected),
            _ => None,
        }
    }

    /// Fetch the execution args supplied to the command
    pub fn execution_args(&self) -> Option<&ExecutionArgs> {
        match &self.command {
            Some(Command::Run { execution_args, .. }) => Some(execution_args),
            Some(Command::Watch { execution_args, .. }) => Some(execution_args),
            Some(Command::Config) => self.config_execution_args.as_ref(),
            _ => None,
        }
    }

    pub(crate) fn remove_single_package(
        args: Vec<OsString>,
    ) -> (bool, impl Iterator<Item = OsString>) {
        // We always pass --single-package in from the shim.
        // We need to omit it, and then add it in for run.
        let arg_separator_position = args.iter().position(|input_token| input_token == "--");

        let single_package_position = args
            .iter()
            .position(|input_token| input_token == "--single-package");

        let is_single_package = match (arg_separator_position, single_package_position) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(arg_separator_position), Some(single_package_position)) => {
                single_package_position < arg_separator_position
            }
        };

        // Clap supports arbitrary iterators as input.
        // We can remove all instances of --single-package
        let single_package_free = args
            .into_iter()
            .enumerate()
            .filter(move |(index, input_token)| {
                arg_separator_position
                    .is_some_and(|arg_separator_position| index > &arg_separator_position)
                    || input_token != "--single-package"
            })
            .map(|(_, input_token)| input_token);

        (is_single_package, single_package_free)
    }
}

/// Controls for repository provisioning, deliberately separate from task args.
#[derive(UsageArgs, Clone, Debug, Default, PartialEq)]
pub struct SetupArgs {
    /// Report setup without changing the repository or installing tools
    #[usage(long, conflicts = "check")]
    pub plan: bool,
    /// Re-hash installed tools without writing, resolving, or downloading.
    /// Lists dependency steps but does not check them
    #[usage(long, conflicts("force", "update_lock", "no_lock"))]
    pub check: bool,
    /// Re-verify locked tools and reinstall missing or damaged trees
    #[usage(long)]
    pub force: bool,
    /// Require an existing, current turbo.lock (the default in CI)
    #[usage(long, conflicts("no_frozen", "no_lock", "update_lock"))]
    pub frozen: bool,
    /// Allow lock creation or updates, including in CI
    #[usage(long)]
    pub no_frozen: bool,
    /// Use only tools already in the tool store; never make HTTP requests
    #[usage(long)]
    pub offline: bool,
    /// Skip dependency installation
    #[usage(long)]
    pub tools_only: bool,
    /// Provision without writing turbo.lock; overrides CI-inferred frozen mode
    #[usage(long, conflicts = "update_lock")]
    pub no_lock: bool,
    /// Refresh floating requests and provision repository-policy-selected tools
    #[usage(long)]
    pub update_lock: bool,
    /// Stream every dependency installer's output live instead of showing a
    /// spinner
    #[usage(long)]
    pub verbose: bool,
}

/// Defines the subcommandsds for CLI
#[derive(Subcommands, Clone, Debug, PartialEq)]
pub enum Command {
    /// Get the path to the Turbo binary
    Bin,
    /// Get the port assigned to the current microfrontend
    #[usage(name = "get-mfe-port")]
    GetMfePort,
    #[usage(hide = true)]
    Boundaries {
        #[usage(short = 'F', long)]
        filter: Vec<String>,
        #[usage(long, value_enum, default_missing = "prompt", num_args = 0..=1, require_equals = true)]
        ignore: Option<BoundariesIgnore>,
        #[usage(long, requires = "ignore")]
        reason: Option<String>,
    },
    /// Generate the autocompletion script for the specified shell
    Completion { shell: CompletionShell },
    /// EXPERIMENTAL: Print a shell hook that activates managed tools at the
    /// prompt
    ///
    /// Add `eval "$(turbo hook zsh)"` to ~/.zshrc, `eval "$(turbo hook
    /// bash)"` to ~/.bashrc, `turbo hook fish | source` to
    /// ~/.config/fish/config.fish, or `Invoke-Expression (& turbo hook
    /// powershell | Out-String)` to $PROFILE. Inside a repository with root
    /// futureFlags.experimentalSetup, the hook puts the tools `turbo setup`
    /// installed first on PATH and removes them when you leave. It never
    /// installs tools or updates turbo.lock. On native Windows, only
    /// PowerShell is supported.
    Hook {
        shell: HookShell,
        /// Print the shell changes for the current directory
        #[usage(long, hide = true)]
        export: bool,
    },
    /// Runs the Turborepo background daemon
    Daemon {
        /// Set the idle timeout for turbod
        #[usage(long, default_value_t = String::from("4h0m0s"), default = "4h0m0s")]
        idle_time: String,
        /// Path to a custom turbo.json file to watch from --root-turbo-json
        #[usage(long)]
        turbo_json_path: Option<Utf8PathBuf>,
        #[usage(subcommand)]
        command: Option<DaemonCommand>,
    },
    /// Visualize your monorepo's package graph in the browser
    Devtools {
        /// Port for the WebSocket server
        #[usage(long, default_value_t = turborepo_devtools::DEFAULT_PORT, default = "9876")]
        port: u16,
        /// Don't automatically open the browser
        #[usage(long)]
        no_open: bool,
    },
    /// Search the Turborepo documentation
    Docs {
        /// The search query
        query: String,
        /// Override the docs version (minimum: 2.7.5)
        #[usage(long)]
        docs_version: Option<String>,
    },
    /// Generate a new app / package
    #[usage(aliases = ["g", "gen"])]
    Generate {
        #[usage(long, hide = true)]
        tag: Option<String>,
        /// The name of the generator to run
        generator_name: Option<String>,
        /// Generator configuration file
        #[usage(short = 'c', long)]
        config: Option<String>,
        /// The root of your repository (default: directory with root
        /// turbo.json)
        #[usage(short = 'r', long)]
        root: Option<String>,
        /// Answers passed directly to generator
        #[usage(short = 'a', long, num_args = 1..)]
        args: Vec<String>,

        #[usage(subcommand)]
        command: Option<GenerateCommand>,
    },
    /// Enable or disable anonymous telemetry
    Telemetry {
        #[usage(subcommand)]
        command: Option<TelemetryCommand>,
    },
    /// [DEPRECATED] `turbo scan` has been removed. This command will be
    /// fully removed in a future major version.
    #[usage(hide = true)]
    Scan,
    #[usage(hide = true)]
    Config,
    /// List packages in your monorepo.
    Ls {
        /// Show only packages that are affected by changes between
        /// the current branch and `main`
        #[usage(long)]
        affected: bool,
        /// Use the given selector to specify package(s) to act as
        /// entry points. The syntax mirrors pnpm's syntax, and
        /// additional documentation and examples can be found in
        /// turbo's documentation https://turborepo.dev/docs/reference/run#--filter-string
        #[usage(short = 'F', long)]
        filter: Vec<String>,
        /// Get insight into a specific package, such as
        /// its dependencies and tasks
        packages: Vec<String>,
        /// EXPERIMENTAL: Output format
        #[usage(long, value_enum)]
        output: Option<OutputFormat>,
    },
    /// Link your local directory to a Vercel organization and enable remote
    /// caching.
    Link {
        /// Do not create or modify .gitignore (default false)
        #[usage(long)]
        no_gitignore: bool,

        /// The scope, i.e. Vercel team, to which you are linking
        #[usage(long)]
        scope: Option<String>,

        /// Answer yes to all prompts (default false)
        #[usage(long, short)]
        yes: bool,
    },
    /// Login to your Vercel account
    Login {
        #[usage(long = "sso-team")]
        sso_team: Option<String>,
        /// Deprecated, no-op. Previously forced a new login even if a valid
        /// token existed.
        #[usage(long = "force", short = 'f', hide = true)]
        force: bool,
        /// Manually enter token instead of requesting one from the login
        /// service.
        #[usage(long, conflicts = "sso_team")]
        manual: bool,
    },
    /// Logout to your Vercel account
    Logout {
        /// Invalidate the token on the server. Pass `--invalidate=false` to
        /// skip the remote revoke.
        #[usage(long, value_name = "BOOL", default = "true", default_missing = "true", num_args = 0..=1)]
        invalidate: Option<bool>,
    },
    /// Print debugging information
    Info,
    /// Prepare a subset of your monorepo.
    Prune {
        /// DEPRECATED: Use positional arguments instead
        /// (e.g. `turbo prune web`)
        #[usage(hide = true, long)]
        scope: Option<Vec<String>>,
        /// Workspaces that should be included in the subset
        #[usage(required_unless("scope"), conflicts("scope"), value_name = "SCOPE")]
        scope_arg: Option<Vec<String>>,
        #[usage(long)]
        docker: bool,
        /// Exclude in-workspace devDependencies when selecting packages to
        /// include
        #[usage(long)]
        production: bool,
        #[usage(long = "out-dir", default_value_t = String::from(prune::DEFAULT_OUTPUT_DIR), default = "out")]
        output_dir: String,
        /// Respect `.gitignore` when copying files to <OUT-DIR>
        #[usage(long, default_missing = "true", num_args = 0..=1, require_equals = true)]
        use_gitignore: Option<bool>,
    },

    /// EXPERIMENTAL: Provision repository tools and dependencies (not yet
    /// implemented)
    ///
    /// Requires root futureFlags.experimentalSetup. Never runs tasks.
    ///
    /// Setup installs tools into one tool store per user: $TURBO_TOOL_STORE if
    /// set, else turborepo/tools in the local data directory. That directory
    /// is $XDG_DATA_HOME or ~/.local/share on Linux and macOS, and
    /// %LOCALAPPDATA% on Windows. Setup installs a tool
    /// once, however many repositories select it in turbo.lock. The store also
    /// holds each repository's setup record.
    ///
    /// For editors and scripts, setup links .turbo/bin to the repository's
    /// managed tools. The path stays the same when setup changes the tools. On
    /// Windows, setup skips the link when the user cannot create symbolic
    /// links. 'turbo exec --print-env' prints the same environment.
    ///
    /// In CI, cache only the tool store's trees directory, keyed on turbo.lock.
    /// Use a trusted cache: each tree includes its own integrity seal. On
    /// Windows, run 'turbo setup --tools-only --plan --frozen' before restoring
    /// trees so they inherit the store's private permissions. After restoring,
    /// 'turbo setup --tools-only --force' re-hashes trees and rebuilds missing
    /// environments and links.
    Setup {
        #[usage(flatten)]
        setup_args: SetupArgs,
    },

    /// EXPERIMENTAL: Run a command with the repository's managed tools (not
    /// yet implemented)
    ///
    /// Requires root futureFlags.experimentalSetup. Pass the command after
    /// '--'; turbo does not interpret its arguments. Never installs tools,
    /// updates turbo.lock, or runs tasks.
    ///
    /// With --print-env, turbo exec prints the managed environment for
    /// editors, direnv, and scripts instead of running a command.
    Exec {
        /// Print the managed environment instead of running a command
        #[usage(long, value_enum, require_equals = true, value_name = "FORMAT")]
        print_env: Option<PrintEnv>,
        /// The program to run and its arguments
        #[usage(
            value_name = "COMMAND",
            double_dash = "required",
            required_unless("print_env"),
            conflicts("print_env")
        )]
        command: Vec<OsString>,
    },

    /// Run tasks across projects in your monorepo
    ///
    /// By default, turbo executes tasks in topological order (i.e.
    /// dependencies first) and then caches the results. Re-running commands for
    /// tasks already in the cache will skip re-execution and immediately move
    /// artifacts from the cache into the correct output folders (as if the task
    /// occurred again).
    ///
    /// Arguments passed after '--' will be passed through to the named tasks.
    Run {
        #[usage(flatten)]
        run_args: RunArgs,
        #[usage(flatten)]
        execution_args: ExecutionArgs,
    },
    /// Query your monorepo using GraphQL. If no query is provided, spins up a
    /// GraphQL server with GraphiQL.
    Query {
        #[usage(subcommand)]
        subcommand: Option<QuerySubcommand>,
        /// Pass variables to the query via a JSON file
        #[usage(short = 'V', long, requires = "query")]
        variables: Option<Utf8PathBuf>,
        #[usage(long, conflicts = "query")]
        schema: bool,
        /// The query to run, either a file path or a query string
        query: Option<String>,
    },
    Watch {
        #[usage(flatten)]
        execution_args: ExecutionArgs,
        /// EXPERIMENTAL: Write to cache in watch mode.
        #[usage(long)]
        experimental_write_cache: bool,
    },
    /// EXPERIMENTAL: Select the tests that a change can affect
    ///
    /// Requires TURBO_EXPERIMENTAL_TRACE=1. Not supported on Windows yet.
    #[usage(hide = true)]
    Trace {
        #[usage(subcommand)]
        command: Option<TraceCommand>,
    },
    /// Unlink the current directory from your Vercel organization and disable
    /// Remote Caching
    Unlink,
}

/// How `turbo exec --print-env` prints the managed environment.
#[derive(Copy, Clone, Debug, ValueEnum, Serialize, Eq, PartialEq)]
pub enum PrintEnv {
    /// A stable path to the repository's managed bin directory, or the current
    /// environment's bin directory, which changes with the tools, where setup
    /// could not link it
    Bin,
    /// POSIX shell `export` statements
    Sh,
    /// fish `set -gx` statements
    Fish,
    /// PowerShell `$env:` assignments
    Pwsh,
    /// A JSON object of the variables `turbo exec` sets
    Json,
}

#[derive(Copy, Clone, Debug, Default, ValueEnum, Serialize, Eq, PartialEq)]
pub enum BoundariesIgnore {
    /// Adds a `@boundaries-ignore` comment everywhere possible
    All,
    /// Prompts user if they want to add `@boundaries-ignore` comment
    #[default]
    Prompt,
}

#[derive(UsageArgs, Clone, Debug, Default, Serialize, PartialEq)]
pub struct GenerateWorkspaceArgs {
    /// Name for the new workspace
    #[usage(short = 'n', long)]
    pub name: Option<String>,
    /// Generate an empty workspace
    #[usage(short = 'b', long, conflicts = "copy")]
    pub empty: bool,
    /// Generate a workspace using an existing workspace as a template. Can be
    /// the name of a local workspace within your monorepo, or a fully
    /// qualified GitHub URL with any branch and/or subdirectory
    #[usage(short = 'c', long, conflicts = "empty", num_args = 0..=1, default_missing = "")]
    pub copy: Option<String>,
    /// Where the new workspace should be created
    #[usage(short = 'd', long)]
    pub destination: Option<String>,
    /// The type of workspace to create
    #[usage(short = 't', long)]
    pub r#type: Option<String>,
    /// The root of your repository (default: directory with root turbo.json)
    #[usage(short = 'r', long)]
    pub root: Option<String>,
    /// In a rare case, your GitHub URL might contain a branch name with a slash
    /// (e.g. bug/fix-1) and the path to the example (e.g. foo/bar). In this
    /// case, you must specify the path to the example separately:
    /// --example-path foo/bar
    #[usage(short = 'p', long)]
    pub example_path: Option<String>,
    /// Do not filter available dependencies by the workspace type
    #[usage(long)]
    pub show_all_dependencies: bool,
}

#[derive(UsageArgs, Clone, Debug, Default, PartialEq, Serialize)]
pub struct GeneratorCustomArgs {
    /// The name of the generator to run
    pub(super) generator_name: Option<String>,
    /// Generator configuration file
    #[usage(short = 'c', long)]
    pub(super) config: Option<String>,
    /// The root of your repository (default: directory with root
    /// turbo.json)
    #[usage(short = 'r', long)]
    pub(super) root: Option<String>,
    /// Answers passed directly to generator
    #[usage(short = 'a', long, delimiter = ' ', num_args = 1..)]
    pub(super) args: Vec<String>,
}

#[derive(Subcommands, Clone, Debug, PartialEq)]
pub enum GenerateCommand {
    /// Add a new package or app to your project
    #[usage(name = "workspace", alias = "w")]
    Workspace(GenerateWorkspaceArgs),
    #[usage(name = "run", alias = "r")]
    Run(GeneratorCustomArgs),
}

#[derive(Subcommands, Clone, Debug, PartialEq)]
pub enum QuerySubcommand {
    /// Check which packages or tasks are affected by changes between two git
    /// refs
    Affected(AffectedArgs),
    /// List packages in your monorepo (shorthand for a packages query)
    Ls(LsArgs),
}

#[derive(UsageArgs, Clone, Debug, PartialEq)]
pub struct LsArgs {
    /// Show only packages that are affected by changes between
    /// the current branch and `main`
    #[usage(long)]
    pub affected: bool,
    /// Use the given selector to specify package(s) to act as
    /// entry points. The syntax mirrors pnpm's syntax, and
    /// additional documentation and examples can be found in
    /// turbo's documentation https://turborepo.dev/docs/reference/run#--filter-string
    #[usage(short = 'F', long)]
    pub filter: Vec<String>,
    /// Get insight into a specific package, such as
    /// its dependencies and tasks
    pub packages: Vec<String>,
    /// Output format
    #[usage(long, value_enum)]
    pub output: Option<OutputFormat>,
}

#[derive(Subcommands, Clone, Debug, PartialEq)]
pub enum TraceCommand {
    /// List the tests that the changes between two git refs, or the given
    /// files, can affect
    Affected(TraceAffectedArgs),
    /// Explain why a change selects a test: what changed, the code that
    /// makes it matter and each step to the test
    Why(TraceWhyArgs),
    /// Report the code the trace cannot analyze statically, and the
    /// assumptions it makes
    Lint {
        /// Output the findings as JSON
        #[usage(long)]
        json: bool,
    },
}

#[derive(UsageArgs, Clone, Debug, Default, PartialEq)]
pub struct TraceWhyArgs {
    /// The test file
    pub test: Option<String>,
    /// A file to take as the only change (default: the changes that
    /// `turbo trace affected` reads)
    pub file: Option<String>,
    /// Base git ref for comparison, as for `turbo trace affected`
    #[usage(long, conflicts = "changed")]
    pub base: Option<String>,
    /// Head git ref for comparison, as for `turbo trace affected`
    #[usage(long, conflicts = "changed")]
    pub head: Option<String>,
    /// Use these files as the changes instead of reading them from git
    #[usage(long, value_name = "FILE", num_args = 1..)]
    pub changed: Vec<String>,
    /// Only tests of these frameworks: jest, vitest, gotest, cargo-test or
    /// all (default: all)
    #[usage(long, value_name = "FRAMEWORK", num_args = 1..)]
    pub tests: Vec<String>,
    /// Make no assumptions: every uncertainty selects
    #[usage(long)]
    pub strict: bool,
    /// Instead of one test, rank the code constructs that select the tests
    /// of the change by the number of tests each selects
    #[usage(long)]
    pub summary: bool,
    /// With --summary: list this many constructs (0: all)
    #[usage(long, value_name = "N", default_value_t = 20, default = "20")]
    pub top: usize,
    /// Output the explanation as JSON
    #[usage(long)]
    pub json: bool,
}

#[derive(UsageArgs, Clone, Debug, Default, PartialEq)]
pub struct TraceAffectedArgs {
    /// Base git ref for comparison (default: TURBO_SCM_BASE, else the merge
    /// base with `main`)
    #[usage(long, conflicts = "changed")]
    pub base: Option<String>,
    /// Head git ref for comparison (default: TURBO_SCM_HEAD, else the working
    /// tree, uncommitted and untracked files included)
    #[usage(long, conflicts = "changed")]
    pub head: Option<String>,
    /// Show only the tests of the packages this selector matches. The
    /// selection itself always considers the whole repository
    #[usage(short = 'F', long)]
    pub filter: Vec<String>,
    /// Use these files as the changes instead of reading them from git.
    /// A file that exists counts as modified, one that does not as deleted
    #[usage(long, value_name = "FILE", num_args = 1..)]
    pub changed: Vec<String>,
    /// Only tests of these frameworks: jest, vitest, node-test, gotest,
    /// cargo-test or all (default: all)
    #[usage(long, value_name = "FRAMEWORK", num_args = 1..)]
    pub tests: Vec<String>,
    /// Make no assumptions: every uncertainty selects
    #[usage(long)]
    pub strict: bool,
    /// Explain why each of these tests is or is not selected, instead of
    /// listing the selection
    #[usage(long, value_name = "TEST", num_args = 1.., conflicts("json", "for_runners", "exit_code"))]
    pub explain: Vec<String>,
    /// Output the selection as JSON
    #[usage(long)]
    pub json: bool,
    /// Output the selection as a JSON document for test runner plugins
    /// (`TURBO_TRACE_SELECTION`)
    #[usage(long, conflicts = "json")]
    pub for_runners: bool,
    /// Exit with code 1 when a test is selected, 0 when none is, or 2 on
    /// errors. Useful for CI gating
    #[usage(long)]
    pub exit_code: bool,
    /// Override the filesystem cache directory, where the graph of a commit
    /// is fetched from and, in CI, put
    #[usage(long)]
    pub cache_dir: Option<NonEmptyPath>,
    /// Set the cache behavior for the graph, as `turbo run --cache` does for
    /// task outputs (for example `local:r,remote:rw`)
    #[usage(long)]
    pub cache: Option<String>,
}

#[derive(UsageArgs, Clone, Debug, PartialEq)]
pub struct AffectedArgs {
    /// Return affected packages instead of tasks. Optionally filter by name.
    /// When combined with --tasks, returns affected tasks that match both
    /// the task name and package filters.
    #[usage(long, num_args = 0.., default_missing = "")]
    pub packages: Option<Vec<String>>,
    /// Filter to specific task names (e.g. build, test).
    /// When combined with --packages, returns affected tasks that match both
    /// the task name and package filters.
    #[usage(long, num_args = 0.., default_missing = "")]
    pub tasks: Option<Vec<String>>,
    /// Base git ref for comparison
    #[usage(long)]
    pub base: Option<String>,
    /// Head git ref for comparison
    #[usage(long)]
    pub head: Option<String>,
    /// Exit with code 1 when affected packages or tasks are found, 0 when
    /// none are found, or 2 on errors. Useful for CI gating. We recommend
    /// parsing the JSON output directly for more flexibility.
    #[usage(long)]
    pub exit_code: bool,
}

/// Arguments used in run and watch
#[derive(UsageArgs, Clone, Debug, Default, PartialEq)]
#[usage(args_override_self = false, group("scope-filter-group", multiple))]
pub struct ExecutionArgs {
    /// Override the filesystem cache directory.
    #[usage(long)]
    pub cache_dir: Option<NonEmptyPath>,
    /// Limit the concurrency of task execution. Use 1 for serial (i.e.
    /// one-at-a-time) execution.
    #[usage(long)]
    pub concurrency: Option<String>,
    /// Specify how task execution should proceed when an error occurs.
    /// Use "never" to cancel all tasks. Use "dependencies-successful" to
    /// continue running tasks whose dependencies have succeeded. Use "always"
    /// to continue running all tasks, even those whose dependencies have
    /// failed.
    #[usage(long = "continue", value_name = "CONTINUE", num_args = 0..=1, default = "never", default_missing = "always", require_equals = true)]
    pub continue_execution: ContinueModeArg,
    /// Run turbo in single-package mode
    #[usage(long)]
    pub single_package: bool,
    /// Specify whether or not to do framework inference for tasks
    #[usage(long, value_name = "BOOL", default = "true", default_missing = "true", num_args = 0..=1)]
    pub framework_inference: Option<bool>,
    /// Specify glob of global filesystem dependencies to be hashed. Useful
    /// for .env and files
    #[usage(long = "global-deps")]
    pub global_deps: Vec<String>,
    /// Environment variable mode.
    /// Use "loose" to pass the entire existing environment.
    /// Use "strict" to use an allowlist specified in turbo.json.
    #[usage(long = "env-mode", num_args = 0..=1, default_missing = "strict")]
    pub env_mode: Option<EnvModeArg>,
    /// Use the given selector to specify package(s) to act as
    /// entry points. The syntax mirrors pnpm's syntax, and
    /// additional documentation and examples can be found in
    /// turbo's documentation https://turborepo.dev/docs/reference/run#--filter-string
    #[usage(short = 'F', long, group = "scope-filter-group")]
    pub filter: Vec<String>,

    /// Filter to only packages that are affected by changes between
    /// the current branch and `main`
    #[usage(long, group = "scope-filter-group")]
    pub affected: bool,

    /// Set type of process output logging. Use "full" to show
    /// all output. Use "hash-only" to show only turbo-computed
    /// task hashes. Use "new-only" to show only new output with
    /// only hashes for cached tasks. Use "none" to hide process
    /// output. (default full)
    #[usage(long)]
    pub output_logs: Option<OutputLogsModeArg>,
    /// Set type of task output order. Use "stream" to show
    /// output as soon as it is available. Use "grouped" to
    /// show output when a command has finished execution. Use "auto" to let
    /// turbo decide based on its own heuristics. (default auto)
    #[usage(long)]
    pub log_order: Option<LogOrderArg>,
    /// Output machine-readable NDJSON to stdout instead of human-readable
    /// text. Disables the TUI and forces stream mode.
    #[usage(long)]
    pub json: bool,
    /// Write structured JSON logs to a file. If no path is given, writes to
    /// `.turbo/logs/<epoch_millis>.json`.
    #[usage(long)]
    pub log_file: Option<Option<String>>,
    /// Only executes the tasks specified, does not execute parent tasks.
    #[usage(long)]
    pub only: bool,
    #[usage(long, hide = true)]
    pub pkg_inference_root: Option<String>,
    /// Use "none" to remove prefixes from task logs. Use "task" to get task id
    /// prefixing. Use "auto" to let turbo decide how to prefix the logs
    /// based on the execution environment. In most cases this will be the same
    /// as "task". Note that tasks running in parallel interleave their
    /// logs, so removing prefixes can make it difficult to associate logs
    /// with tasks. Use --log-order=grouped to prevent interleaving. (default
    /// auto)
    #[usage(long, default_value_t = LogPrefixArg::Auto, default = "auto")]
    pub log_prefix: LogPrefixArg,
    // NOTE: The following two are hidden because the generated help displays them incorrectly:
    // > Usage: turbo [OPTIONS] [TASKS]... [-- <FORWARDED_ARGS>...] [COMMAND]
    #[usage(hide = true)]
    pub tasks: Vec<String>,
    #[usage(double_dash = "required", hide = true)]
    pub pass_through_args: Vec<String>,
}

impl From<&ExecutionArgs> for ExecutionSelector {
    fn from(args: &ExecutionArgs) -> Self {
        Self {
            output_logs: args.output_logs.map(Into::into),
            log_prefix: args.log_prefix.into(),
            json: args.json,
            log_file: args.log_file.clone(),
            tasks: args.tasks.clone(),
            framework_inference: args.framework_inference,
            continue_execution: args.continue_execution.into(),
            pass_through_args: args.pass_through_args.clone(),
            only: args.only,
            single_package: args.single_package,
            affected: args.affected,
            global_deps: args.global_deps.clone(),
            pkg_inference_root: args.pkg_inference_root.clone(),
            filter: args.filter.clone(),
        }
    }
}

#[derive(UsageArgs, Clone, Debug, PartialEq)]
#[usage(args_override_self = false, group("daemon-group"))]
pub struct RunArgs {
    /// Set the cache behavior for this run. Pass a list of comma-separated key,
    /// value pairs to enable reading and writing to either the local or
    /// remote cache.
    #[usage(long, conflicts = &["force", "remote_only", "remote_cache_read_only", "no_cache"])]
    pub cache: Option<String>,
    /// Ignore the existing cache (to force execution). Equivalent to
    /// `--cache=local:w,remote:w`
    #[usage(long, default_missing = "true")]
    pub force: Option<Option<bool>>,
    /// Ignore the local filesystem cache for all tasks. Only
    /// allow reading and caching artifacts using the remote cache.
    /// Equivalent to `--cache=remote:rw`
    #[usage(long, default_missing = "true")]
    pub remote_only: Option<Option<bool>>,
    /// Treat remote cache as read only. Equivalent to
    /// `--cache=remote:r;local:rw`
    #[usage(long, default_missing = "true")]
    pub remote_cache_read_only: Option<Option<bool>>,
    /// Avoid saving task results to the cache. Useful for development/watch
    /// tasks. Equivalent to `--cache=local:r,remote:r`
    #[usage(long)]
    pub no_cache: bool,

    /// Set the number of concurrent cache operations (default 10)
    #[usage(long, default_value_t = DEFAULT_CACHE_WORKERS, default = "10")]
    pub cache_workers: u32,
    #[usage(alias = "dry", long = "dry-run", num_args = 0..=1, default_missing = "text")]
    pub dry_run: Option<DryRunModeArg>,
    /// Generate a graph of the task execution and output to a file when a
    /// filename is specified (.svg, .html, .mermaid, .dot). Outputs dot graph
    /// to stdout when no filename is provided.
    /// [DEPRECATED formats: .png, .jpg, .pdf, .json -- will be removed in 3.0]
    #[usage(long, num_args = 0..=1, default_missing = "")]
    pub graph: Option<GraphOutput>,
    // Explicit negation flags such as --daemon and --no-daemon remain separate
    // so we need to use a group to enforce that only one of them is set.
    // -----------------------
    /// [DEPRECATED] The daemon is no longer used for `turbo run`.
    /// This flag will be removed in version 3.0.
    #[usage(long, group = "daemon-group")]
    pub daemon: bool,

    /// [DEPRECATED] The daemon is no longer used for `turbo run`.
    /// This flag will be removed in version 3.0.
    #[usage(long, group = "daemon-group")]
    pub no_daemon: bool,

    /// File to write turbo's performance profile output into.
    /// You can load the file up in chrome://tracing to see
    /// which parts of your build were slow.
    #[usage(long, num_args = 0..=1, default_missing = "", conflicts = "anon_profile")]
    pub profile: Option<String>,
    /// File to write turbo's performance profile output into.
    /// All identifying data omitted from the profile.
    #[usage(long, num_args = 0..=1, default_missing = "", conflicts = "profile")]
    pub anon_profile: Option<String>,
    /// Generate a summary of the turbo run
    #[usage(long, default_missing = "true")]
    pub summarize: Option<Option<bool>>,

    /// [DEPRECATED] Execute all tasks in parallel. Use task configuration
    /// (`persistent`, `with`) instead.
    #[usage(long)]
    pub parallel: bool,
}

impl Default for RunArgs {
    fn default() -> Self {
        Self {
            remote_only: None,
            cache: None,
            force: None,
            cache_workers: DEFAULT_CACHE_WORKERS,
            dry_run: None,
            graph: None,
            no_cache: false,
            daemon: false,
            no_daemon: false,
            profile: None,
            anon_profile: None,
            remote_cache_read_only: None,
            summarize: None,
            parallel: false,
        }
    }
}

impl From<&RunArgs> for RunSelector {
    fn from(args: &RunArgs) -> Self {
        Self {
            graph: args.graph.as_deref().map(ToOwned::to_owned),
            parallel: args.parallel,
            profile: args.profile.clone(),
            dry_run: args.dry_run.map(Into::into),
            no_cache: args.no_cache,
            cache_workers: args.cache_workers,
        }
    }
}

impl RunArgs {
    pub fn remote_only(&self) -> Option<bool> {
        let remote_only = self.remote_only?;
        Some(remote_only.unwrap_or(true))
    }

    /// Some(true) means force the daemon
    /// Some(false) means force no daemon
    /// None means use the default detection
    pub fn daemon(&self) -> Option<bool> {
        match (self.daemon, self.no_daemon) {
            (true, false) => Some(true),
            (false, true) => Some(false),
            (false, false) => None,
            (true, true) => unreachable!(), // guaranteed by mutually exclusive `ArgGroup`
        }
    }

    pub fn profile_file_and_include_args(&self) -> Option<(String, bool)> {
        let resolve = |file: &str| -> String {
            if file.is_empty() {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |duration| duration.as_millis());
                format!("profile.{now}")
            } else {
                file.to_string()
            }
        };

        match (self.profile.as_deref(), self.anon_profile.as_deref()) {
            (Some(file), None) => Some((resolve(file), true)),
            (None, Some(file)) => Some((resolve(file), false)),
            (Some(_), Some(_)) => unreachable!(),
            (None, None) => None,
        }
    }

    pub fn remote_cache_read_only(&self) -> Option<bool> {
        let remote_cache_read_only = self.remote_cache_read_only?;
        Some(remote_cache_read_only.unwrap_or(true))
    }

    pub fn summarize(&self) -> Option<bool> {
        let summarize = self.summarize?;
        Some(summarize.unwrap_or(true))
    }

    pub fn track(&self, telemetry: &CommandEventBuilder) {
        // default to true
        track_usage!(telemetry, self.no_cache, |val| val);
        track_usage!(telemetry, self.remote_only().unwrap_or_default(), |val| val);
        track_usage!(telemetry, &self.force, Option::is_some);
        track_usage!(telemetry, self.daemon, |val| val);
        track_usage!(telemetry, self.no_daemon, |val| val);
        track_usage!(telemetry, self.parallel, |val| val);
        track_usage!(
            telemetry,
            self.remote_cache_read_only().unwrap_or_default(),
            |val| val
        );

        // default to None
        track_usage!(telemetry, &self.profile, Option::is_some);
        track_usage!(telemetry, &self.anon_profile, Option::is_some);
        track_usage!(telemetry, &self.summarize, Option::is_some);

        // track values
        if let Some(dry_run) = &self.dry_run {
            telemetry.track_arg_value("dry-run", dry_run, EventType::NonSensitive);
        }

        if self.cache_workers != DEFAULT_CACHE_WORKERS {
            telemetry.track_arg_value("cache-workers", self.cache_workers, EventType::NonSensitive);
        }

        if let Some(graph) = &self.graph {
            // track the extension used only
            let extension = Utf8Path::new(graph).extension().unwrap_or("stdout");
            telemetry.track_arg_value("graph", extension, EventType::NonSensitive);
        }
    }
}
