use std::{collections::HashMap, env, ffi::OsString, mem, sync::Arc};

use camino::Utf8Path;
pub use error::Error;
use tracing::{debug, error, log::warn};
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_api_client::SharedHttpClient;
use turborepo_build_info::TurboState;
use turborepo_config::{ConfigurationFileInputs, ResolvedConfig};
use turborepo_repository::inference::{RepoMode, RepoState};
use turborepo_shim::Handoff;
use turborepo_signals::{ShutdownReason, SignalHandler, listeners::get_signal};
use turborepo_style::{ColorConfig, GREY};
use turborepo_telemetry::{
    TelemetryHandle,
    events::{EventBuilder, command::CommandEventBuilder, generic::GenericEventBuilder},
    init_telemetry,
};
use turborepo_tracing::{TurboSubscriber, inject_trace_metadata};
use turborepo_turbo_json::RootConfig;
use turborepo_watch::WatchClient;

use crate::{
    cli::error::print_potential_tasks,
    commands::{
        ConfigCtx, RunCtx, bin, boundaries, config, daemon, docs, exec, generate, get_mfe_port,
        hook, info, link, login, logout, ls, managed, prune, query, run, setup, telemetry, trace,
        unlink,
    },
    env::Env,
    get_version,
    invocation::Invocation,
};

mod agent_guidance;
mod args;
mod command;
mod configuration;
mod error;
pub(crate) mod flag_names;
mod observability;
mod picker;
#[cfg(test)]
mod test;

pub(crate) use args::ParseError;
#[allow(unused_imports)]
pub use args::{
    AffectedArgs, Args, BoundariesIgnore, Command, DaemonCommand, ExecutionArgs, GenerateCommand,
    GenerateWorkspaceArgs, GeneratorCustomArgs, GraphOutput, HookShell, LsArgs, NonEmptyPath,
    OutputFormat, PrintEnv, QuerySubcommand, RunArgs, SetupArgs, TelemetryCommand,
    TraceAffectedArgs, TraceCommand, TraceWhyArgs, Verbosity,
};
pub(crate) use command::{CliCommand, dispatch};
pub(crate) use configuration::{
    resolve_configuration_from_args, resolve_configuration_from_args_and_root,
};

fn exit_with_heap_profile(code: i32) -> ! {
    #[cfg(feature = "heap-dhat")]
    crate::heap_profile::finish_global();

    crate::process_exit::exit(code);
}

// Global turbo sets this environment variable to its cwd so that local
// turbo can use it for package inference.
pub const INVOCATION_DIR_ENV_VAR: &str = "TURBO_INVOCATION_DIR";

pub(crate) fn configuration_inputs(
    env: &Env,
) -> Result<(HashMap<OsString, OsString>, ConfigurationFileInputs), turborepo_config::Error> {
    let file_inputs = ConfigurationFileInputs::from_process_environment()?;
    Ok((env.lowercase_vars(), file_inputs))
}

/// Returns a scaled thread count for rayon's global pool based on
/// available CPU cores, capped at
/// [`turborepo_rayon_compat::MAX_RAYON_THREADS`].
///
/// See [`init_rayon_pool`] and <https://github.com/vercel/turborepo/issues/12251>
fn rayon_pool_size() -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    turborepo_rayon_compat::scale_thread_count(cpus)
}

/// Explicitly initialize rayon's global thread pool early so we control
/// its size and initialization timing.
///
/// If `RAYON_NUM_THREADS` is set, its value is still clamped to
/// [`turborepo_rayon_compat::MAX_RAYON_THREADS`] to prevent the known
/// deadlock on high-core-count machines.
#[allow(clippy::disallowed_methods)]
fn init_rayon_pool() {
    let pool_size = match std::env::var("RAYON_NUM_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        Some(user_val) => {
            let clamped = turborepo_rayon_compat::scale_thread_count(user_val);
            if clamped < user_val {
                tracing::debug!(
                    requested = user_val,
                    clamped,
                    max = turborepo_rayon_compat::MAX_RAYON_THREADS,
                    "RAYON_NUM_THREADS exceeds safe limit, clamping"
                );
            }
            clamped
        }
        None => rayon_pool_size(),
    };

    tracing::info!(
        rayon_pool_size = pool_size,
        "initializing rayon global pool"
    );

    let builder = rayon::ThreadPoolBuilder::new().num_threads(pool_size);
    if let Err(e) = builder.build_global() {
        tracing::warn!("rayon global pool already initialized: {e}");
    }
}

