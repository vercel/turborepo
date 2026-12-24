//! Shim module for turborepo-cli.
//!
//! This module provides the integration between the `turborepo-shim` crate and
//! `turborepo-cli`. It implements the traits required by the shim.

use std::sync::Arc;

use miette::Diagnostic;
use thiserror::Error;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_repository::inference::RepoState;
use turborepo_shim::{
    ChildSpawner, ConfigProvider, Handoff, ShimArgs, ShimConfigurationOptions, ShimResult,
    ShimRuntime, TurboRunner, VersionProvider,
};
use turborepo_style::ColorConfig;
use turborepo_tracing::TurboSubscriber;

use crate::{cli, env::Env, get_version, invocation::Invocation};

/// Errors that can occur during shim execution.
#[derive(Debug, Error, Diagnostic)]
pub enum Error {
    /// Error from the shim runtime
    #[error(transparent)]
    #[diagnostic(transparent)]
    Shim(#[from] turborepo_shim::Error),

    /// Error from the CLI
    #[error(transparent)]
    #[diagnostic(transparent)]
    Cli(#[from] cli::Error),
}

/// Implementation of `TurboRunner` that calls into `turborepo-cli`'s CLI.
struct TurboCliRunner<'a> {
    subscriber: &'a TurboSubscriber,
    query_server: Option<Arc<dyn turborepo_query_api::QueryServer>>,
    env: &'a Env,
    invocation: Invocation<'a>,
}

impl<'a> TurboCliRunner<'a> {
    fn new(
        subscriber: &'a TurboSubscriber,
        query_server: Option<Arc<dyn turborepo_query_api::QueryServer>>,
        env: &'a Env,
        invocation: Invocation<'a>,
    ) -> Self {
        Self {
            subscriber,
            query_server,
            env,
            invocation,
        }
    }
}

impl TurboRunner for TurboCliRunner<'_> {
    type Error = cli::Error;

    fn is_global_command(&self) -> bool {
        self.invocation.is_global_command()
    }

    fn managed_run_requirement(
        &self,
        root: &AbsoluteSystemPath,
        ui: ColorConfig,
    ) -> Result<Option<turborepo_shim::capabilities::Requirement>, Self::Error> {
        // Without a root lock, or a `turbo setup --no-lock` selection in its
        // place, the repository is unmanaged: keep existing routing, including
        // a local CLI's own argument diagnostics. Unreadable inventory is left
        // to managed selection to report.
        let lock = std::fs::symlink_metadata(root.join_component("turbo.lock").as_std_path());
        if lock.is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            && crate::commands::setup::trust::records_clone_local(root.as_std_path(), None)
                .is_ok_and(|selected| !selected)
        {
            return Ok(None);
        }
        let words = self.invocation.args().to_vec();
        let args = match managed_run_args(words.clone()) {
            Ok(Some(args)) => args,
            Ok(None) => return Ok(None),
            Err(_) => {
                // Never hand unparseable arguments to an unvalidated local CLI.
                // Args::new reports them exactly like the normal CLI, then exits.
                cli::Args::new(words);
                unreachable!("Args::new exits for arguments that fail to parse");
            }
        };
        let discovers = discovers_only(args.command.as_ref());
        let base =
            crate::commands::CommandBase::new(args, root.to_owned(), get_version(), ui, self.env)?;
        // Without a probe that needs a managed tool, routing is unchanged.
        if discovers && !crate::commands::managed::discovery_probes_tools(&base.opts.future_flags) {
            return Ok(None);
        }
        crate::commands::managed::requirement(&base).map_err(Into::into)
    }

    fn run(
        &self,
        handoff: &Handoff,
        repo_state: Option<RepoState>,
        ui: ColorConfig,
    ) -> Result<i32, Self::Error> {
        cli::run(
            handoff,
            repo_state,
            self.subscriber,
            ui,
            self.query_server.clone(),
            self.env,
            self.invocation.clone(),
        )
    }
}

