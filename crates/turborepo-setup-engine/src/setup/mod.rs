//! Setup orchestration moved out of the CLI crate: request policy, repository
//! discovery, tool provisioning, planning, checks, dependency setup, and
//! reporting. The CLI supplies argument parsing, telemetry, and console entry.

use std::fmt;

use miette::Diagnostic;
use thiserror::Error;
use turborepo_setup::{lock::Snapshot, source_policy::ToolDownloadPolicy};

pub(crate) use crate::{authorization, trust};

pub mod adapter;
pub mod check;
pub mod cleanup;
pub mod dependencies;
pub mod effective;
pub mod installer;
pub mod lock_diagnostics;
pub mod output;
pub mod plan;
pub mod provision;
pub mod root;

/// Opaque error from the CLI's tool catalog implementation.
#[derive(Debug)]
pub struct CatalogError(Box<dyn std::error::Error + Send + Sync>);

impl CatalogError {
    pub fn new(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self(Box::new(error))
    }

    /// The concrete catalog error, for callers that classify it.
    pub fn downcast_ref<T: std::error::Error + 'static>(&self) -> Option<&T> {
        self.0.downcast_ref::<T>()
    }
}

impl fmt::Display for CatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

impl std::error::Error for CatalogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

/// Resolves tool-catalog requests before lock publication. The CLI owns the
/// configured registries and transports behind it.
pub trait CatalogResolver {
    fn resolve(
        &self,
        snapshot: Snapshot,
        request: &SetupRequest,
        policy: &ToolDownloadPolicy,
        status: &dyn Fn(Option<&str>),
    ) -> Result<(Snapshot, Vec<output::ResolvedTool>), Error>;
}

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
    Catalog(#[from] CatalogError),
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
pub enum Mode {
    Provision,
    Plan,
    Check,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LockMode {
    Write,
    Frozen,
    NoLock,
}

/// A typed, normalized request, not task execution options.
#[derive(Debug, PartialEq, Eq)]
pub struct SetupRequest {
    pub mode: Mode,
    pub lock: LockMode,
    pub force: bool,
    pub offline: bool,
    pub tools_only: bool,
    pub update_lock: bool,
}

impl SetupRequest {
    pub fn new(flags: RequestFlags, is_ci: bool) -> Result<Self, Error> {
        // Explicit conflicts are enforced by the argument parser. --no-lock
        // overrides only the inferred CI default, not explicit --frozen.
        let lock = if flags.no_lock {
            LockMode::NoLock
        } else if flags.frozen || (is_ci && !flags.no_frozen) {
            LockMode::Frozen
        } else {
            LockMode::Write
        };
        if flags.update_lock && lock == LockMode::Frozen {
            return Err(Error::FrozenUpdateLock);
        }
        Ok(Self {
            mode: if flags.plan {
                Mode::Plan
            } else if flags.check {
                Mode::Check
            } else {
                Mode::Provision
            },
            lock,
            force: flags.force,
            offline: flags.offline,
            tools_only: flags.tools_only,
            update_lock: flags.update_lock,
        })
    }
}

/// Argument values that normalize into a [`SetupRequest`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RequestFlags {
    pub plan: bool,
    pub check: bool,
    pub no_lock: bool,
    pub frozen: bool,
    pub no_frozen: bool,
    pub force: bool,
    pub offline: bool,
    pub tools_only: bool,
    pub update_lock: bool,
}

pub fn validate(request: &SetupRequest, tools_only: bool) -> Result<(), Error> {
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