pub(crate) fn initialize_deferred_telemetry_client(
    http_client: SharedHttpClient,
    color_config: ColorConfig,
    version: &str,
) -> Option<TelemetryHandle> {
    let deferred_client = turborepo_api_client::telemetry::DeferredTelemetryClient::new(
        http_client.clone(),
        "https://telemetry.vercel.com",
        version,
    );
    match init_telemetry(deferred_client, color_config) {
        Ok((handle, enabled)) => {
            if enabled {
                http_client.activate();
            }
            Some(handle)
        }
        Err(error) => {
            debug!("failed to start telemetry: {:?}", error);
            None
        }
    }
}

#[allow(clippy::disallowed_methods)]
fn set_run_flags<'a>(
    command: &'a mut Command,
    repo_state: &'a Option<RepoState>,
    cli_args: &'a mut Args,
) -> Result<&'a mut Command, Error> {
    match command {
        Command::Run {
            run_args: _,
            execution_args,
        }
        | Command::Watch { execution_args, .. } => {
            // Don't overwrite the flag if it's already been set for whatever reason
            execution_args.single_package = execution_args.single_package
                || repo_state
                    .as_ref()
                    .map(|repo_state| matches!(repo_state.mode, RepoMode::SinglePackage))
                    .unwrap_or(false);
            // If this is a run command, and we know the actual invocation path, set the
            // inference root, as long as the user hasn't overridden the cwd
            if cli_args.cwd.is_none() {
                if let Ok(invocation_dir) = env::var(INVOCATION_DIR_ENV_VAR) {
                    // TODO: this calculation can probably be wrapped into the path library
                    // and made a little more robust or clear
                    let invocation_path = Utf8Path::new(&invocation_dir);

                    // If repo state doesn't exist, we're either local turbo running at the root
                    // (cwd), or inference failed.
                    // If repo state does exist, we're global turbo, and want to calculate
                    // package inference based on the repo root
                    let this_dir = AbsoluteSystemPathBuf::cwd()?;
                    let repo_root = repo_state.as_ref().map_or(&this_dir, |r| &r.root);
                    if let Some(relative_path) = inferred_package_root(invocation_path, repo_root) {
                        debug!("pkg_inference_root set to \"{}\"", relative_path);
                        execution_args.pkg_inference_root = Some(relative_path);
                    }
                } else {
                    debug!("{} not set", INVOCATION_DIR_ENV_VAR);
                }
            }
        }
        Command::Query { .. } => {
            // Query uses the root execution selector rather than ExecutionArgs.
            cli_args.single_package |= repo_state
                .as_ref()
                .is_some_and(|state| matches!(state.mode, RepoMode::SinglePackage));
        }
        _ => {}
    }
    Ok(command)
}

fn should_maintain_agent_guidance(
    has_repository: bool,
    delegated_local_invocation: bool,
    agent_detected: bool,
) -> bool {
    (has_repository || delegated_local_invocation) && agent_detected
}

/// The configuration resolved once per invocation and shared by its consumers.
struct ResolvedConfiguration {
    config: ResolvedConfig,
    root_config: Option<RootConfig>,
}

/// Resolves configuration on first use and returns the same value to every
/// consumer.
fn resolve_configuration_once<'a>(
    resolved: &'a mut Option<ResolvedConfiguration>,
    repo_root: &AbsoluteSystemPath,
    args: &Args,
    env: &Env,
) -> Result<&'a ResolvedConfiguration, Error> {
    if resolved.is_none() {
        let (config, root_config) = resolve_configuration_from_args_and_root(repo_root, args, env)?;
        *resolved = Some(ResolvedConfiguration {
            config,
            root_config,
        });
    }
    match resolved.as_ref() {
        Some(configuration) => Ok(configuration),
        None => unreachable!("configuration was just resolved"),
    }
}

fn config_ctx(
    args: &Args,
    repo_root: AbsoluteSystemPathBuf,
    version: &'static str,
    color_config: ColorConfig,
    env: &Env,
    resolved: &mut Option<ResolvedConfiguration>,
) -> Result<ConfigCtx, Error> {
    let configuration = resolve_configuration_once(resolved, &repo_root, args, env)?;
    Ok(ConfigCtx::from_config(
        repo_root,
        version,
        color_config,
        env,
        &configuration.config,
        configuration.root_config.as_ref(),
    ))
}

fn run_ctx(
    args: &Args,
    repo_root: AbsoluteSystemPathBuf,
    version: &'static str,
    color_config: ColorConfig,
    env: &Env,
    resolved: &mut Option<ResolvedConfiguration>,
) -> Result<RunCtx, Error> {
    let configuration = resolve_configuration_once(resolved, &repo_root, args, env)?;
    RunCtx::from_config(
        args,
        repo_root,
        version,
        color_config,
        env,
        &configuration.config,
        configuration.root_config.as_ref(),
    )
}