/// Preserve Args::new's informational exits before inspecting managed setup.
/// A forwarded task argument after `--` is not a CLI help request. The words
/// are classified as `Args::new` classifies them: with the `turbo trace` gate
/// off, `turbo trace ...` is `turbo run trace ...` and needs a managed run's
/// authorization like any run.
fn managed_run_args(words: Vec<std::ffi::OsString>) -> Result<Option<cli::Args>, cli::ParseError> {
    let words = cli::Args::trace_is_a_task_without_the_gate(words);
    if words.len() <= 1
        || words
            .iter()
            .take_while(|word| *word != "--")
            .any(|word| matches!(word.to_str(), Some("-h" | "--help")))
    {
        return Ok(None);
    }
    let args = cli::Args::parse_args(words)?;
    let guarded = discovers_only(args.command.as_ref())
        || matches!(
            args.command,
            Some(
                cli::Command::Run { .. }
                    | cli::Command::Exec { .. }
                    | cli::Command::Watch { .. }
                    | cli::Command::Query { .. }
            )
        );
    Ok((!args.version && guarded).then_some(args))
}

fn discovers_only(command: Option<&cli::Command>) -> bool {
    match command {
        Some(
            cli::Command::Ls { .. }
            | cli::Command::Boundaries { .. }
            | cli::Command::Devtools { .. }
            | cli::Command::Query {
                subcommand: Some(cli::QuerySubcommand::Ls(_)),
                ..
            },
        ) => true,
        Some(cli::Command::Trace { .. }) => crate::commands::trace::enabled(),
        _ => false,
    }
}

/// Implementation of `ConfigProvider` that uses `turborepo-cli`'s configuration
/// system.
struct TurboConfigProvider<'a> {
    env: &'a Env,
}

impl ConfigProvider for TurboConfigProvider<'_> {
    fn get_config(
        &self,
        root: &AbsoluteSystemPath,
        root_turbo_json: Option<&AbsoluteSystemPathBuf>,
    ) -> ShimConfigurationOptions {
        // When the full config pipeline succeeds, its value is authoritative —
        // higher-priority sources such as environment variables are already
        // folded in.  Only fall back to reading turbo.json directly when the
        // pipeline itself errors (e.g. malformed global config or auth files),
        // which can cause it to abort before reaching the turbo.json source.
        // Falling back unconditionally would allow turbo.json to override a
        // higher-priority source like `TURBO_NO_UPDATE_NOTIFIER=0`.
        let no_update_notifier = match crate::cli::configuration_inputs(self.env).and_then(
            |(environment, file_inputs)| {
                crate::config::resolve_configuration_for_shim(
                    root,
                    root_turbo_json,
                    environment,
                    file_inputs,
                )
            },
        ) {
            Ok(config) => config.no_update_notifier(),
            Err(e) => {
                tracing::debug!("Failed to resolve configuration for shim: {e}");
                read_no_update_notifier_from_turbo_json(root, root_turbo_json)
            }
        };

        ShimConfigurationOptions::new(Some(no_update_notifier))
    }
}

/// Reads `noUpdateNotifier` directly from turbo.json as a fallback.
///
/// Called only when the full configuration pipeline errors — for example,
/// a malformed global config or auth file can abort the pipeline before
/// turbo.json is ever processed. In that case we parse turbo.json in
/// isolation so the update-notifier flag is still honoured.
///
/// Because this bypasses the pipeline, higher-priority sources (env vars,
/// CLI flags) are not consulted. This is acceptable because the fallback
/// only fires when the pipeline is broken, and a wrong update-notification
/// preference is low-severity.
fn read_no_update_notifier_from_turbo_json(
    root: &AbsoluteSystemPath,
    root_turbo_json: Option<&AbsoluteSystemPathBuf>,
) -> bool {
    let turbo_json_path = root_turbo_json.cloned().or_else(|| {
        turborepo_config::resolve_turbo_config_path(root)
            .map_err(|e| {
                tracing::debug!("Failed to resolve turbo config path in fallback: {e}");
                e
            })
            .ok()
    });

    let Some(path) = turbo_json_path else {
        return false;
    };

    match turborepo_turbo_json::RootConfig::read(root, &path) {
        Ok(Some(config)) => config
            .raw
            .no_update_notifier
            .as_ref()
            .map(|v| *v.as_inner())
            .unwrap_or(false),
        Ok(None) => false,
        Err(e) => {
            tracing::debug!("Failed to read {path} for noUpdateNotifier fallback: {e}");
            false
        }
    }
}

