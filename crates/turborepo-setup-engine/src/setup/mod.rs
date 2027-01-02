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
        resolution: CatalogResolution,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Provision,
    Plan,
    Check,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockMode {
    Write,
    Frozen,
    NoLock,
}

/// Lock mode for validated requests that use `turbo.lock` (never `--no-lock`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockedMode {
    Write,
    Frozen,
}

/// How catalog tool resolution runs for an online write request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogResolution {
    Local,
    Refresh,
}

/// Catalog policy derived from a validated setup request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogPolicy {
    Skip,
    RefuseOffline,
    Resolve(CatalogResolution),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DependencyOffline {
    Online,
    ReportOnly,
    Enforce,
}

/// A typed, normalized request, not task execution options.
///
/// Enforces `--update-lock` compatibility with frozen mode on construction.
/// Call [`Self::validate`] with the effective `tools_only` policy before
/// entering engine effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetupRequest {
    mode: Mode,
    lock: LockMode,
    force: bool,
    offline: bool,
    tools_only: bool,
    update_lock: bool,
}

impl SetupRequest {
    pub fn new(flags: RequestFlags, is_ci: bool) -> Result<Self, Error> {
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

    pub const fn mode(&self) -> Mode {
        self.mode
    }

    pub const fn lock(&self) -> LockMode {
        self.lock
    }

    pub const fn force(&self) -> bool {
        self.force
    }

    pub const fn offline(&self) -> bool {
        self.offline
    }

    pub const fn tools_only(&self) -> bool {
        self.tools_only
    }

    pub const fn update_lock(&self) -> bool {
        self.update_lock
    }

    /// Validates this normalized request against the effective `tools_only`
    /// policy and returns an execution-ready request for engine effects.
    pub fn validate(&self, tools_only: bool) -> Result<ValidatedRequest, Error> {
        match self.mode {
            Mode::Check => {
                if self.lock == LockMode::NoLock || self.force || self.update_lock {
                    return Err(Error::NotImplemented);
                }
                Ok(ValidatedRequest::Check(CheckRequest { _private: () }))
            }
            Mode::Plan => {
                if self.lock == LockMode::NoLock || (self.force && self.update_lock) {
                    return Err(Error::NotImplemented);
                }
                let mode = if self.force {
                    PlanMode::Force
                } else {
                    match (self.lock, self.update_lock) {
                        (LockMode::Frozen, false) => PlanMode::Frozen,
                        (LockMode::Frozen, true) => return Err(Error::FrozenUpdateLock),
                        (LockMode::Write, true) => PlanMode::Refresh,
                        (LockMode::Write, false) => PlanMode::Local,
                        (LockMode::NoLock, _) => unreachable!("handled above"),
                    }
                };
                Ok(ValidatedRequest::Plan(PlanRequest {
                    mode,
                    offline: self.offline,
                }))
            }
            Mode::Provision => match self.lock {
                LockMode::NoLock => {
                    if self.force || self.update_lock || self.offline {
                        return Err(Error::NotImplemented);
                    }
                    if !tools_only {
                        return Err(Error::Unsupported(Unsupported::NoLockDependencies));
                    }
                    Ok(ValidatedRequest::Provision(ProvisionRequest::NoLock(
                        NoLockRequest { _private: () },
                    )))
                }
                LockMode::Write | LockMode::Frozen => {
                    if self.force && self.update_lock {
                        return Err(Error::NotImplemented);
                    }
                    if self.offline && self.update_lock {
                        return Err(Error::Unsupported(Unsupported::OfflineUpdateLock));
                    }
                    if self.offline {
                        let lock = match self.lock {
                            LockMode::Write => LockedMode::Write,
                            LockMode::Frozen => LockedMode::Frozen,
                            LockMode::NoLock => unreachable!("handled above"),
                        };
                        return Ok(ValidatedRequest::Provision(ProvisionRequest::Offline(
                            OfflineProvisionRequest {
                                lock,
                                force: self.force,
                            },
                        )));
                    }
                    let kind = match (self.lock, self.force, self.update_lock) {
                        (LockMode::Write, false, refresh) => OnlineProvisionKind::Write { refresh },
                        (LockMode::Write, true, false) => OnlineProvisionKind::ForceWrite,
                        (LockMode::Frozen, force, false) => OnlineProvisionKind::Frozen { force },
                        (LockMode::Frozen, _, true) => return Err(Error::FrozenUpdateLock),
                        (LockMode::Write, true, true) | (LockMode::NoLock, ..) => {
                            unreachable!("handled above")
                        }
                    };
                    Ok(ValidatedRequest::Provision(ProvisionRequest::Online(
                        OnlineProvisionRequest { kind },
                    )))
                }
            },
        }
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

/// Validated readiness-check token. Only constructible via
/// [`SetupRequest::validate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckRequest {
    _private: (),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlanMode {
    Local,
    Refresh,
    Force,
    Frozen,
}

/// Validated read-only plan request. Cannot represent `--no-lock`,
/// `--frozen --update-lock`, or `--force --update-lock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlanRequest {
    mode: PlanMode,
    offline: bool,
}

impl PlanRequest {
    pub(crate) const fn mode(self) -> PlanMode {
        self.mode
    }

    pub const fn offline(self) -> bool {
        self.offline
    }

    pub const fn catalog_policy(self) -> CatalogPolicy {
        match (self.mode, self.offline) {
            (PlanMode::Force | PlanMode::Frozen, _) => CatalogPolicy::Skip,
            (PlanMode::Local | PlanMode::Refresh, true) => CatalogPolicy::RefuseOffline,
            (PlanMode::Local, false) => CatalogPolicy::Resolve(CatalogResolution::Local),
            (PlanMode::Refresh, false) => CatalogPolicy::Resolve(CatalogResolution::Refresh),
        }
    }

    pub(crate) const fn catalog_resolution(self) -> Option<CatalogResolution> {
        match self.catalog_policy() {
            CatalogPolicy::Resolve(resolution) => Some(resolution),
            CatalogPolicy::Skip | CatalogPolicy::RefuseOffline => None,
        }
    }
}

/// Validated clone-local (`--no-lock`) provisioning token. Only produced when
/// effective dependency policy is tools-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoLockRequest {
    _private: (),
}

/// Validated offline locked provisioning request. Cannot represent `--no-lock`
/// or `--update-lock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OfflineProvisionRequest {
    lock: LockedMode,
    force: bool,
}