#[allow(clippy::disallowed_methods)]
fn maintain_agent_guidance(
    repo_root: &AbsoluteSystemPath,
    args: &Args,
    has_repository: bool,
    env: &Env,
    resolved: &mut Option<ResolvedConfiguration>,
) {
    if !should_maintain_agent_guidance(
        has_repository,
        env::var_os(INVOCATION_DIR_ENV_VAR).is_some(),
        turborepo_ai_agents::get_agent().is_some(),
    ) {
        return;
    }

    // This is best-effort startup guidance. Normal command configuration
    // loading remains responsible for reporting configuration diagnostics.
    let config = match resolve_configuration_once(resolved, repo_root, args, env) {
        Ok(configuration) => &configuration.config,
        Err(error) => {
            debug!("Skipping AGENTS.md update because configuration could not be read: {error}");
            return;
        }
    };

    let executable = match std::env::current_exe() {
        Ok(executable) => executable,
        Err(error) => {
            warn!("Could not locate the selected turbo binary to find bundled docs: {error}");
            return;
        }
    };

    match agent_guidance::maintain(
        repo_root.as_path().as_std_path(),
        &executable,
        true,
        config.agent_guidance(),
    ) {
        Ok(agent_guidance::MaintenanceStatus::Updated) => {
            debug!("Updated managed Turborepo guidance in AGENTS.md");
        }
        Ok(agent_guidance::MaintenanceStatus::Skipped)
        | Ok(agent_guidance::MaintenanceStatus::Unchanged) => {}
        Ok(agent_guidance::MaintenanceStatus::MissingDocs) => {
            warn!(
                "Could not update AGENTS.md because the selected turbo package has no bundled \
                 docs/README.md"
            );
        }
        Ok(agent_guidance::MaintenanceStatus::MalformedMarkers) => {
            warn!(
                "Could not update AGENTS.md because Turborepo's managed markers are malformed or \
                 duplicated; existing content was left untouched"
            );
        }
        Ok(agent_guidance::MaintenanceStatus::ConcurrentEdit) => {
            warn!(
                "Could not update AGENTS.md because it changed during the update; existing \
                 content was left untouched"
            );
        }
        Ok(agent_guidance::MaintenanceStatus::Locked) => {
            warn!("Skipped AGENTS.md update because another turbo invocation is updating it");
        }
        Ok(agent_guidance::MaintenanceStatus::OutsideRepository) => {
            warn!(
                "Skipped AGENTS.md update because it is a symlink to a path outside the repository"
            );
        }
        Err(error) => {
            warn!(
                "Could not update AGENTS.md: {error}; continuing without changing the command \
                 result"
            );
        }
    }
}

fn inferred_package_root(
    invocation_path: &Utf8Path,
    repo_root: &AbsoluteSystemPath,
) -> Option<String> {
    let relative_path = invocation_path.strip_prefix(repo_root).ok()?;
    (!relative_path.as_str().is_empty()).then(|| relative_path.to_string().replace('\\', "/"))
}

/// The shim's inferred root, else `--cwd`, else the process cwd.
fn repo_root(
    repo_state: Option<&RepoState>,
    cli_args: &Args,
) -> Result<AbsoluteSystemPathBuf, Error> {
    let cwd = repo_state
        .map(|state| state.root.as_path())
        .or(cli_args.cwd.as_deref());

    let repo_root = if let Some(cwd) = cwd {
        AbsoluteSystemPathBuf::from_cwd(cwd)?
    } else {
        AbsoluteSystemPathBuf::cwd()?
    };

    // Windows has this annoying habit of abbreviating paths
    // like `C:\Users\Admini~1` instead of `C:\Users\Administrator`
    // We canonicalize to get the proper, full length path
    Ok(if cfg!(windows) {
        repo_root.to_realpath()?
    } else {
        repo_root
    })
}

fn default_to_run_command(cli_args: &Args) -> Result<Command, Error> {
    let run_args = cli_args.run_args().cloned().unwrap_or_default();
    let execution_args = cli_args
        .execution_args()
        .cloned()
        .ok_or_else(|| Error::NoCommand)?;

    Ok(Command::Run {
        run_args,
        execution_args,
    })
}

#[tracing::instrument(skip_all)]
fn get_command(cli_args: &mut Args) -> Result<Command, Error> {
    if let Some(command) = mem::take(&mut cli_args.command) {
        Ok(command)
    } else {
        // If there is no command, we set the command to `Command::Run` with
        // `self.parsed_args.run_args` as arguments.
        default_to_run_command(cli_args)
    }
}

