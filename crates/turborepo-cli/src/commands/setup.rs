//! Native local/frozen/no-lock provisioning, then locked dependency setup
//! with the managed tools, plus read-only checks/plans. Never runs Turborepo
//! tasks.

use std::{sync::Arc, time::Instant};

use miette::Diagnostic;
use thiserror::Error;
use turborepo_repository::toolchain::ToolchainId;
use turborepo_setup::{
    AdapterId, SetupSession,
    git::{Git, GitCli},
    host_tools::HostToolConfig,
    source_policy::ToolDownloadPolicy,
};
pub(crate) use turborepo_setup_engine::authorization;
pub(crate) mod trust;
use turborepo_style::ColorConfig;
use turborepo_turbo_json::ToolPolicy;

use crate::cli::{Args, SetupArgs};

fn setup_session() -> SetupSession {
    SetupSession::new()
}

mod catalog;
mod check;
mod cleanup;
mod dependencies;
pub(crate) mod effective;
mod installer;
mod lock_diagnostics;
#[cfg(windows)]
mod msvc;
mod no_lock;
mod offline;
mod output;
mod plan;
mod provision;
mod root;
mod telemetry;

#[derive(Debug, Error, Diagnostic)]
pub enum Error {
    #[error("`turbo setup` requires root futureFlags.experimentalSetup to be true")]
    #[diagnostic(
        code(turbo::setup::disabled),
        help(
            "Set \"futureFlags\": {{\"experimentalSetup\": true}} in the root turbo.json or \
             turbo.jsonc. Select the intended repository with --cwd=<root> if necessary."
        )
    )]
    Disabled,
    #[error("--update-lock cannot be used in frozen mode (inferred in CI)")]
    #[diagnostic(help("For an intentional lock refresh in CI, pass --no-frozen --update-lock."))]
    FrozenUpdateLock,
    #[error(
        "this setup mode is not implemented; use local or frozen provisioning, --plan reports or \
         --check readiness checks"
    )]
    #[diagnostic(
        code(turbo::setup::not_implemented),
        help(
            "Use the repository's documented toolchain and dependency installation steps for now. \
             No tools, dependencies, or locks were changed."
        )
    )]
    NotImplemented,
    #[error("unsupported setup request: {0}")]
    Unsupported(Unsupported),
    #[error("managed tools are not supported on musl Linux hosts such as Alpine")]
    #[diagnostic(
        code(turbo::setup::musl_host),
        help("Managed setup requires a supported macOS, GNU Linux or Windows x64 host.")
    )]
    MuslHost,
    #[error("cannot classify this Linux host's C library: {0}")]
    #[diagnostic(
        code(turbo::setup::unclassified_libc),
        help(
            "turbo reads the ELF interpreter of /bin/sh, then looks for libc.so.6 beside the \
             glibc loader or in system library directories. On musl it reads the loader's \
             embedded release. Managed setup requires a glibc host with readable system files."
        )
    )]
    UnclassifiedLibc(turborepo_platform::LibcError),
    #[error(transparent)]
    #[diagnostic(transparent)]
    LockDiagnostics(#[from] lock_diagnostics::Error),
    #[error(
        "offline setup needs tools that are missing or changed in the tool store; nothing was \
         installed:\n{0}\nRun turbo setup --tools-only without --offline to download and verify \
         them."
    )]
    OfflineMissing(String),
    #[error("--no-lock needs a Node declaration in the repository root")]
    #[diagnostic(
        code(turbo::setup::no_lock_node),
        help(
            "Declare Node in .nvmrc, .node-version, or package.json (devEngines.runtime or \
             engines.node). --no-lock provisions only Node and an optional exact npm or pnpm. No \
             tools, dependencies, or locks were changed."
        )
    )]
    NoLockNode,
    #[error(
        "--no-lock provisions only Node with npm or pnpm, but the repository declares {0}; \
         clone-local setup for it is not supported yet"
    )]
    #[diagnostic(
        code(turbo::setup::no_lock_tool),
        help("No tools, dependencies, or locks were changed.")
    )]
    NoLockTool(String),
    #[error(transparent)]
    SourcePolicy(#[from] turborepo_setup::source_policy::Error),
    #[error(transparent)]
    Mirror(#[from] turborepo_setup::mirror::Error),
    #[error(transparent)]
    Activation(#[from] turborepo_setup::activation::Error),
    #[error(transparent)]
    HostTools(#[from] turborepo_setup::host_tools::Error),
    #[error(transparent)]
    Storage(#[from] turborepo_setup::lock::StorageError),
    #[error(transparent)]
    Lock(#[from] turborepo_setup::lock::Error),
    #[error(transparent)]
    Reconcile(#[from] turborepo_setup::lock::reconcile::Error),
    #[error(transparent)]
    Node(#[from] turborepo_setup::node_provision::Error),
    #[error(transparent)]
    Registry(#[from] turborepo_setup::pnpm_provision::Error),
    #[error(transparent)]
    Native(#[from] turborepo_setup::native_baseline::Error),
    #[error(transparent)]
    Ephemeral(#[from] turborepo_setup::ephemeral_reconcile::Error),
    #[error(transparent)]
    Uv(#[from] turborepo_setup::uv_provision::Error),
    #[error(transparent)]
    UvResolution(#[from] turborepo_setup::uv_resolution::Error),
    #[error(transparent)]
    Rustup(#[from] turborepo_setup::rustup_provision::Error),
    #[error(transparent)]
    Python(#[from] turborepo_setup::python_provision::Error),
    #[error(transparent)]
    PythonResolution(#[from] turborepo_setup::python_resolution::Error),
    #[error(transparent)]
    Rust(#[from] turborepo_setup::rust_provision::Error),
    #[error(transparent)]
    Artifact(#[from] turborepo_setup::artifact_provision::Error),
    #[error(
        "setup.additionalTools changed for {0:?}; run `turbo setup` locally and commit the \
         updated turbo.lock"
    )]
    AdditionalToolDrift(std::collections::BTreeSet<String>),
    #[error(transparent)]
    Catalog(#[from] turborepo_setup_catalog::Error),
    #[error(
        "--offline cannot find the downloads of setup.additionalTools {0:?}, which turbo.lock \
         does not record yet; run `turbo setup --tools-only` without --offline and commit \
         turbo.lock"
    )]
    CatalogOffline(std::collections::BTreeSet<String>),
    #[error(transparent)]
    Go(#[from] turborepo_setup::go_provision::Error),
    #[error(transparent)]
    GoResolution(#[from] turborepo_setup::go_resolution::Error),
    #[error(transparent)]
    Bun(#[from] turborepo_setup::bun_provision::Error),
    #[error(transparent)]
    Install(#[from] turborepo_tool_install::Error),
    #[error(transparent)]
    Dependencies(#[from] dependencies::Error),
    #[error(transparent)]
    Io(turbopath::IoError),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Root(#[from] root::Error),
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
    #[cfg(windows)]
    #[error(transparent)]
    Signal(#[from] turborepo_signals::listeners::Error),
}

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum Unsupported {
    #[error(
        "turbo.lock selects tools that the setup policy skips; remove the skip or the locked tools"
    )]
    SetupPolicySkipsLockedTools,
    #[error("JavaScript skip with declared JavaScript tools and managed native tools")]
    JavaScriptSkipWithNativeTools,
    #[error(
        "--offline cannot resolve --update-lock; run turbo setup --tools-only --no-frozen \
         --update-lock without --offline"
    )]
    OfflineUpdateLock,
    #[error(
        "--no-lock cannot install locked dependencies, because installers run with the managed \
         tools that turbo.lock records; add --tools-only"
    )]
    NoLockDependencies,
    #[error("cannot select setup check host platform")]
    CheckHostPlatform,
    #[error(
        "TURBO_SETUP_HOST_TOOLS does not match the tools recorded by turbo setup; run turbo setup"
    )]
    HostToolsMismatch,
    #[error("setup discovery changed during check; retry turbo setup")]
    DiscoveryChangedDuringCheck,
    #[error("missing native selection")]
    MissingNativeSelection,
    #[error("a native Node declaration is required")]
    NativeNodeDeclarationRequired,
    #[error("missing native record")]
    MissingNativeRecord,
    #[error("setup discovery changed during offline reuse; retry turbo setup")]
    DiscoveryChangedDuringOfflineReuse,
    #[error(
        "offline setup requires turbo.lock; run turbo setup --tools-only online and commit the \
         lock"
    )]
    OfflineLockMissingOnline,
    #[error(
        "offline setup cannot resolve changed tool declarations; run turbo setup --tools-only \
         without --offline"
    )]
    OfflineDeclarationsChanged,
    #[error("offline setup requires turbo.lock")]
    OfflineLockMissing,
    #[error("--plan --force reports reinstalls of locked selections and requires turbo.lock")]
    PlanForceLockRequired,
    #[error("setup discovery changed during plan; retry turbo setup")]
    DiscoveryChangedDuringPlan,
    #[error(
        "managed setup is not qualified for Windows arm64, including x64 turbo under emulation; \
         use WSL or a Windows x64 machine"
    )]
    WindowsArm64,
    #[error("managed promotion requires macOS, GNU Linux or Windows x64")]
    PromotionHost,
    #[error("managed promotion requires macOS or GNU Linux")]
    PromotionHostNoLibc,
    #[error("managed setup could not confirm a Windows x64 host")]
    WindowsHostUnconfirmed,
    #[error("setup discovery changed during provisioning")]
    DiscoveryChangedDuringProvisioning,
    #[error("unsafe .turbo storage path")]
    UnsafeStoragePath,
    #[error(
        "only managed Node, npm, pnpm, uv, Python, Rust, Go, Yarn, Bun, and additional tools are \
         supported"
    )]
    ManagedToolsCohort,
    #[error("invalid locked Node version")]
    InvalidLockedNodeVersion,
    #[error("locked Node does not satisfy native declarations")]
    LockedNodeDeclarationMismatch,
    #[error("package manager provisioning")]
    PackageManagerProvisioning,
    #[error("invalid locked uv version")]
    InvalidLockedUvVersion,
    #[error("locked uv does not satisfy native declarations")]
    LockedUvDeclarationMismatch,
    #[error("invalid locked Python version")]
    InvalidLockedPythonVersion,
    #[error("locked Python does not satisfy native declarations")]
    LockedPythonDeclarationMismatch,
    #[error("managed Rust requires locked rustup")]
    RustRequiresRustup,
    #[error("managed Rust requires a root rust-toolchain declaration")]
    RustToolchainDeclarationRequired,
    #[error("locked Rust does not satisfy the rust-toolchain declaration")]
    LockedRustToolchainMismatch,
    #[error("locked Go does not satisfy native declarations")]
    LockedGoDeclarationMismatch,
    #[error("turbo.lock Go selection is undeclared")]
    GoSelectionUndeclared,
    #[error("turbo.lock selects no managed tools")]
    LockSelectsNoManagedTools,
    #[error("a native Node or uv declaration is required")]
    NativeNodeOrUvDeclarationRequired,
    #[error("offline setup requires turbo.lock; run turbo setup --tools-only without --offline")]
    OfflineLockMissingToolsOnly,
    #[error("locked provisioning requires turbo.lock")]
    LockedProvisioningLockRequired,
    #[error("frozen mode requires turbo.lock")]
    FrozenLockRequired,
}

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Provision,
    Plan,
    Check,
}

#[derive(Debug, PartialEq, Eq)]
enum LockMode {
    Write,
    Frozen,
    NoLock,
}

/// A typed, normalized request, not task execution options.
#[derive(Debug, PartialEq, Eq)]
struct SetupRequest {
    mode: Mode,
    lock: LockMode,
    force: bool,
    offline: bool,
    tools_only: bool,
    update_lock: bool,
}

impl SetupRequest {
    fn new(args: &SetupArgs, is_ci: bool) -> Result<Self, Error> {
        // Explicit conflicts are enforced by the argument parser. --no-lock
        // overrides only the inferred CI default, not explicit --frozen.
        let lock = if args.no_lock {
            LockMode::NoLock
        } else if args.frozen || (is_ci && !args.no_frozen) {
            LockMode::Frozen
        } else {
            LockMode::Write
        };
        if args.update_lock && lock == LockMode::Frozen {
            return Err(Error::FrozenUpdateLock);
        }
        Ok(Self {
            mode: if args.plan {
                Mode::Plan
            } else if args.check {
                Mode::Check
            } else {
                Mode::Provision
            },
            lock,
            force: args.force,
            offline: args.offline,
            tools_only: args.tools_only,
            update_lock: args.update_lock,
        })
    }
}

/// The CLI entry point: setup, then standard telemetry about its outcome. Only
/// after the outcome is final, so telemetry cannot affect it.
pub(crate) fn run_with_telemetry(
    args: &Args,
    setup_args: &SetupArgs,
    color_config: ColorConfig,
) -> Result<i32, Error> {
    let started = Instant::now();
    let console = output::Console::new(output::Style {
        mode: output::Mode::current(turborepo_ci::is_ci(), setup_args.verbose),
        color: color_config,
    });
    let session = setup_session();
    let mut report = telemetry::Report::default();
    let result = run_observed(
        args,
        setup_args,
        Arc::new(GitCli),
        &mut report,
        &console,
        &session,
    )
    .and_then(|completed| {
        console
            .final_line(&completed, started.elapsed())
            .map_err(|source| {
                crate::commands::setup::Error::Io(turbopath::IoError::new(
                    "run_with_telemetry",
                    source,
                ))
            })
    });
    telemetry::record(&session, &report, &result, started.elapsed(), color_config);
    session.shutdown_background();
    result
}

/// `turbo setup` before runtime and telemetry start.
pub(crate) struct Setup<'a> {
    pub args: &'a Args,
    pub setup_args: &'a SetupArgs,
    pub color_config: ColorConfig,
}

impl crate::cli::PreRuntimeCommand for Setup<'_> {
    type Context = ();
    type Error = Error;

    fn run(self, (): ()) -> Result<i32, Error> {
        run_with_telemetry(self.args, self.setup_args, self.color_config)
    }
}

/// Production setup without telemetry, so tests never initialize it.
#[cfg(test)]
pub(crate) fn run(args: &Args, setup_args: &SetupArgs, git: Arc<dyn Git>) -> Result<i32, Error> {
    let (console, _) = output::Console::capture(output::Mode::Plain);
    let session = setup_session();
    run_observed(
        args,
        setup_args,
        git,
        &mut telemetry::Report::default(),
        &console,
        &session,
    )
    .map(|completed| completed.exit_code())
}

fn run_observed(
    args: &Args,
    setup_args: &SetupArgs,
    git: Arc<dyn Git>,
    report: &mut telemetry::Report,
    console: &output::Console,
    session: &SetupSession,
) -> Result<output::Completed, Error> {
    #[cfg(windows)]
    exit_on_relayed_ctrl_c()?;
    let invocation = match args.cwd.as_deref() {
        Some(cwd) => turbopath::AbsoluteSystemPathBuf::from_cwd(cwd)?,
        None => turbopath::AbsoluteSystemPathBuf::cwd()?,
    };
    run_reporting(
        args,
        setup_args,
        None,
        git,
        report,
        console,
        session,
        || Ok(ToolDownloadPolicy::inspect(invocation.as_std_path())?),
    )
}

/// Setup runs before turbo's signal handler and has no graceful phase, so a
/// console Ctrl+C ends it through the default handler. The npm wrapper relays
/// Ctrl+C over a pipe instead under a package manager terminal; end setup the
/// same way, so locks release with the process and the transaction resumes.
#[cfg(windows)]
fn exit_on_relayed_ctrl_c() -> Result<(), Error> {
    const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;
    if let Some(mut relay) = turborepo_signals::listeners::wrapper_ctrl_c()? {
        std::thread::spawn(move || {
            if let Some(Some(_)) = relay.blocking_recv() {
                crate::process_exit::exit(STATUS_CONTROL_C_EXIT as i32);
            }
        });
    }
    Ok(())
}

// Trusted internal fixture injection only: never a CLI flag, repo URL or env
// override.
#[cfg(all(
    test,
    any(
        all(
            any(target_arch = "x86_64", target_arch = "aarch64"),
            any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))
        ),
        all(windows, target_arch = "x86_64")
    )
))]
fn run_with_policy(
    args: &Args,
    setup_args: &SetupArgs,
    transports: Option<provision::Transports>,
    git: Arc<dyn Git>,
    preflight: impl Fn() -> Result<ToolDownloadPolicy, Error>,
) -> Result<i32, Error> {
    let (console, _) = output::Console::capture(output::Mode::Plain);
    let session = setup_session();
    run_reporting(
        args,
        setup_args,
        transports,
        git,
        &mut telemetry::Report::default(),
        &console,
        &session,
        preflight,
    )
    .map(|completed| completed.exit_code())
}