impl OfflineProvisionRequest {
    pub const fn lock(self) -> LockedMode {
        self.lock
    }

    pub const fn force(self) -> bool {
        self.force
    }

    pub const fn catalog_policy(self) -> CatalogPolicy {
        match (self.lock, self.force) {
            (LockedMode::Write, false) => CatalogPolicy::RefuseOffline,
            (LockedMode::Write, true) | (LockedMode::Frozen, _) => CatalogPolicy::Skip,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OnlineProvisionKind {
    Write { refresh: bool },
    ForceWrite,
    Frozen { force: bool },
}

/// Validated online locked provisioning request. Cannot represent `--no-lock`,
/// `--offline`, `--frozen --update-lock`, or `--force --update-lock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OnlineProvisionRequest {
    kind: OnlineProvisionKind,
}

impl OnlineProvisionRequest {
    pub(crate) const fn kind(self) -> OnlineProvisionKind {
        self.kind
    }

    pub const fn catalog_policy(self) -> CatalogPolicy {
        match self.kind {
            OnlineProvisionKind::Write { refresh: false } => {
                CatalogPolicy::Resolve(CatalogResolution::Local)
            }
            OnlineProvisionKind::Write { refresh: true } => {
                CatalogPolicy::Resolve(CatalogResolution::Refresh)
            }
            OnlineProvisionKind::ForceWrite | OnlineProvisionKind::Frozen { .. } => {
                CatalogPolicy::Skip
            }
        }
    }
}

/// Validated locked provisioning request accepted by [`provision::run`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockedProvisionRequest {
    Online(OnlineProvisionRequest),
    Offline(OfflineProvisionRequest),
}

impl From<OnlineProvisionRequest> for LockedProvisionRequest {
    fn from(request: OnlineProvisionRequest) -> Self {
        Self::Online(request)
    }
}

impl From<OfflineProvisionRequest> for LockedProvisionRequest {
    fn from(request: OfflineProvisionRequest) -> Self {
        Self::Offline(request)
    }
}

impl LockedProvisionRequest {
    pub const fn is_offline(self) -> bool {
        matches!(self, Self::Offline(_))
    }

    pub const fn force(self) -> bool {
        match self {
            Self::Online(online) => match online.kind() {
                OnlineProvisionKind::Write { .. } => false,
                OnlineProvisionKind::ForceWrite => true,
                OnlineProvisionKind::Frozen { force } => force,
            },
            Self::Offline(offline) => offline.force(),
        }
    }

    pub const fn is_frozen(self) -> bool {
        match self {
            Self::Online(online) => matches!(online.kind(), OnlineProvisionKind::Frozen { .. }),
            Self::Offline(offline) => matches!(offline.lock(), LockedMode::Frozen),
        }
    }

    pub(crate) const fn write_resolution(self) -> Option<CatalogResolution> {
        match self {
            Self::Online(online) => match online.kind() {
                OnlineProvisionKind::Write { refresh: false } => Some(CatalogResolution::Local),
                OnlineProvisionKind::Write { refresh: true } => Some(CatalogResolution::Refresh),
                OnlineProvisionKind::ForceWrite | OnlineProvisionKind::Frozen { .. } => None,
            },
            Self::Offline(_) => None,
        }
    }
}

/// Validated provisioning dispatch target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProvisionRequest {
    NoLock(NoLockRequest),
    Offline(OfflineProvisionRequest),
    Online(OnlineProvisionRequest),
}

impl ProvisionRequest {
    pub const fn catalog_policy(self) -> CatalogPolicy {
        match self {
            Self::NoLock(_) => CatalogPolicy::Skip,
            Self::Offline(offline) => offline.catalog_policy(),
            Self::Online(online) => online.catalog_policy(),
        }
    }
}

/// Validated setup request at the engine boundary. Only constructible via
/// [`SetupRequest::validate`], so invalid combinations cannot reach planning,
/// provisioning, catalog resolution, or dependency selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidatedRequest {
    Check(CheckRequest),
    Plan(PlanRequest),
    Provision(ProvisionRequest),
}

impl ValidatedRequest {
    pub const fn catalog_policy(self) -> CatalogPolicy {
        match self {
            Self::Check(_) => CatalogPolicy::Skip,
            Self::Plan(plan) => plan.catalog_policy(),
            Self::Provision(provision) => provision.catalog_policy(),
        }
    }

    pub(crate) const fn dependency_offline(self) -> DependencyOffline {
        match self {
            Self::Check(_) => DependencyOffline::Online,
            Self::Plan(plan) if plan.offline() => DependencyOffline::ReportOnly,
            Self::Plan(_) => DependencyOffline::Online,
            Self::Provision(ProvisionRequest::Offline(_)) => DependencyOffline::Enforce,
            Self::Provision(ProvisionRequest::NoLock(_) | ProvisionRequest::Online(_)) => {
                DependencyOffline::Online
            }
        }
    }
}

#[cfg(test)]
mod request_tests;