/// Implementation of `VersionProvider` that returns the current turbo version.
struct TurboVersionProvider;

impl VersionProvider for TurboVersionProvider {
    fn get_version(&self) -> &'static str {
        get_version()
    }
}

/// Hands off to another turbo (a repository's local CLI) so that killing this
/// turbo kills it and everything it started: on Unix this process becomes it,
/// and on Windows it runs in a kill-on-close job object.
struct TurboChildSpawner;

impl ChildSpawner for TurboChildSpawner {
    fn hand_off(
        &self,
        command: std::process::Command,
    ) -> std::io::Result<std::process::ExitStatus> {
        turborepo_process::hand_off(command)
    }
}

/// Main entry point for the shim.
///
/// This function creates the runtime with all the necessary implementations
/// and calls into the `turborepo-shim` crate to execute the appropriate turbo
/// binary.
///
/// The execution flow matches the original shim behavior exactly:
/// 1. Build the startup arguments from the scanned command line
/// 2. Create TurboSubscriber with verbosity and color config
/// 3. Create runtime with trait implementations
/// 4. Execute shim logic (miette hook setup, repo inference, turbo execution)
///
/// The config-directory overrides are resolved and applied once inside
/// `turborepo_shim::run_with_args`, which carries the resolved value in its
/// handoff instead of normalizing the environment here.
pub fn run(
    query_server: Option<Arc<dyn turborepo_query_api::QueryServer>>,
    env: &Env,
    invocation: Invocation<'_>,
) -> Result<i32, Error> {
    // The startup arguments come from the one scan of the command line, so
    // verbosity and color are read from the same grammar the CLI parses with.
    let invocation_dir = AbsoluteSystemPathBuf::cwd().map_err(turborepo_shim::Error::from)?;
    let args = ShimArgs::new(
        invocation_dir,
        invocation.globals(),
        invocation.words(),
        invocation.tail(),
    )
    .map_err(turborepo_shim::Error::from)?;

    // Setup and the shell hook must not write profiles, even for help or
    // rejected task-only flags.
    let is_global = invocation.is_global_command();
    #[cfg(feature = "heap-dhat")]
    if !is_global && let Some(heap_profile_file) = args.heap_profile_file() {
        crate::heap_profile::start_global(heap_profile_file);
    }

    #[cfg(not(feature = "heap-dhat"))]
    if !is_global && args.heap_profile_file().is_some() {
        turborepo_stdio::stderrln!(
            "turbo: --heap requires a binary built with the heap-dhat feature"
        );
    }

    let color_config = args.color_config();
    let subscriber = TurboSubscriber::new_with_verbosity(args.verbosity, &color_config);

    // Enable chrome tracing as early as possible so that repo inference,
    // config resolution, and CLI parsing are all captured in profiles.
    if !is_global && let Some((ref file_path, include_args)) = args.profile_file_and_include_args()
    {
        let _ = subscriber.enable_chrome_tracing(file_path, include_args);
    }

    let _span = tracing::info_span!("shim_run").entered();

    // Create the runtime with all implementations
    let runtime = ShimRuntime::new(
        TurboCliRunner::new(&subscriber, query_server, env, invocation),
        TurboConfigProvider { env },
        TurboChildSpawner,
        TurboVersionProvider,
    );

    // Run the shim with pre-parsed args (avoids double parsing)
    let shim_result = turborepo_shim::run_with_args(&runtime, args);
    match shim_result {
        ShimResult::Ok(code) => Ok(code),
        ShimResult::ShimError(e) => Err(Error::Shim(e)),
        ShimResult::CliError(e) => Err(Error::Cli(e)),
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;
    use test_case::test_case;
    use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
    use turborepo_shim::ShimArgs;

    use super::{discovers_only, managed_run_args, read_no_update_notifier_from_turbo_json};
    use crate::invocation::Invocation;

    fn words(args: &[&str]) -> Vec<std::ffi::OsString> {
        args.iter().map(std::ffi::OsString::from).collect()
    }

    #[test]
    fn managed_preflight_leaves_help_and_version_to_normal_cli_parsing() {
        for args in [
            vec!["turbo"],
            vec!["turbo", "--help"],
            vec!["turbo", "run", "--help"],
            vec!["turbo", "run", "build", "-h"],
            vec!["turbo", "--version"],
            vec!["turbo", "run", "build", "--version"],
        ] {
            assert!(
                managed_run_args(words(&args)).unwrap().is_none(),
                "{args:?}"
            );
        }
    }

    #[test]
    fn managed_preflight_does_not_treat_forwarded_help_as_an_info_exit() {
        let args = managed_run_args(words(&["turbo", "run", "build", "--", "--help"]))
            .unwrap()
            .unwrap();
        assert_eq!(args.execution_args().unwrap().pass_through_args, ["--help"]);
    }

    #[test]
    fn managed_preflight_retains_errors_and_excludes_other_commands() {
        assert!(managed_run_args(words(&["turbo", "run", "build", "--unknown-option"])).is_err());
        assert!(
            managed_run_args(words(&["turbo", "setup", "--tools-only"]))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn managed_preflight_covers_every_task_running_and_discovery_command() {
        for args in [
            &["turbo", "run", "build"][..],
            &["turbo", "run"],
            &["turbo", "watch", "build"],
            &["turbo", "exec", "--", "node"],
            &["turbo", "ls"],
            &["turbo", "query", "query { packages { items { name } } }"],
            &["turbo", "query", "affected"],
            &["turbo", "query", "ls"],
            &["turbo", "boundaries"],
            &["turbo", "devtools", "--no-open"],
        ] {
            assert!(managed_run_args(words(args)).unwrap().is_some(), "{args:?}");
        }
    }

    #[test]
    fn query_requires_managed_selection_except_for_query_ls() {
        for args in [
            &["turbo", "query", "query { packages { items { name } } }"][..],
            &["turbo", "query", "affected"],
        ] {
            let parsed = managed_run_args(words(args)).unwrap().unwrap();
            assert!(!discovers_only(parsed.command.as_ref()), "{args:?}");
        }
        for args in [&["turbo", "ls"][..], &["turbo", "query", "ls"]] {
            let parsed = managed_run_args(words(args)).unwrap().unwrap();
            assert!(discovers_only(parsed.command.as_ref()), "{args:?}");
        }
    }

    #[test]
    fn fallback_reads_true_from_turbo_json() {
        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("turbo.json")
            .create_with_contents(r#"{"noUpdateNotifier": true}"#)
            .unwrap();

        assert!(read_no_update_notifier_from_turbo_json(&root, None));
    }

    #[test]
    fn fallback_reads_false_from_turbo_json() {
        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("turbo.json")
            .create_with_contents(r#"{"noUpdateNotifier": false}"#)
            .unwrap();

        assert!(!read_no_update_notifier_from_turbo_json(&root, None));
    }

    #[test]
    fn fallback_defaults_false_when_field_absent() {
        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("turbo.json")
            .create_with_contents(r#"{}"#)
            .unwrap();

        assert!(!read_no_update_notifier_from_turbo_json(&root, None));
    }

    #[test]
    fn fallback_returns_false_when_no_turbo_json() {
        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();

        assert!(!read_no_update_notifier_from_turbo_json(&root, None));
    }

    #[test]
    fn fallback_returns_false_for_malformed_json() {
        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("turbo.json")
            .create_with_contents("not valid json at all")
            .unwrap();

        assert!(!read_no_update_notifier_from_turbo_json(&root, None));
    }

    #[test]
    fn fallback_uses_custom_turbo_json_path() {
        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let custom_path = root.join_component("custom-turbo.json");
        custom_path
            .create_with_contents(r#"{"noUpdateNotifier": true}"#)
            .unwrap();

        assert!(read_no_update_notifier_from_turbo_json(
            &root,
            Some(&custom_path)
        ));
    }

    #[test]
    fn fallback_returns_false_for_nonexistent_custom_path() {
        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let nonexistent = root.join_component("does-not-exist.json");

        assert!(!read_no_update_notifier_from_turbo_json(
            &root,
            Some(&nonexistent)
        ));
    }

    #[test]
    fn fallback_reads_from_turbo_jsonc() {
        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("turbo.jsonc")
            .create_with_contents(
                r#"{
                    // Comments are allowed in jsonc
                    "noUpdateNotifier": true
                }"#,
            )
            .unwrap();

        assert!(read_no_update_notifier_from_turbo_json(&root, None));
    }

    /// The startup arguments a command line resolves to, from the one scan of
    /// it through the grammar and the shim's reading of the words that scan
    /// left it.
    fn startup_args(
        invocation_dir: &AbsoluteSystemPath,
        args: &[&str],
    ) -> Result<ShimArgs, String> {
        let words: Vec<std::ffi::OsString> = args.iter().map(std::ffi::OsString::from).collect();
        let invocation = Invocation::scan(&words);
        ShimArgs::new(
            invocation_dir.to_owned(),
            invocation.globals(),
            invocation.words(),
            invocation.tail(),
        )
        .map_err(|error| error.to_string())
    }

    #[derive(Default)]
    struct ExpectedArgs {
        pub skip_infer: bool,
        pub verbosity: usize,
        pub force_update_check: bool,
        pub remaining_turbo_args: &'static [&'static str],
        pub forwarded_args: &'static [&'static str],
        pub color: bool,
        pub no_color: bool,
        pub relative_cwd: Option<&'static [&'static str]>,
        pub relative_root_turbo_json: Option<&'static str>,
        pub heap: Option<&'static str>,
    }

    impl ExpectedArgs {
        fn build(self, invocation_dir: &AbsoluteSystemPath) -> ShimArgs {
            let Self {
                skip_infer,
                verbosity,
                force_update_check,
                remaining_turbo_args,
                forwarded_args,
                color,
                no_color,
                relative_cwd,
                relative_root_turbo_json,
                heap,
            } = self;
            ShimArgs {
                cwd: relative_cwd.map_or_else(
                    || invocation_dir.to_owned(),
                    |components| invocation_dir.join_components(components),
                ),
                invocation_dir: invocation_dir.to_owned(),
                remaining_turbo_args: remaining_turbo_args
                    .iter()
                    .map(|arg| arg.to_string())
                    .collect(),
                forwarded_args: forwarded_args
                    .iter()
                    .map(std::ffi::OsString::from)
                    .collect(),
                skip_infer,
                verbosity,
                force_update_check,
                color,
                no_color,
                root_turbo_json: relative_root_turbo_json
                    .map(|path| AbsoluteSystemPathBuf::from_unknown(invocation_dir, path)),
                profile: None,
                anon_profile: None,
                heap: heap.map(str::to_string),
            }
        }
    }

    #[test_case(
        &["turbo"],
        ExpectedArgs {
            ..Default::default()
        }
        ; "no args"
    )]
    #[test_case(
        &["turbo", "-v"],
        ExpectedArgs {
            verbosity: 1,
            remaining_turbo_args: &["-v"],
            ..Default::default()
        }
        ; "verbosity count 1"
    )]
    #[test_case(
        &["turbo", "-vv"],
        ExpectedArgs {
            verbosity: 2,
            remaining_turbo_args: &["-vv"],
            ..Default::default()
        }
        ; "verbosity count 2"
    )]
    #[test_case(
        &["turbo", "--verbosity", "3"],
        ExpectedArgs {
            verbosity: 3,
            remaining_turbo_args: &["--verbosity", "3"],
            ..Default::default()
        }
        ; "verbosity flag 3"
    )]
    #[test_case(
        &["turbo", "--verbosity=3"],
        ExpectedArgs {
            verbosity: 3,
            remaining_turbo_args: &["--verbosity=3"],
            ..Default::default()
        }
        ; "verbosity equals 3"
    )]
    // `--verbosity` wins over `-v` because the CLI's own `Verbosity` says so,
    // so the subscription that renders a parse error reads the same level the
    // parse did. The shim used to read whichever spelling came last.
    #[test_case(
        &["turbo", "--verbosity=3", "-vv"],
        ExpectedArgs {
            verbosity: 3,
            remaining_turbo_args: &["--verbosity=3", "-vv"],
            ..Default::default()
        }
        ; "multi verbosity"
    )]
    #[test_case(
        &["turbo", "--color"],
        ExpectedArgs {
            color: true,
            ..Default::default()
        }
        ; "color"
    )]
    #[test_case(
        &["turbo", "--no-color"],
        ExpectedArgs {
            no_color: true,
            ..Default::default()
        }
        ; "no color"
    )]
    #[test_case(
        &["turbo", "--no-color", "--color"],
        ExpectedArgs {
            color: true,
            no_color: true,
            ..Default::default()
        }
        ; "confused color"
    )]
    #[test_case(
        &["turbo", "--skip-infer"],
        ExpectedArgs {
            skip_infer: true,
            ..Default::default()
        }
        ; "skip infer"
    )]
    #[test_case(
        &["turbo", "--", "another", "--skip-infer"],
        ExpectedArgs {
            forwarded_args: &["another", "--skip-infer"],
            ..Default::default()
        }
        ; "forwarded args"
    )]
    #[test_case(
        &["turbo", "--check-for-update"],
        ExpectedArgs {
            force_update_check: true,
            ..Default::default()
        }
        ; "check for update"
    )]
    // The grammar drops a value attached to a switch, so it reads the switch as
    // set, and the word travels on for the parse that rejects it.
    #[test_case(
        &["turbo", "--check-for-update=true"],
        ExpectedArgs {
            force_update_check: true,
            remaining_turbo_args: &["--check-for-update=true"],
            ..Default::default()
        }
        ; "check for update value"
    )]
    #[test_case(
        &["turbo", "--cwd", "another-dir"],
        ExpectedArgs {
            relative_cwd: Some(&["another-dir"]),
            ..Default::default()
        }
        ; "cwd value"
    )]
    #[test_case(
        &["turbo", "--cwd=another-dir"],
        ExpectedArgs {
            relative_cwd: Some(&["another-dir"]),
            ..Default::default()
        }
        ; "cwd equals"
    )]
    #[test_case(
        &["turbo", "--root-turbo-json", "path/to/turbo.json"],
        ExpectedArgs {
            relative_root_turbo_json: Some("path/to/turbo.json"),
            ..Default::default()
        }
        ; "root turbo json value"
    )]
    #[test_case(
        &["turbo", "--root-turbo-json=path/to/turbo.json"],
        ExpectedArgs {
            relative_root_turbo_json: Some("path/to/turbo.json"),
            ..Default::default()
        }
        ; "root turbo json equals"
    )]
    #[test_case(
        &["turbo", "--root-turbo-json", "/absolute/path/to/turbo.json"],
        ExpectedArgs {
            relative_root_turbo_json: Some("/absolute/path/to/turbo.json"),
            ..Default::default()
        }
        ; "root turbo json absolute path"
    )]
    #[test_case(
        &["turbo", "--heap", "heap.json", "run", "build"],
        ExpectedArgs {
            heap: Some("heap.json"),
            remaining_turbo_args: &["--heap", "heap.json", "run", "build"],
            ..Default::default()
        }
        ; "heap value"
    )]
    #[test_case(
        &["turbo", "--heap=heap.json", "run", "build"],
        ExpectedArgs {
            heap: Some("heap.json"),
            remaining_turbo_args: &["--heap=heap.json", "run", "build"],
            ..Default::default()
        }
        ; "heap equals"
    )]
    fn shim_args(table: &[&str], expected: ExpectedArgs) -> Result<(), Box<dyn std::error::Error>> {
        let invocation_dir = AbsoluteSystemPathBuf::new(if cfg!(windows) {
            "Z:\\some\\dir"
        } else {
            "/some/dir"
        })?;
        let expected = expected.build(&invocation_dir);
        let actual = startup_args(&invocation_dir, table)?;
        assert_eq!(expected, actual);
        Ok(())
    }

    #[test]
    fn every_flag_start_up_answers_is_declared_once_by_the_grammar() {
        let root = crate::cli::flag_names::root();
        let declared = |name: &str| {
            root.flags
                .iter()
                .find(|flag| flag.flag.longs.contains(&name))
                .unwrap_or_else(|| panic!("`--{name}` is no longer a flag of the grammar"))
        };
        for name in turborepo_shim::STARTUP_SWITCHES {
            assert!(
                !declared(name).flag.takes_value,
                "`--{name}` takes a value, so start-up would drop it"
            );
        }
        for name in turborepo_shim::STARTUP_PATHS {
            assert!(
                declared(name).flag.takes_value,
                "`--{name}` takes no value, so start-up would resolve nothing"
            );
        }
    }

    #[test]
    fn a_profile_start_up_writes_is_found_for_every_placement_the_parse_reads() {
        let invocation_dir = AbsoluteSystemPathBuf::new(if cfg!(windows) {
            "Z:\\some\\dir"
        } else {
            "/some/dir"
        })
        .unwrap();
        for (line, expected) in [
            (
                &["turbo", "run", "build", "--profile=out.trace"][..],
                Some(("out.trace".to_string(), true)),
            ),
            (
                &["turbo", "--profile=out.trace", "build"],
                Some(("out.trace".to_string(), true)),
            ),
            (
                &["turbo", "run", "build", "--anon-profile=anon.trace"],
                Some(("anon.trace".to_string(), false)),
            ),
            // After `--` it belongs to the tasks.
            (
                &["turbo", "run", "build", "--", "--profile=out.trace"],
                None,
            ),
        ] {
            let args = startup_args(&invocation_dir, line).unwrap();
            assert_eq!(args.profile_file_and_include_args(), expected, "{line:?}");
        }
    }

    #[test]
    fn fallback_reads_no_update_notifier_from_global_block() {
        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("turbo.json")
            .create_with_contents(
                r#"{
                    "futureFlags": { "globalConfiguration": true },
                    "global": { "noUpdateNotifier": true }
                }"#,
            )
            .unwrap();

        assert!(read_no_update_notifier_from_turbo_json(&root, None));
    }

    #[test]
    fn fallback_rejects_invalid_global_configuration_placement() {
        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        // `global` without `futureFlags.globalConfiguration` is invalid.
        root.join_component("turbo.json")
            .create_with_contents(r#"{"global": {"noUpdateNotifier": true}}"#)
            .unwrap();
        assert!(!read_no_update_notifier_from_turbo_json(&root, None));

        // Top-level `noUpdateNotifier` with `futureFlags.globalConfiguration` is
        // invalid.
        root.join_component("turbo.json")
            .create_with_contents(
                r#"{
                    "futureFlags": { "globalConfiguration": true },
                    "noUpdateNotifier": true
                }"#,
            )
            .unwrap();
        assert!(!read_no_update_notifier_from_turbo_json(&root, None));
    }

    #[test]
    fn shim_config_provider_honors_env_precedence_and_falls_back_on_broken_global_config() {
        use turborepo_shim::ConfigProvider;

        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("turbo.json")
            .create_with_contents(
                r#"{
                    "futureFlags": { "globalConfiguration": true },
                    "global": { "noUpdateNotifier": true }
                }"#,
            )
            .unwrap();

        let config_dir = root.join_component("cfg");
        config_dir.create_dir_all().unwrap();
        let env_override = crate::Env::from_vars([
            ("TURBO_CONFIG_DIR_PATH".into(), config_dir.as_str().into()),
            ("TURBO_NO_UPDATE_NOTIFIER".into(), "0".into()),
        ]);
        let provider = super::TurboConfigProvider { env: &env_override };
        assert!(!provider.get_config(&root, None).no_update_notifier());

        // Break the global config file so the pipeline errors and falls back to
        // reading root turbo.json via RootConfig.
        let global_dir = config_dir.join_component("turborepo");
        global_dir.create_dir_all().unwrap();
        global_dir
            .join_component("config.json")
            .create_with_contents("{broken")
            .unwrap();
        let env_broken_global =
            crate::Env::from_vars([("TURBO_CONFIG_DIR_PATH".into(), config_dir.as_str().into())]);
        let provider = super::TurboConfigProvider {
            env: &env_broken_global,
        };
        assert!(provider.get_config(&root, None).no_update_notifier());
    }
}