#[cfg(all(
    test,
    any(
        all(
            any(target_arch = "x86_64", target_arch = "aarch64"),
            any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))
        ),
        all(windows, target_arch = "x86_64")
    )
))]
fn run_with_host_tools(
    args: &Args,
    setup_args: &SetupArgs,
    transports: Option<provision::Transports>,
    host_config: HostToolConfig,
    git: Arc<dyn Git>,
    preflight: impl Fn() -> Result<ToolDownloadPolicy, Error>,
) -> Result<(i32, String), Error> {
    let (console, captured) = output::Console::capture(output::Mode::Plain);
    let session = setup_session();
    let completed = run_reporting_with_host(
        args,
        setup_args,
        transports,
        Some(host_config),
        git,
        &mut telemetry::Report::default(),
        &console,
        &session,
        preflight,
    )?;
    let code = completed.exit_code();
    let stdout = captured.out();
    Ok((code, stdout))
}

#[allow(clippy::too_many_arguments)]
fn run_reporting(
    args: &Args,
    setup_args: &SetupArgs,
    transports: Option<provision::Transports>,
    git: Arc<dyn Git>,
    report: &mut telemetry::Report,
    console: &output::Console,
    session: &SetupSession,
    preflight: impl Fn() -> Result<ToolDownloadPolicy, Error>,
) -> Result<output::Completed, Error> {
    run_reporting_with_host(
        args, setup_args, transports, None, git, report, console, session, preflight,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_reporting_with_host(
    args: &Args,
    setup_args: &SetupArgs,
    transports: Option<provision::Transports>,
    host_config: Option<HostToolConfig>,
    git: Arc<dyn Git>,
    report: &mut telemetry::Report,
    console: &output::Console,
    session: &SetupSession,
    preflight: impl Fn() -> Result<ToolDownloadPolicy, Error>,
) -> Result<output::Completed, Error> {
    // Discovery reads files/Git metadata: no language-tool probes, environment
    // config pipeline, graph, package manager detection, or local CLI handoff.
    let discovery = root::Discovery::capture(args, git)?;
    tracing::debug!("setup root: {}", discovery.root_path());
    if !discovery.flags().experimental_setup {
        return Err(Error::Disabled);
    }
    report.gate_passed();

    let request = SetupRequest::new(setup_args, turborepo_ci::is_ci())?;
    report.request(&request);
    // Validate TURBO_SETUP_HOST_TOOLS early across all modes so unknown tool
    // IDs fail fast before any lock, store, or network access.
    let host_config = match host_config {
        Some(config) => config,
        None => HostToolConfig::from_env()?,
    };
    let eligible = discovery.source_eligibility();
    let plan = effective::Plan::new(
        discovery.policy(),
        [
            (eligible.node(), ToolchainId::JAVASCRIPT),
            (eligible.cargo(), ToolchainId::RUST),
            (eligible.python(), ToolchainId::PYTHON),
            (eligible.go(), ToolchainId::GO),
        ]
        .into_iter()
        .filter_map(|(eligible, id)| eligible.then_some(id)),
        request.tools_only,
    );
    validate(&request, plan.tools_only())?;
    if args.test_run {
        return Err(Error::NotImplemented);
    }
    // Rust, Python and Go have managed setup adapters; a skip policy ignores
    // their declarations. Managed run derives the same ecosystems.
    let ecosystems = effective::ecosystems(&discovery.flags(), discovery.policy());
    let skipped = |id: &ToolchainId| {
        plan.toolchain(id)
            .is_some_and(|t| t.tools.0 == ToolPolicy::Skip)
    };
    let javascript = plan
        .toolchain(&ToolchainId::JAVASCRIPT)
        .map_or(ToolPolicy::Skip, |t| t.tools.0);
    // Preserve current workspace gating, with explicit policy skips disabling
    // interpretation of that ecosystem's declarations.
    let snapshot = turborepo_setup::lock::Snapshot::capture_with(
        discovery.snapshot_root()?.as_std_path(),
        // Python declarations are captured only when experimentalPythonWorkspaces
        // is on; otherwise uv.toml/pyproject.toml are neither read nor locked.
        ecosystems,
    )?;
    if snapshot.previous_lock().is_some_and(|lock| {
        lock.tools().values().any(|tool| {
            let id = match AdapterId::parse(&tool.adapter) {
                Some(AdapterId::Node | AdapterId::Npm | AdapterId::Pnpm | AdapterId::Yarn) => {
                    Some(ToolchainId::JAVASCRIPT)
                }
                Some(AdapterId::Rust | AdapterId::Rustup) => Some(ToolchainId::RUST),
                Some(AdapterId::Uv | AdapterId::Python) => Some(ToolchainId::PYTHON),
                Some(AdapterId::Go) => Some(ToolchainId::GO),
                _ => None,
            };
            id.is_some_and(|id| skipped(&id))
        })
    }) {
        return Err(Error::Unsupported(Unsupported::SetupPolicySkipsLockedTools));
    }
    for line in plan.report() {
        turborepo_stdio::stdoutln!("{line}");
    }
    // Managed Rust's Windows linker is an external prerequisite: reported,
    // never installed, and never a failure.
    #[cfg(windows)]
    if plan
        .toolchain(&ToolchainId::RUST)
        .is_some_and(|t| t.tools.0 != ToolPolicy::Skip)
        && snapshot
            .declarations()
            .contains_key(AdapterId::Rust.as_str())
    {
        msvc::report();
    }
    if javascript == ToolPolicy::Skip {
        // The current snapshot has no JavaScript enable switch. Never provision
        // JavaScript against an explicit skip while preparing a native cohort.
        if plan.all_tools_skipped() {
            if snapshot
                .previous_lock()
                .is_some_and(|lock| !lock.tools().is_empty())
            {
                return Err(Error::Unsupported(Unsupported::SetupPolicySkipsLockedTools));
            }
            turborepo_stdio::stdoutln!("Nothing to prepare: every toolchain is skipped.");
            return Ok(output::Completed::Reported(0));
        }
        if snapshot.declarations().keys().any(|id| {
            matches!(
                AdapterId::parse(id),
                Some(AdapterId::Node | AdapterId::Npm | AdapterId::Pnpm | AdapterId::Yarn)
            )
        }) {
            return Err(Error::Unsupported(
                Unsupported::JavaScriptSkipWithNativeTools,
            ));
        }
    }
    // Never silently: version-manager files are reported, not read as requests.
    if let Some(report) = turborepo_setup::version_managers::report(
        &snapshot.ignored_declarations(),
        snapshot.declarations(),
    ) {
        turborepo_stdio::stderrln!("{report}");
    }
    // Decided before any download, so a missing ecosystem lockfile fails first.
    let dependencies = dependencies::Dependencies::select(&discovery, &plan, &snapshot, &request)?;
    let ecosystems = snapshot.ecosystems();
    let tool_store = transports
        .as_ref()
        .and_then(provision::Transports::tool_store);
    catalog::refuse_offline(&snapshot, &request)?;
    if request.mode == Mode::Check {
        return check::run(
            &discovery,
            snapshot,
            &host_config,
            &dependencies,
            tool_store.as_deref(),
            preflight,
        )
        .map(output::Completed::Reported);
    }
    if request.mode == Mode::Plan {
        let spinner = std::cell::RefCell::new(None);
        let status =
            |message: Option<&str>| *spinner.borrow_mut() = message.map(|m| console.spinner(m));
        let report = plan::report_with_host(
            &discovery,
            snapshot,
            &request,
            &host_config,
            &dependencies,
            transports,
            preflight,
            &status,
            session,
        )?;
        drop(spinner);
        turborepo_stdio::stdoutln!("{report}");
        return Ok(output::Completed::Reported(0));
    }
    // Offline setup reuses the trusted installation or trees already in the
    // tool store; enabled dependencies then install offline from the native
    // caches.
    // Clone-local --no-lock runs only when every dependency is skipped
    // (`validate`).
    let declared = snapshot.declarations();
    // `rustup toolchain install` still writes to the terminal, which a spinner
    // would draw over.
    let ids: Vec<_> = declared.keys().map(String::as_str).collect();
    let preparing_message = format!("Preparing {}", ids.join(", "));
    let preparing = (!declared.contains_key(AdapterId::Rust.as_str()))
        .then(|| console.spinner(&preparing_message));
    // Lock resolution only makes HTTP requests and runs before rustup, so it
    // gets its own spinner when the preparing spinner is off.
    let lock_spinner = std::cell::RefCell::new(None);
    let lock_status = |message: Option<&str>| match (&preparing, message) {
        (Some(spinner), message) => spinner.set_message(message.unwrap_or(&preparing_message)),
        (None, Some(message)) => *lock_spinner.borrow_mut() = Some(console.spinner(message)),
        (None, None) => drop(lock_spinner.borrow_mut().take()),
    };
    let tools = if request.offline {
        offline::run(
            &discovery,
            snapshot,
            &request,
            &host_config,
            transports,
            preflight,
            session,
        )
    } else if request.lock == LockMode::NoLock {
        no_lock::run(
            &discovery,
            snapshot,
            &host_config,
            transports,
            preflight,
            session,
        )
    } else {
        provision::run(
            &discovery,
            snapshot,
            &request,
            &host_config,
            transports,
            preflight,
            &lock_status,
            session,
        )
    }?;
    let root = discovery.snapshot_root()?.as_std_path();
    drop(preparing);
    report.downloaded_bytes = tools.downloaded_bytes;
    report.tools_installed = tools.installed();
    report.tools_reused = tools.reused();
    console.tools(&tools).map_err(|source| {
        crate::commands::setup::Error::Io(turbopath::IoError::new(
            "run_reporting_with_host",
            source,
        ))
    })?;
    // Until turbo.lock is committed, every run repeats what the run that wrote
    // it said. --no-lock ignores turbo.lock, so it never asks for a commit.
    let lock = tools.lock_written.or_else(|| {
        if request.lock == LockMode::NoLock {
            return None;
        }
        Some(match discovery.uncommitted_lock()? {
            root::UncommittedLock::New => output::LockReminder::Created,
            root::UncommittedLock::Modified => output::LockReminder::Updated,
        })
    });
    let deps = match dependencies.install(root, ecosystems, tool_store, console) {
        Ok(deps) => deps,
        Err(error) => {
            console.lock_reminder(lock.as_ref()).map_err(|source| {
                crate::commands::setup::Error::Io(turbopath::IoError::new(
                    "run_reporting_with_host",
                    source,
                ))
            })?;
            return Err(error.into());
        }
    };
    console.skips(&deps).map_err(|source| {
        crate::commands::setup::Error::Io(turbopath::IoError::new(
            "run_reporting_with_host",
            source,
        ))
    })?;
    Ok(output::Completed::Provisioned { deps, lock })
}

/// Whether setup provisions for this host. On Windows only a confirmed x64
/// machine qualifies: arm64 hosts, including x64 turbo under emulation, and
/// unidentified hosts are refused.
pub(crate) fn platform_supported() -> bool {
    provision::platform().is_ok()
}

/// The installation a repository's record names in a tool store, as fixtures
/// inspect it.
#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(feature = "test-support"), allow(dead_code))]
pub struct RecordedInstallation {
    /// The record's bytes.
    pub record: Vec<u8>,
    /// A `--no-lock` clone's recorded selection.
    pub selection: Option<Vec<u8>>,
    pub tools: Vec<turborepo_tool_install::Tool>,
    /// The environment's `bin`.
    pub bin: std::path::PathBuf,
    /// `<store>/repos/<repo>/bin`, the link `.turbo/bin` names.
    pub stable_bin: std::path::PathBuf,
    /// Each sealed tree's root, by tool id.
    pub trees: std::collections::BTreeMap<String, std::path::PathBuf>,
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(feature = "test-support"), allow(dead_code))]
impl RecordedInstallation {
    pub fn tree(&self, id: &str) -> &std::path::Path {
        &self.trees[id]
    }
}

/// What `root`'s record in `tool_store` names, if it names a usable
/// environment. Reads only; fixture inspection only.
#[cfg(any(test, feature = "test-support"))]
pub fn recorded_installation_for_tests(
    root: &std::path::Path,
    tool_store: &std::path::Path,
) -> Result<Option<RecordedInstallation>, String> {
    let error = |e: &dyn std::fmt::Display| e.to_string();
    let root = root.canonicalize().map_err(|e| error(&e))?;
    let store = trust::user_store(Some(tool_store), &root).map_err(|e| error(&e))?;
    let trust = trust::TrustStore::new(&store, &root).map_err(|e| error(&e))?;
    let Some(env) = trust.recorded_env().map_err(|e| error(&e))? else {
        return Ok(None);
    };
    let activation = store.activate(&root, &env).map_err(|e| error(&e))?;
    let seal =
        std::fs::read(activation.bin().with_file_name("seal.json")).map_err(|e| error(&e))?;
    let seal: serde_json::Value = serde_json::from_slice(&seal).map_err(|e| error(&e))?;
    let tools: Vec<turborepo_tool_install::Tool> =
        serde_json::from_value(seal["tools"].clone()).map_err(|e| error(&e))?;
    let mut trees = std::collections::BTreeMap::new();
    for tool in &tools {
        if let Some(tree) = store.sealed_tree(tool).map_err(|e| error(&e))? {
            trees.insert(tool.id.clone(), tree);
        }
    }
    Ok(Some(RecordedInstallation {
        record: std::fs::read(trust.path()).map_err(|e| error(&e))?,
        selection: trust.clone_local_selection().map_err(|e| error(&e))?,
        tools,
        bin: activation.bin().to_owned(),
        stable_bin: activation.stable_bin().to_owned(),
        trees,
    }))
}

/// Installs `tools` into `tool_store`, or the user's located tool store, and
/// records them for `root` exactly as setup publishes them, so binary tests
/// can drive managed activation without downloads. `selection` is what a
/// `--no-lock` clone records without turbo.lock. `stage` writes one tool's
/// tree. Returns the record's path. Fixture injection only.
#[cfg(feature = "test-support")]
pub fn install_tools_for_tests(
    root: &std::path::Path,
    tool_store: Option<&std::path::Path>,
    tools: Vec<turborepo_tool_install::Tool>,
    selection: Option<&[u8]>,
    stage: impl FnMut(
        &turborepo_tool_install::Tool,
        &std::path::Path,
    ) -> Result<(), turborepo_tool_install::Error>,
) -> Result<std::path::PathBuf, String> {
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let user_store = trust::user_store(tool_store, &root).map_err(|e| e.to_string())?;
    let trust = trust::TrustStore::new(&user_store, &root).map_err(|e| e.to_string())?;
    let tools = turborepo_tool_install::Selection::new(tools).map_err(|e| e.to_string())?;
    user_store
        .begin_setup(&root, turborepo_tool_install::Reuse::Sealed)
        .and_then(|session| {
            session.ensure(&tools, stage, |env| {
                trust
                    .publish(env, selection)
                    .map_err(|source| turborepo_tool_install::Error::Io {
                        operation: "install_tools_for_tests",
                        source,
                    })
            })
        })
        .map_err(|e| e.to_string())?;
    Ok(trust.path())
}

/// `turbo setup --frozen --tools-only` against loopback fixture artifacts,
/// publishing trust evidence in `tool_store`, so binary tests can exercise
/// real managed activation. Fixture injection only, like `run_with_policy`.
#[cfg(feature = "test-support")]
pub fn frozen_tools_for_tests(
    invocation: &std::path::Path,
    tool_store: &std::path::Path,
    origin: &str,
    policy: impl Fn() -> Result<ToolDownloadPolicy, turborepo_setup::source_policy::Error>,
) -> Result<i32, String> {
    setup_for_tests(
        invocation,
        tool_store,
        origin,
        &["--frozen", "--tools-only"],
        policy,
    )
}

/// `turbo setup <flags>` from `invocation`, like `frozen_tools_for_tests`, so
/// binary tests can also create `turbo.lock` from loopback release metadata.
#[cfg(feature = "test-support")]
pub fn setup_for_tests(
    invocation: &std::path::Path,
    tool_store: &std::path::Path,
    origin: &str,
    flags: &[&str],
    policy: impl Fn() -> Result<ToolDownloadPolicy, turborepo_setup::source_policy::Error>,
) -> Result<i32, String> {
    use turborepo_setup::{
        node_provision::NodeTransport, pnpm_provision::PnpmTransport,
        registry_resolution::RegistryTransport,
    };
    let words = ["turbo", "setup"]
        .iter()
        .chain(flags)
        .chain(&["--cwd"])
        .map(std::ffi::OsString::from)
        .chain([invocation.as_os_str().to_owned()])
        .collect();
    let args = Args::parse_args(words).map_err(|error| error.to_string())?;
    let Some(crate::cli::Command::Setup { setup_args }) = &args.command else {
        unreachable!("the words select setup");
    };
    let transports = provision::Transports {
        tool_store: Some(tool_store.to_owned()),
        registry: RegistryTransport::loopback_http_for_tests(origin).map_err(|e| e.to_string())?,
        node: NodeTransport::loopback_http_for_tests(origin).map_err(|e| e.to_string())?,
        pnpm: PnpmTransport::loopback_http_for_tests(origin).map_err(|e| e.to_string())?,
        uv: turborepo_setup::uv_resolution::UvTransport::loopback_http_for_tests(origin)
            .map_err(|e| e.to_string())?,
        rustup: turborepo_setup::rustup_provision::RustupTransport::loopback_http_for_tests(origin)
            .map_err(|e| e.to_string())?,
        python: turborepo_setup::python_resolution::PythonTransport::loopback_http_for_tests(
            origin,
        )
        .map_err(|e| e.to_string())?,
        catalog: None,
        artifact: None,
        go: turborepo_setup::go_resolution::GoTransport::loopback_http_for_tests(origin)
            .map_err(|e| e.to_string())?,
        bun: turborepo_setup::bun_provision::BunTransport::loopback_http_for_tests(origin)
            .map_err(|e| e.to_string())?,
    };
    // Like run_with_policy, never telemetry. Binary tests run real Git.
    let console = output::Console::new(output::Style {
        mode: output::Mode::current(turborepo_ci::is_ci(), setup_args.verbose),
        color: ColorConfig::new(true),
    });
    let session = setup_session();
    run_reporting(
        &args,
        setup_args,
        Some(transports),
        Arc::new(GitCli),
        &mut telemetry::Report::default(),
        &console,
        &session,
        || Ok(policy()?),
    )
    .map(|completed| completed.exit_code())
    .map_err(|e| e.to_string())
}

#[cfg(test)]
fn validate_request(request: &SetupRequest) -> Result<(), Error> {
    validate(request, request.tools_only)
}

fn validate(request: &SetupRequest, tools_only: bool) -> Result<(), Error> {
    // Plans report locked reinstalls or proposed resolution, never both.
    let read_only = match request.mode {
        Mode::Check => !request.force && !request.update_lock,
        Mode::Plan => !(request.force && request.update_lock),
        Mode::Provision => false,
    };
    if read_only && request.lock != LockMode::NoLock {
        // CI/frozen/offline never change read-only modes into resolution or repair.
        return Ok(());
    }
    // Force reinstalls existing locked selections, independently of local
    // Write normalization. Combined force/refresh remains fail-closed.
    if request.mode != Mode::Provision
        || (request.lock == LockMode::NoLock
            && (request.force || request.update_lock || request.offline))
        || (request.force && request.update_lock)
    {
        return Err(Error::NotImplemented);
    }
    // Offline installs only from the tool store; resolution needs the network.
    if request.offline && request.update_lock {
        return Err(Error::Unsupported(Unsupported::OfflineUpdateLock));
    }
    // Installers run with the activation that turbo.lock records. Offline,
    // they use their native offline modes (`dependencies`).
    if !tools_only && request.lock == LockMode::NoLock {
        return Err(Error::Unsupported(Unsupported::NoLockDependencies));
    }
    Ok(())
}

#[cfg(all(
    test,
    any(target_arch = "x86_64", target_arch = "aarch64"),
    any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))
))]
#[path = "setup/tests.rs"]
mod provisioning_tests;