// Shared by real dispatch and owned CLI fixtures, never a user-facing override.
pub(crate) fn dispatch_setup(
    args: &Args,
    execute: impl FnOnce(&Args, &SetupArgs) -> Result<i32, setup::Error>,
) -> Option<Result<i32, setup::Error>> {
    match args.command.as_ref()? {
        Command::Setup { setup_args } => Some(execute(args, setup_args)),
        _ => None,
    }
}

#[cfg(test)]
#[test]
fn setup_dispatch_delegates_only_setup_before_worker_bootstrap()
-> Result<(), Box<dyn std::error::Error>> {
    use std::ffi::OsString;
    for words in [
        vec!["turbo", "setup", "--frozen", "--tools-only"],
        vec!["turbo", "run", "build"],
    ] {
        let args = Args::parse_args(words.into_iter().map(OsString::from).collect())?;
        let result = dispatch_setup(&args, |_, request| {
            assert!(request.frozen && request.tools_only);
            Err(setup::Error::NotImplemented)
        });
        assert_eq!(
            result.is_some(),
            matches!(args.command, Some(Command::Setup { .. }))
        );
        if let Some(result) = result {
            assert!(matches!(result, Err(setup::Error::NotImplemented)));
        }
    }
    Ok(())
}

/// Runs the CLI by parsing arguments with usage-rs, then either calling Rust
/// code directly or returning a payload for the Go code to use.
///
/// Scenarios:
/// 1. inference failed, we're running this global turbo. no repo state
/// 2. --skip-infer was passed, assume we're local turbo and run. no repo state
/// 3. There is no local turbo, we're running the global one. repo state exists
/// 4. turbo binary path is set, and it's this one. repo state exists
///
/// # Arguments
///
/// * `repo_state`: If we have done repository inference and NOT executed local
///   turbo, such as in the case where `TURBO_BINARY_PATH` is set, we use it
///   here to modify the parsed arguments.
/// * `logger`: The logger to use for the run.
/// * `color_config`: The color configuration to use for the run, i.e. whether
///   we should colorize output.
///
/// returns: Result<i32, Error>
pub fn run(
    handoff: &Handoff,
    repo_state: Option<RepoState>,
    logger: &TurboSubscriber,
    color_config: ColorConfig,
    query_server: Option<Arc<dyn turborepo_query_api::QueryServer>>,
    env: &Env,
    invocation: Invocation<'_>,
) -> Result<i32, Error> {
    // Help, version, and argument errors exit during parsing. Handle them
    // before creating worker threads, but after the shim has selected the
    // correct local binary and configured diagnostics.
    let mut cli_args = {
        let _span = tracing::info_span!("cli_arg_parsing").entered();
        Args::new(invocation.args().to_vec())
    };
    cli_args.test_run |= env.test_run();

    // Setup must not bootstrap task configuration, agent guidance, HTTP
    // clients, or worker runtimes. Help already exited during parsing. Its
    // standard telemetry starts only after the outcome is final.
    if let Some(result) = dispatch_setup(&cli_args, |args, setup_args| {
        setup::run_with_telemetry(args, setup_args, color_config)
    }) {
        return result.map_err(Into::into);
    }
    // Runs at every prompt: no telemetry, update checks, agent guidance,
    // repository-local handoff, or worker runtimes.
    if let Some(Command::Hook { shell, export }) = &cli_args.command {
        return Ok(hook::run(*shell, *export));
    }

    // Exec leaves stdout, stderr, and the repository to the program: no
    // version banner, telemetry, agent guidance, or worker runtimes.
    if let Some(Command::Exec { print_env, command }) = &cli_args.command {
        let repo_root = repo_root(repo_state.as_ref(), &cli_args)?;
        if let Some(format) = print_env {
            return exec::print_env(&repo_root, &cli_args, *format, color_config, env);
        }
        return exec::run(&repo_root, &cli_args, command, color_config, env);
    }

    // `turbo trace` is experimental: without TURBO_EXPERIMENTAL_TRACE,
    // `Args::new` already parsed `turbo trace ...` as `turbo run trace ...`.
    // Arguments built another way stop here, before telemetry, agent guidance,
    // worker runtimes or any repository discovery.
    if matches!(cli_args.command, Some(Command::Trace { .. }))
        && let Some(exit_code) = trace::refuse_unless_enabled()
    {
        return Ok(exit_code);
    }

    // Initialize rayon's global pool before the tokio runtime so we
    // control thread count and avoid lazy initialization during a hot path.
    init_rayon_pool();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(Error::Runtime)?;

    let result = runtime.block_on(run_main(
        cli_args,
        repo_state,
        handoff,
        logger,
        color_config,
        query_server,
        env,
    ));

    // `Runtime::drop` joins blocking-pool threads with no deadline. Detached
    // best-effort work — most notably a telemetry flush whose DNS lookup
    // (`getaddrinfo`) runs on the blocking pool and cannot be cancelled — can
    // hold the process open for seconds on a slow network after the run has
    // already finished. Everything owed to the user is awaited inside
    // `run_main` (telemetry and analytics handles get a bounded close there);
    // anything still running here is strictly best-effort, so release the
    // runtime without waiting at all. The orphaned threads die with the
    // process.
    runtime.shutdown_background();

    result
}

#[tracing::instrument(skip_all)]
async fn run_main(
    mut cli_args: Args,
    repo_state: Option<RepoState>,
    handoff: &Handoff,
    #[allow(unused_variables)] logger: &TurboSubscriber,
    color_config: ColorConfig,
    query_server: Option<Arc<dyn turborepo_query_api::QueryServer>>,
    env: &Env,
) -> Result<i32, Error> {
    let _cli_run_span = tracing::info_span!("cli_run").entered();
    let http_client = SharedHttpClient::new();

    let version = get_version();

    let mut command = get_command(&mut cli_args)?;

    // Skip the standalone version banner when the command reports the version
    // itself: `run`/`watch` print it as the first bullet of the run prelude
    // (and omit it entirely in --json mode), and `turbo query` executions that
    // print a JSON document embed it in that document.
    let reports_own_version = matches!(&command, Command::Run { .. } | Command::Watch { .. })
        || matches!(
            &command,
            Command::Query {
                subcommand: Some(QuerySubcommand::Affected(_)),
                ..
            } | Command::Query {
                subcommand: None,
                query: Some(_),
                ..
            } | Command::Query {
                subcommand: None,
                schema: true,
                ..
            }
        );
    if turborepo_run::should_print_version() && !reports_own_version {
        turborepo_stdio::stderrln!("{}", GREY.apply_to(format!("• turbo {}", get_version())));
    }

    // Apply repository mode and package inference to command execution flags.
    set_run_flags(&mut command, &repo_state, &mut cli_args)?;

    let repo_root = repo_root(repo_state.as_ref(), &cli_args)?;

    cli_args.command = Some(command);
    let mut resolved = None;
    // Also guard direct/wrapper --skip-infer paths before telemetry activation
    // or agent-file maintenance; shim handoff validation is not sufficient.
    if matches!(
        cli_args.command,
        Some(Command::Run { .. } | Command::Watch { .. })
    ) {
        let ctx = config_ctx(
            &cli_args,
            repo_root.clone(),
            version,
            color_config,
            env,
            &mut resolved,
        )?;
        managed::validate(&ctx)?;
    }
    let telemetry_handle = {
        let _span = tracing::info_span!("telemetry_init").entered();
        initialize_deferred_telemetry_client(http_client.clone(), color_config, version)
    };

    maintain_agent_guidance(
        &repo_root,
        &cli_args,
        repo_state.is_some(),
        env,
        &mut resolved,
    );

    let root_telemetry = GenericEventBuilder::new();
    root_telemetry.track_start();

    // track system info
    root_telemetry.track_platform(TurboState::platform_name());
    root_telemetry.track_version(TurboState::version());
    root_telemetry.track_ai_agent(turborepo_ai_agents::get_agent());
    root_telemetry.track_cpus(
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
    );
    // track args
    cli_args.track(&root_telemetry);

    // The command result is not propagated with `?`: telemetry ends and
    // closes after every command, including one that fails.
    let cli_result = dispatch_command(
        &cli_args,
        &root_telemetry,
        repo_root,
        version,
        color_config,
        &mut resolved,
        query_server,
        env,
        logger,
        handoff,
        http_client,
    )
    .await;

    root_telemetry.track_end();
    match telemetry_handle {
        Some(handle) => handle.close_with_timeout().await,
        None => debug!("Skipping telemetry close - not initialized"),
    }

    cli_result
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_command(
    cli_args: &Args,
    root_telemetry: &GenericEventBuilder,
    repo_root: AbsoluteSystemPathBuf,
    version: &'static str,
    color_config: ColorConfig,
    resolved: &mut Option<ResolvedConfiguration>,
    query_server: Option<Arc<dyn turborepo_query_api::QueryServer>>,
    env: &Env,
    logger: &TurboSubscriber,
    handoff: &Handoff,
    http_client: SharedHttpClient,
) -> Result<i32, Error> {
    let Some(command) = cli_args.command.as_ref() else {
        return Err(Error::NoCommand);
    };

    match command {
        Command::Setup { .. } | Command::Hook { .. } => {
            unreachable!("setup and the shell hook are dispatched before runtime startup")
        }
        Command::Exec { .. } => unreachable!("exec is dispatched before runtime startup"),
        Command::Bin => dispatch(bin::Bin, root_telemetry, || Ok(())).await,
        Command::GetMfePort => {
            let event = CommandEventBuilder::new("get-mfe-port").with_parent(root_telemetry);
            event.track_call();

            let base = run_ctx(cli_args, repo_root, version, color_config, env, resolved)?;
            get_mfe_port::run(&base).await?;

            Ok(0)
        }
        Command::Boundaries { ignore, reason, .. } => {
            let event = CommandEventBuilder::new("boundaries").with_parent(root_telemetry);
            let ignore = *ignore;
            let reason = reason.clone();

            event.track_call();
            let base = run_ctx(cli_args, repo_root, version, color_config, env, resolved)?;

            Ok(boundaries::run(base, event, ignore, reason).await?)
        }
        Command::Trace { command } => {
            let event = CommandEventBuilder::new("trace").with_parent(root_telemetry);
            let command = command.clone();

            event.track_call();
            let base = run_ctx(cli_args, repo_root, version, color_config, env, resolved)?;

            Ok(trace::run(base, cli_args, event, command).await?)
        }
        #[allow(unused_variables)]
        Command::Daemon {
            command,
            idle_time,
            turbo_json_path,
        } => {
            let event = CommandEventBuilder::new("daemon").with_parent(root_telemetry);
            event.track_call();
            let base = run_ctx(cli_args, repo_root, version, color_config, env, resolved)?;
            event.track_ui_mode(base.ui_mode());

            match command {
                Some(command) => {
                    daemon::daemon_client(command, &base, turbo_json_path.clone()).await
                }
                None => {
                    daemon::daemon_server(&base, idle_time, turbo_json_path.clone(), logger).await
                }
            }?;

            Ok(0)
        }
        Command::Devtools { port, no_open } => {
            let event = CommandEventBuilder::new("devtools").with_parent(root_telemetry);
            event.track_call();

            crate::commands::devtools::run(repo_root, cli_args.clone(), *port, *no_open, env)
                .await?;
            Ok(0)
        }
        Command::Docs {
            query,
            docs_version,
        } => {
            let event = CommandEventBuilder::new("docs").with_parent(root_telemetry);
            event.track_call();

            docs::run(query, docs_version.as_deref()).await?;
            Ok(0)
        }
        Command::Generate {
            tag,
            generator_name,
            config,
            root,
            args,
            command,
        } => {
            let event = CommandEventBuilder::new("generate").with_parent(root_telemetry);
            event.track_call();
            let tag = tag.clone().unwrap_or_else(|| get_version().to_string());
            // build GeneratorCustomArgs struct
            let args = GeneratorCustomArgs {
                generator_name: generator_name.clone(),
                config: config.clone(),
                root: root.clone(),
                args: args.clone(),
            };
            let child_event = event.child();
            let exit_code = generate::run(&repo_root, &tag, command, &args, child_event)?;
            Ok(exit_code)
        }
        Command::Info => {
            let event = CommandEventBuilder::new("info").with_parent(root_telemetry);

            event.track_call();
            let base = config_ctx(cli_args, repo_root, version, color_config, env, resolved)?;
            event.track_ui_mode(base.ui_mode());

            info::run(base).await;
            Ok(0)
        }
        Command::Telemetry { command } => {
            let event = CommandEventBuilder::new("telemetry").with_parent(root_telemetry);
            event.track_call();
            let base = config_ctx(cli_args, repo_root, version, color_config, env, resolved)?;
            event.track_ui_mode(base.ui_mode());
            let child_event = event.child();
            telemetry::configure(command, &base, child_event);
            Ok(0)
        }
        Command::Scan => {
            let event = CommandEventBuilder::new("scan").with_parent(root_telemetry);
            event.track_call();
            warn!("`turbo scan` is deprecated and will be removed in a future major version.");
            Ok(1)
        }
        Command::Config => {
            CommandEventBuilder::new("config")
                .with_parent(root_telemetry)
                .track_call();
            let configuration = resolve_configuration_once(resolved, &repo_root, cli_args, env)?;
            config::run(
                repo_root,
                &configuration.config,
                configuration.root_config.as_ref(),
            )
            .await?;
            Ok(0)
        }
        Command::Ls {
            packages, output, ..
        } => {
            let Some(ref query_server) = query_server else {
                return Err(error::Error::QueryNotAvailable);
            };
            let event = CommandEventBuilder::new("ls").with_parent(root_telemetry);

            event.track_call();
            let output = *output;
            let packages = packages.clone();
            let base = run_ctx(cli_args, repo_root, version, color_config, env, resolved)?;
            event.track_ui_mode(base.ui_mode());
            ls::run(base, packages, event, output, query_server.as_ref()).await?;

            Ok(0)
        }
        Command::Link {
            no_gitignore,
            scope,
            yes,
        } => {
            let event = CommandEventBuilder::new("link").with_parent(root_telemetry);
            event.track_call();

            if cli_args.team.is_some() {
                warn!("team flag does not set the scope for linking. Use --scope instead.");
            }

            if cli_args.test_run {
                turborepo_stdio::stdoutln!("Link test run successful");
                return Ok(0);
            }

            let modify_gitignore = !*no_gitignore;
            let yes = *yes;
            let scope = scope.clone();
            let base = config_ctx(cli_args, repo_root, version, color_config, env, resolved)?;
            event.track_ui_mode(base.ui_mode());

            link::link(&base, scope, modify_gitignore, yes).await?;

            Ok(0)
        }
        Command::Logout { invalidate } => {
            let event = CommandEventBuilder::new("logout").with_parent(root_telemetry);
            event.track_call();
            let invalidate = *invalidate;

            let base = config_ctx(cli_args, repo_root, version, color_config, env, resolved)?;
            event.track_ui_mode(base.ui_mode());
            let event_child = event.child();

            logout::logout(&base, invalidate.unwrap_or(true), event_child).await?;

            Ok(0)
        }
        Command::Login {
            sso_team,
            force,
            manual,
        } => {
            let event = CommandEventBuilder::new("login").with_parent(root_telemetry);
            event.track_call();
            if cli_args.test_run {
                turborepo_stdio::stdoutln!("Login test run successful");
                return Ok(0);
            }

            let sso_team = sso_team.clone();
            let force = *force;
            let manual = *manual;

            let base = config_ctx(cli_args, repo_root, version, color_config, env, resolved)?;
            event.track_ui_mode(base.ui_mode());
            let event_child = event.child();

            login::login(&base, event_child, sso_team.as_deref(), force, manual).await?;

            Ok(0)
        }
        Command::Unlink => {
            let event = CommandEventBuilder::new("unlink").with_parent(root_telemetry);
            event.track_call();
            if cli_args.test_run {
                turborepo_stdio::stdoutln!("Unlink test run successful");
                return Ok(0);
            }

            let base = config_ctx(cli_args, repo_root, version, color_config, env, resolved)?;
            event.track_ui_mode(base.ui_mode());

            unlink::unlink(&base)?;

            Ok(0)
        }
        Command::Run {
            run_args,
            execution_args,
        } => {
            let event = CommandEventBuilder::new("run").with_parent(root_telemetry);
            event.track_call();

            let mut base = {
                let _span = tracing::info_span!("run_ctx_new").entered();
                run_ctx(cli_args, repo_root, version, color_config, env, resolved)?
            };
            event.track_ui_mode(base.ui_mode());

            if execution_args.tasks.is_empty() {
                if !picker::interactive(env) {
                    let tasks = error::potential_tasks(&base, event.clone()).await?;
                    print_potential_tasks(tasks, color_config);
                    finalize_chrome_profile(logger, version);
                    return Ok(1);
                }
                let signal = get_signal()?;
                let handler = SignalHandler::new(signal);
                let discovered = error::discover_picker_tasks(&base, event.clone(), &handler).await;
                let discovered = match discovered {
                    Ok(discovered) => discovered,
                    Err(err) => {
                        handler.close().await;
                        return Err(err);
                    }
                };
                if handler.shutdown_reason() == Some(ShutdownReason::Signal) {
                    handler.done().await;
                    finalize_chrome_profile(logger, version);
                    return Ok(0);
                }
                if discovered.tasks.is_empty() {
                    handler.close().await;
                    print_potential_tasks(discovered.potential_tasks, color_config);
                    finalize_chrome_profile(logger, version);
                    return Ok(1);
                }
                let mut picker_opts = base.opts.clone();
                picker_opts.run_opts.single_package = discovered.single_package;
                let picked = picker::pick(
                    discovered.tasks,
                    discovered.root_tasks,
                    picker_opts,
                    color_config,
                    &handler,
                )
                .await
                .map_err(error::Error::Picker);
                handler.close().await;
                if handler.shutdown_reason() == Some(ShutdownReason::Signal) {
                    finalize_chrome_profile(logger, version);
                    return Ok(0);
                }
                let Some(selected) = picked? else {
                    finalize_chrome_profile(logger, version);
                    return Ok(0);
                };
                base.opts.run_opts.tasks = selected;
            }

            run_args.track(&event);
            cli_args.track_run_config_flags(&event);
            cli_args.track_execution_config_flags(&event);
            let verbosity: u8 = cli_args.verbosity.into();
            let exit_code = run::run(
                base,
                event,
                http_client,
                query_server.clone(),
                logger,
                verbosity,
                handoff.global_warning().map(str::to_owned),
            )
            .await
            .inspect(|code| {
                if *code != 0 {
                    error!("run failed: command  exited ({code})");
                }
            })?;

            // Chrome tracing is enabled early in shim::run(). Here we just
            // flush and generate the markdown summary.
            finalize_chrome_profile(logger, version);

            Ok(exit_code)
        }
        Command::Query {
            subcommand,
            query,
            variables,
            schema,
        } => {
            let Some(ref query_server) = query_server else {
                return Err(error::Error::QueryNotAvailable);
            };
            let subcommand = subcommand.clone();
            let query = query.clone();
            let variables = variables.clone();
            let schema = *schema;
            let event = CommandEventBuilder::new("query").with_parent(root_telemetry);
            event.track_call();

            let base = run_ctx(cli_args, repo_root, version, color_config, env, resolved)?;
            event.track_ui_mode(base.ui_mode());

            let query = query::run(
                base,
                event,
                subcommand,
                query,
                variables.as_deref(),
                schema,
                query_server.as_ref(),
            )
            .await?;

            Ok(query)
        }
        Command::Watch {
            execution_args,
            experimental_write_cache,
        } => {
            let event = CommandEventBuilder::new("watch").with_parent(root_telemetry);
            event.track_call();
            let base = run_ctx(cli_args, repo_root, version, color_config, env, resolved)?;
            event.track_ui_mode(base.ui_mode());
            cli_args.track_execution_config_flags(&event);

            if execution_args.tasks.is_empty() {
                print_potential_tasks(error::potential_tasks(&base, event).await?, color_config);
                return Ok(1);
            }

            // Like `turbo run`: activate managed tools before any discovery,
            // and reselect them for every rerun so drift fails with guidance.
            let input = base.managed_builder_input()?;
            let select_managed: turborepo_watch::ManagedSelector = {
                // Drop the startup RootConfig so watch reruns reload root
                // configuration edits from disk.
                let base = base.clone().with_root_config(None);
                Box::new(move || managed::select(&base))
            };
            let verbosity: u8 = cli_args.verbosity.into();
            let mut client = WatchClient::new(
                input,
                select_managed,
                *experimental_write_cache,
                event,
                query_server.clone(),
                logger,
                verbosity,
                handoff.global_warning().map(str::to_owned),
            )
            .await?;
            match client.start().await {
                Ok(()) => {}
                Err(turborepo_watch::Error::SignalInterrupt) => {
                    // Normal shutdown via Ctrl+C — not an error.
                }
                Err(e) => {
                    client.shutdown().await;
                    return Err(e.into());
                }
            }
            client.shutdown().await;
            if let Some(path) = logger.stderr_redirect_path() {
                logger.restore_stderr();
                turborepo_stdio::stdoutln!("Verbose logs written to {path}");
            }
            Ok(0)
        }
        Command::Prune {
            scope,
            scope_arg,
            docker,
            production,
            output_dir,
            use_gitignore,
        } => {
            let event = CommandEventBuilder::new("prune").with_parent(root_telemetry);
            event.track_call();
            let scope = scope_arg
                .as_ref()
                .or(scope.as_ref())
                .cloned()
                .unwrap_or_default();
            let docker = *docker;
            let production = *production;
            let output_dir = output_dir.clone();
            let use_gitignore = use_gitignore.unwrap_or(true);
            let base = run_ctx(cli_args, repo_root, version, color_config, env, resolved)?;
            event.track_ui_mode(base.ui_mode());
            let event_child = event.child();
            prune::prune(
                &base,
                &scope,
                docker,
                production,
                &output_dir,
                use_gitignore,
                event_child,
            )
            .await?;
            Ok(0)
        }
        Command::Completion { shell } => {
            CommandEventBuilder::new("completion")
                .with_parent(root_telemetry)
                .track_call();
            turborepo_stdio::stdout!("{}", Args::completion_script((*shell).into()));
            Ok(0)
        }
    }
}

fn finalize_chrome_profile(logger: &TurboSubscriber, version: &str) {
    let Some(file_path) = logger.chrome_tracing_file() else {
        return;
    };

    let _ = logger.flush_chrome_tracing();

    if let Err(e) = inject_trace_metadata(std::path::Path::new(&file_path), version) {
        warn!("Failed to inject trace metadata: {e}");
    }

    let md_path = format!("{file_path}.md");
    if let Err(e) = turborepo_profile_md::trace_to_markdown(
        std::path::Path::new(&file_path),
        std::path::Path::new(&md_path),
    ) {
        warn!("Failed to generate profile markdown: {e}");
    }
}