#[cfg(all(test, windows, target_arch = "x86_64"))]
#[path = "setup/windows_tests.rs"]
mod windows_provisioning_tests;

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;
    use crate::cli::Command;

    fn request(flags: &[&str], ci: bool) -> Result<SetupRequest, Error> {
        let words = ["turbo", "setup"].into_iter().chain(flags.iter().copied());
        let args = Args::parse_args(words.map(OsString::from).collect()).unwrap();
        let Some(Command::Setup { setup_args }) = args.command else {
            panic!("expected setup");
        };
        SetupRequest::new(&setup_args, ci)
    }

    #[test]
    fn platform_qualification_follows_the_host_libc_not_the_build_target() {
        use turborepo_platform::Libc;
        let arch = cfg!(any(target_arch = "x86_64", target_arch = "aarch64"));
        let libc = turborepo_platform::host_libc();
        let host = cfg!(target_os = "macos") || matches!(libc, Ok(Some(Libc::Glibc { .. })));
        // An x64 build qualifies only on an x64 host, not under arm64 emulation.
        let windows = cfg!(all(windows, target_arch = "x86_64"))
            && provision::windows_host_machine() == Some(0x8664);
        let platform = provision::platform();
        assert_eq!(platform.is_ok(), (arch && host) || windows);
        if cfg!(target_os = "linux") && arch && matches!(libc, Ok(Some(Libc::Musl { .. }))) {
            assert!(matches!(platform, Err(Error::MuslHost)));
        }
        if cfg!(windows) && provision::windows_host_machine() == Some(0xAA64) {
            assert!(
                platform.is_err_and(|e| e.to_string().contains("not qualified for Windows arm64"))
            );
        }
    }

    #[test]
    fn windows_x64_builds_qualify_only_on_an_identified_x64_host() {
        assert!(matches!(
            provision::windows_x64_platform(Some(0x8664)),
            Ok(turborepo_setup::lock::Platform::WindowsX64)
        ));
        let arm64 = provision::windows_x64_platform(Some(0xAA64)).unwrap_err();
        assert!(
            arm64
                .to_string()
                .contains("including x64 turbo under emulation; use WSL")
        );
        // x86, unknown, and an unanswered host query all fail closed.
        for host in [Some(0x014C), Some(0), None] {
            assert!(provision::windows_x64_platform(host).is_err(), "{host:?}");
        }
    }

    #[test]
    fn lock_precedence_and_ci_refresh() {
        assert_eq!(request(&[], false).unwrap().lock, LockMode::Write);
        assert_eq!(request(&[], true).unwrap().lock, LockMode::Frozen);
        assert_eq!(
            request(&["--frozen"], false).unwrap().lock,
            LockMode::Frozen
        );
        for ci in [true, false] {
            assert_eq!(request(&["--no-lock"], ci).unwrap().lock, LockMode::NoLock);
            assert_eq!(request(&["--no-frozen"], ci).unwrap().lock, LockMode::Write);
            assert!(
                request(&["--update-lock", "--no-frozen"], ci)
                    .unwrap()
                    .update_lock
            );
        }
        assert!(matches!(
            request(&["--update-lock"], true),
            Err(Error::FrozenUpdateLock)
        ));
        assert!(matches!(
            request(&["--plan", "--update-lock"], true),
            Err(Error::FrozenUpdateLock)
        ));
        assert!(request(&["--update-lock"], false).unwrap().update_lock);
    }

    #[test]
    fn checks_accept_ci_frozen_and_offline_without_resolution() {
        for ci in [false, true] {
            for flags in [
                vec!["--check", "--tools-only"],
                vec!["--check", "--tools-only", "--offline"],
                vec!["--check", "--tools-only", "--frozen"],
                vec!["--check", "--tools-only", "--no-frozen", "--offline"],
                vec!["--check"],
                vec!["--check", "--offline"],
                vec!["--check", "--frozen"],
                vec!["--check", "--no-frozen", "--offline"],
            ] {
                let request = request(&flags, ci).unwrap();
                assert_eq!(request.mode, Mode::Check);
                assert!(validate_request(&request).is_ok());
            }
        }
    }

    #[test]
    fn locked_plan_controls_remain_readonly_with_ci_frozen_offline_and_force() {
        for ci in [false, true] {
            for control in [None, Some("--frozen"), Some("--no-frozen")] {
                let mut flags = vec!["--plan", "--tools-only", "--offline", "--force"];
                flags.extend(control);
                let request = request(&flags, ci).unwrap();
                assert_eq!(request.mode, Mode::Plan);
                assert!(request.force && request.offline);
                assert!(!request.update_lock);
                assert!(validate_request(&request).is_ok());
            }
        }
    }

    #[test]
    fn plans_admit_refresh_proposals_but_never_with_force() {
        for ci in [false, true] {
            let mut flags = vec!["--plan", "--tools-only", "--no-frozen", "--update-lock"];
            assert!(validate_request(&request(&flags, ci).unwrap()).is_ok());
            flags.push("--force");
            assert!(matches!(
                validate_request(&request(&flags, ci).unwrap()),
                Err(Error::NotImplemented)
            ));
        }
    }

    #[test]
    fn local_tools_only_requires_explicit_no_frozen_in_ci_and_rejects_future_controls() {
        for ci in [false, true] {
            for flags in [vec!["--tools-only"], vec!["--tools-only", "--no-frozen"]] {
                let request = request(&flags, ci).unwrap();
                assert!(validate_request(&request).is_ok());
                assert_eq!(
                    request.lock,
                    if ci && flags.len() == 1 {
                        LockMode::Frozen
                    } else {
                        LockMode::Write
                    }
                );
            }
            assert!(
                validate_request(
                    &request(&["--tools-only", "--no-frozen", "--update-lock"], ci).unwrap()
                )
                .is_ok()
            );
            assert!(matches!(
                validate_request(
                    &request(
                        &["--tools-only", "--no-frozen", "--update-lock", "--offline"],
                        ci
                    )
                    .unwrap()
                ),
                Err(Error::Unsupported(_))
            ));
            for control in ["--no-lock", "--force", "--offline", "--plan"] {
                let request = request(&["--tools-only", "--no-frozen", control], ci).unwrap();
                if matches!(control, "--force" | "--no-lock" | "--plan" | "--offline") {
                    assert!(validate_request(&request).is_ok());
                } else {
                    assert!(matches!(
                        validate_request(&request),
                        Err(Error::NotImplemented)
                    ));
                }
            }
        }
    }

    #[test]
    fn removed_ignore_scripts_is_rejected() {
        for flags in [
            vec!["--ignore-scripts"],
            vec!["--tools-only", "--ignore-scripts"],
            vec!["--plan", "--ignore-scripts"],
        ] {
            let words = ["turbo", "setup"].into_iter().chain(flags);
            assert!(Args::parse_args(words.map(OsString::from).collect()).is_err());
        }
    }

    #[test]
    fn plain_setup_plans_and_checks_include_locked_dependencies() {
        for ci in [false, true] {
            for flags in [
                vec![],
                vec!["--frozen"],
                vec!["--no-frozen"],
                vec!["--force"],
                vec!["--no-frozen", "--update-lock"],
                vec!["--plan"],
                vec!["--check"],
                vec!["--check", "--offline"],
                // Native offline installs (`dependencies`).
                vec!["--offline"],
                vec!["--frozen", "--offline"],
                vec!["--force", "--offline"],
            ] {
                let request = request(&flags, ci).unwrap();
                assert!(!request.tools_only);
                assert!(validate_request(&request).is_ok(), "{flags:?}");
            }
        }
        for (flags, mode) in [
            (vec!["--plan", "--force", "--update-lock"], Mode::Plan),
            (vec!["--no-lock", "--force"], Mode::Provision),
            (vec!["--no-lock", "--offline"], Mode::Provision),
            (vec!["--no-lock", "--force", "--offline"], Mode::Provision),
        ] {
            let request = request(&flags, false).unwrap();
            assert_eq!(request.mode, mode);
            assert!(matches!(
                validate_request(&request),
                Err(Error::NotImplemented)
            ));
        }
        let no_lock =
            request(&["--force", "--offline", "--tools-only", "--no-lock"], true).unwrap();
        assert!(no_lock.force && no_lock.offline && no_lock.tools_only);
        assert!(!no_lock.update_lock);
        assert!(matches!(
            validate_request(&no_lock),
            Err(Error::NotImplemented)
        ));
        for ci in [false, true] {
            let refresh = request(&["--offline", "--no-frozen", "--update-lock"], ci).unwrap();
            assert!(matches!(
                validate_request(&refresh),
                Err(Error::Unsupported(Unsupported::OfflineUpdateLock))
            ));
        }
        // --no-lock (#14486) cannot install locked dependencies; with
        // dependencies skipped it still provisions.
        let no_lock = request(&["--no-lock"], false).unwrap();
        assert_eq!(no_lock.mode, Mode::Provision);
        assert!(matches!(
            validate_request(&no_lock),
            Err(Error::Unsupported(_))
        ));
        assert!(validate(&no_lock, true).is_ok());
    }
}
