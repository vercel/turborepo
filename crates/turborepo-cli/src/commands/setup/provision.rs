//! Local reconciliation followed by locked tool provisioning into the user's
//! shared tool store. Force re-verifies committed selections, restaging what
//! changed, without resolution or lock writes. Offline uses only trees already
//! in the store and never downloads.
//! No probes, dependency execution or activation. Declared additional tools
//! install through the generic artifact adapter.
use std::{fs, io, path::Path};

use turborepo_setup::{
    AdapterId, SetupSession,
    artifact_provision::{ArtifactPlan, ArtifactTransport},
    bun_provision::{BunPlan, BunTransport},
    go_provision::GoPlan,
    go_resolution::GoTransport,
    host_tools::{HostToolConfig, HostTools},
    lock::{Installation, Platform, Snapshot, additional},
    mirror::Mirrors,
    node_provision::{NodePlan, NodeTransport},
    npm_provision::NpmPlan,
    package_manager::Manager,
    pnpm_provision::{NodeBinding, PnpmPlan, PnpmTransport},
    python_provision::PythonPlan,
    python_resolution::PythonTransport,
    rust_provision::RustPlan,
    rustup_provision::{RustupPlan, RustupTransport},
    source_policy::ToolDownloadPolicy,
    uv_provision::UvPlan,
    uv_resolution::UvTransport,
    yarn_provision::YarnPlan,
};
use turborepo_tool_install::{Reuse, Selection};
use turborepo_turbo_json::SetupMirrors;

use super::{
    Error, Unsupported, cleanup,
    output::{LockReminder, Note, ToolOutcome, ToolReport, ToolRow},
};

pub(super) struct Transports {
    pub node: NodeTransport,
    pub pnpm: PnpmTransport,
    pub registry: turborepo_setup::registry_resolution::RegistryTransport,
    pub uv: UvTransport,
    pub rustup: RustupTransport,
    pub python: PythonTransport,
    /// A fixture's tool store in place of the user's.
    #[cfg(any(test, feature = "test-support"))]
    pub tool_store: Option<std::path::PathBuf>,
    #[cfg(any(test, feature = "test-support"))]
    pub catalog: Option<super::catalog::Fixture>,
    /// A mirror or fixture; otherwise built from the locked artifact origins.
    pub artifact: Option<ArtifactTransport>,
    pub go: GoTransport,
    pub bun: BunTransport,
}
impl Transports {
    /// Official sources, unless `TURBO_SETUP_*` variables or the root
    /// `setup.mirrors` policy select a mirror, in that order.
    pub(crate) fn official(
        policy: &ToolDownloadPolicy,
        mirrors: &SetupMirrors,
    ) -> Result<Self, Error> {
        Self::configured(policy, &Mirrors::configured(mirrors)?)
    }

    pub(crate) fn configured(
        policy: &ToolDownloadPolicy,
        mirrors: &Mirrors,
    ) -> Result<Self, Error> {
        let registry = || match &mirrors.registry {
            Some(mirror) => PnpmTransport::mirrored(policy, mirror),
            None => PnpmTransport::official(policy),
        };
        let node = match &mirrors.node {
            Some(mirror) => NodeTransport::mirrored(policy, mirror)?,
            None => NodeTransport::official(policy)?,
        };
        let bun = match &mirrors.bun {
            Some(mirror) => BunTransport::mirrored(policy, mirror)?,
            None => BunTransport::official(policy)?,
        };
        let uv = match &mirrors.uv {
            Some(mirror) => UvTransport::mirrored(policy, mirror)?,
            None => UvTransport::official(policy)?,
        };
        let python = match &mirrors.python {
            Some(mirror) => PythonTransport::mirrored(policy, mirror)?,
            None => PythonTransport::official(policy)?,
        };
        let go = match &mirrors.go {
            Some(mirror) => GoTransport::mirrored(policy, mirror)?,
            None => GoTransport::official(policy)?,
        };
        let rustup = match &mirrors.rust {
            Some(mirror) => RustupTransport::mirrored(policy, mirror)?,
            None => RustupTransport::official(policy)?,
        };
        Ok(Self {
            node,
            pnpm: registry()?,
            registry: registry()?,
            uv,
            rustup,
            python,
            #[cfg(any(test, feature = "test-support"))]
            tool_store: None,
            #[cfg(any(test, feature = "test-support"))]
            catalog: None,
            // Otherwise built from the locked artifact origins.
            artifact: mirrors
                .artifact
                .as_ref()
                .map(|mirror| ArtifactTransport::mirrored(policy, mirror))
                .transpose()?,
            go,
            bun,
        })
    }

    pub(super) fn catalog(&mut self) -> Option<super::catalog::Fixture> {
        #[cfg(any(test, feature = "test-support"))]
        return self.catalog.take();
        #[cfg(not(any(test, feature = "test-support")))]
        None
    }

    /// The fixture's tool store, if any.
    pub(super) fn tool_store(&self) -> Option<std::path::PathBuf> {
        #[cfg(any(test, feature = "test-support"))]
        return self.tool_store.clone();
        #[cfg(not(any(test, feature = "test-support")))]
        None
    }
}

fn supported(id: &str, tool: &turborepo_setup::lock::Tool) -> bool {
    AdapterId::parse(id).is_some_and(|id| SUPPORTED.contains(&id))
        || tool.adapter == additional::ADAPTER
}

// Lock-derived, credential-free provenance for each missing host artifact.
pub(super) fn missing_artifacts(
    lock: &turborepo_setup::lock::Lock,
    platform: Platform,
    ids: &[&str],
) -> String {
    let mut lines = Vec::new();
    for (id, tool) in lock
        .tools()
        .iter()
        .filter(|(id, _)| ids.contains(&id.as_str()))
    {
        let Installation::Managed { artifacts } = &tool.installation else {
            continue;
        };
        let parts = artifacts
            .get(&platform)
            .or_else(|| artifacts.get(&Platform::Any));
        for (part, artifact) in parts.into_iter().flatten() {
            let Some(digest) = artifact.digest() else {
                continue;
            };
            lines.push(format!(
                "  {id} {} [{part}]: {} ({} {})",
                tool.version,
                artifact.url,
                digest.algorithm(),
                digest.hex()
            ));
        }
    }
    lines.join("\n")
}

pub(super) fn platform() -> Result<Platform, Error> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "x86_64") => Ok(Platform::MacosX64),
        ("macos", "aarch64") => Ok(Platform::MacosArm64),
        ("linux", "x86_64") => glibc_host(Platform::LinuxX64Gnu),
        ("linux", "aarch64") => glibc_host(Platform::LinuxArm64Gnu),
        ("windows", "x86_64") => windows_x64_platform(windows_host_machine()),
        ("windows", "aarch64") => Err(Error::Unsupported(Unsupported::WindowsArm64)),
        _ => Err(Error::Unsupported(Unsupported::PromotionHost)),
    }
}

/// Released Linux `turbo` binaries are musl-static, so GNU artifacts follow
/// the host's C library rather than this binary's target.
fn glibc_host(platform: Platform) -> Result<Platform, Error> {
    use turborepo_platform::Libc;
    match turborepo_platform::host_libc() {
        Ok(Some(Libc::Glibc { .. })) => Ok(platform),
        Ok(Some(Libc::Musl { .. })) => Err(Error::MuslHost),
        Ok(None) => Err(Error::Unsupported(Unsupported::PromotionHostNoLibc)),
        Err(error) => Err(Error::UnclassifiedLibc(error)),
    }
}

/// Releases ship the x64 binary as the Windows arm64 copy, so an x64 build
/// must still check the host. Native arm64 is unqualified and never borrows
/// x64 artifacts; an unidentified host fails closed.
pub(super) fn windows_x64_platform(host_machine: Option<u16>) -> Result<Platform, Error> {
    const AMD64: u16 = 0x8664;
    const ARM64: u16 = 0xAA64;
    match host_machine {
        Some(AMD64) => Ok(Platform::WindowsX64),
        Some(ARM64) => Err(Error::Unsupported(Unsupported::WindowsArm64)),
        _ => Err(Error::Unsupported(Unsupported::WindowsHostUnconfirmed)),
    }
}

/// The host's native machine (`IMAGE_FILE_MACHINE_*`), not this process's.
#[cfg(windows)]
pub(super) fn windows_host_machine() -> Option<u16> {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};
    let (mut process, mut native) = (0, 0);
    // SAFETY: the current-process pseudo-handle is always valid, and both
    // out-pointers are live locals.
    let ok = unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) } != 0;
    ok.then_some(native)
}

#[cfg(not(windows))]
pub(super) fn windows_host_machine() -> Option<u16> {
    None
}

pub(super) fn revalidate(discovery: &super::root::Discovery) -> Result<(), Error> {
    if !discovery.revalidate()? {
        return Err(Error::Unsupported(
            Unsupported::DiscoveryChangedDuringProvisioning,
        ));
    }
    Ok(())
}

pub(super) fn storage(root: &Path) -> Result<(), Error> {
    for path in [root.join(".turbo"), root.join(".turbo/setup-lock")] {
        match fs::symlink_metadata(path) {
            Ok(m) if !m.is_dir() || m.file_type().is_symlink() => {
                return Err(Error::Unsupported(Unsupported::UnsafeStoragePath));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(crate::commands::setup::Error::Io(turbopath::IoError::new(
                    "storage", e,
                )));
            }
        }
    }
    Ok(())
}

/// Read-only current-host selection, shared by frozen execution and checked
/// publication. No storage, transports, probes or writes are initialized here.
pub(super) struct Plans {
    pub node: Option<NodePlan>,
    pub pnpm: Option<PnpmPlan>,
    pub npm: Option<NpmPlan>,
    pub uv: Option<UvPlan>,
    pub python: Option<PythonPlan>,
    pub rustup: Option<RustupPlan>,
    pub yarn: Option<YarnPlan>,
    pub bun: Option<BunPlan>,
    pub rust: Option<RustPlan>,
    pub artifacts: Vec<ArtifactPlan>,
    pub go: Option<GoPlan>,
    pub host_inventory: Vec<turborepo_tool_install::Tool>,
}

impl Plans {
    /// Every tool these plans install or expose, the complete desired
    /// selection.
    pub(super) fn tools(&self) -> Vec<turborepo_tool_install::Tool> {
        let mut tools: Vec<_> = [
            self.node.as_ref().map(NodePlan::inventory_tool),
            self.pnpm.as_ref().map(PnpmPlan::inventory_tool),
            self.npm.as_ref().map(NpmPlan::inventory_tool),
            self.uv.as_ref().map(UvPlan::inventory_tool),
            self.rustup.as_ref().map(RustupPlan::inventory_tool),
            self.python.as_ref().map(PythonPlan::inventory_tool),
            self.rust.as_ref().map(RustPlan::inventory_tool),
            self.go.as_ref().map(GoPlan::inventory_tool),
            self.yarn.as_ref().map(YarnPlan::inventory_tool),
            self.bun.as_ref().map(BunPlan::inventory_tool),
        ]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
        tools.extend(self.host_inventory.iter().cloned());
        tools.extend(
            self.artifacts
                .iter()
                .map(|plan| plan.inventory_tool().clone()),
        );
        tools
    }
}

const SUPPORTED: [AdapterId; 10] = [
    AdapterId::Node,
    AdapterId::Npm,
    AdapterId::Pnpm,
    AdapterId::Uv,
    AdapterId::Python,
    AdapterId::Rust,
    AdapterId::Rustup,
    AdapterId::Go,
    AdapterId::Yarn,
    AdapterId::Bun,
];
pub(super) fn plans(
    snapshot: &Snapshot,
    lock: &turborepo_setup::lock::Lock,
) -> Result<Plans, Error> {
    plans_with_host(snapshot, lock, &HostTools::empty())
}

pub(super) fn plans_with_host(
    snapshot: &Snapshot,
    lock: &turborepo_setup::lock::Lock,
    host_tools: &HostTools,
) -> Result<Plans, Error> {
    let platform = platform()?;
    super::lock_diagnostics::matching(snapshot, lock)?;
    let drift = snapshot.additional_drift(lock);
    if !drift.is_empty() {
        return Err(Error::AdditionalToolDrift(drift));
    }
    if lock.tools().iter().any(|(id, tool)| !supported(id, tool)) {
        return Err(Error::Unsupported(Unsupported::ManagedToolsCohort));
    }
    if !host_tools.is_empty() {
        host_tools.validate_for_lock(snapshot, lock)?;
    }
    let mut host_inventory = Vec::new();
    let host_node = host_tools.get(AdapterId::Node.as_str());
    let node = if let Some(locked_node) = lock.tools().get(AdapterId::Node.as_str()) {
        if let Some(host) = host_node {
            let version = semver::Version::parse(&locked_node.version)
                .map_err(|_| Error::Unsupported(Unsupported::InvalidLockedNodeVersion))?;
            if !snapshot
                .node_requirements()?
                .matches_locked_version(&version)
            {
                return Err(Error::Unsupported(
                    Unsupported::LockedNodeDeclarationMismatch,
                ));
            }
            host_inventory.push(host.inventory_tool(AdapterId::Node.as_str(), platform)?);
            None
        } else {
            let node = NodePlan::from_lock(lock, platform)?;
            let version = semver::Version::parse(&node.inventory_tool().version)
                .map_err(|_| Error::Unsupported(Unsupported::InvalidLockedNodeVersion))?;
            if !snapshot
                .node_requirements()?
                .matches_locked_version(&version)
            {
                return Err(Error::Unsupported(
                    Unsupported::LockedNodeDeclarationMismatch,
                ));
            }
            Some(node)
        }
    } else {
        None
    };
    let node_binding = match (&node, host_node) {
        (Some(node), _) => Some(NodeBinding::Managed(node)),
        (None, Some(host)) => Some(NodeBinding::Host(host)),
        (None, None) => None,
    };
    let (mut pnpm, mut npm, mut yarn, mut bun) = (None, None, None, None);
    if let Some(manager) = snapshot.package_manager()? {
        let node = || {
            node_binding.ok_or(Error::Unsupported(
                Unsupported::NativeNodeDeclarationRequired,
            ))
        };
        match manager.manager {
            Manager::Pnpm => {
                pnpm = Some(PnpmPlan::from_declaration_with_node(
                    lock,
                    platform,
                    node()?,
                    &manager,
                )?);
            }
            Manager::Npm => {
                npm = NpmPlan::from_declaration_with_node(lock, platform, node()?, &manager)?;
            }
            Manager::Yarn => {
                yarn = Some(YarnPlan::from_declaration_with_node(
                    lock,
                    platform,
                    node()?,
                    &manager,
                )?);
            }
            Manager::Bun => {
                bun = Some(BunPlan::from_declaration(lock, platform, &manager)?);
            }
            _ => return Err(Error::Unsupported(Unsupported::PackageManagerProvisioning)),
        }
    }
    let host_python = host_tools.get(AdapterId::Python.as_str());
    let uv = match snapshot.uv_requirement()? {
        Some(requirement) => {
            let plan = UvPlan::from_lock_with_host(lock, platform, host_python)?;
            let version = semver::Version::parse(&plan.inventory_tool().version)
                .map_err(|_| Error::Unsupported(Unsupported::InvalidLockedUvVersion))?;
            if !requirement.matches(&version) {
                return Err(Error::Unsupported(Unsupported::LockedUvDeclarationMismatch));
            }
            Some(plan)
        }
        None => None,
    };
    let host_rust = host_tools.get(AdapterId::Rust.as_str());
    let rustup = if host_rust.is_none() {
        lock.tools()
            .contains_key(AdapterId::Rustup.as_str())
            .then(|| RustupPlan::from_lock(lock, platform))
            .transpose()?
    } else {
        None
    };
    let python = match snapshot.python_requirement()? {
        Some(requirement) => {
            if let Some(host) = host_python {
                let locked = lock
                    .tools()
                    .get(AdapterId::Python.as_str())
                    .ok_or(Error::Unsupported(Unsupported::InvalidLockedPythonVersion))?;
                let version = semver::Version::parse(&locked.version)
                    .map_err(|_| Error::Unsupported(Unsupported::InvalidLockedPythonVersion))?;
                if !requirement.matches(&version) {
                    return Err(Error::Unsupported(
                        Unsupported::LockedPythonDeclarationMismatch,
                    ));
                }
                host_inventory.push(host.inventory_tool(AdapterId::Python.as_str(), platform)?);
                None
            } else {
                let plan = PythonPlan::from_lock(lock, platform)?;
                let version = semver::Version::parse(&plan.inventory_tool().version)
                    .map_err(|_| Error::Unsupported(Unsupported::InvalidLockedPythonVersion))?;
                if !requirement.matches(&version) {
                    return Err(Error::Unsupported(
                        Unsupported::LockedPythonDeclarationMismatch,
                    ));
                }
                Some(plan)
            }
        }
        None => None,
    };
    let rust = match (
        lock.tools().get(AdapterId::Rust.as_str()),
        &rustup,
        host_rust,
    ) {
        (None, _, _) => None,
        (Some(tool), _, Some(host)) => {
            if !lock.tools().contains_key(AdapterId::Rustup.as_str()) {
                return Err(Error::Unsupported(Unsupported::RustRequiresRustup));
            }
            let toolchain = snapshot.rust_toolchain()?.ok_or(Error::Unsupported(
                Unsupported::RustToolchainDeclarationRequired,
            ))?;
            if !turborepo_setup::rust_provision::satisfies(&toolchain, tool) {
                return Err(Error::Unsupported(Unsupported::LockedRustToolchainMismatch));
            }
            host_inventory.push(host.inventory_tool(AdapterId::Rust.as_str(), platform)?);
            None
        }
        (Some(_), None, None) => {
            return Err(Error::Unsupported(Unsupported::RustRequiresRustup));
        }
        (Some(tool), Some(_), None) => {
            let toolchain = snapshot.rust_toolchain()?.ok_or(Error::Unsupported(
                Unsupported::RustToolchainDeclarationRequired,
            ))?;
            if !turborepo_setup::rust_provision::satisfies(&toolchain, tool) {
                return Err(Error::Unsupported(Unsupported::LockedRustToolchainMismatch));
            }
            Some(RustPlan::from_lock(lock, platform)?)
        }
    };
    let artifacts = ArtifactPlan::from_lock(lock, platform)?;
    let go = match (
        snapshot.go_requirements()?,
        lock.tools().get(AdapterId::Go.as_str()),
    ) {
        (Some(requirements), Some(tool)) => {
            let version = turborepo_setup::go_discovery::GoVersion::parse(&tool.version);
            if !version.is_some_and(|v| requirements.matches_locked(v)) {
                return Err(Error::Unsupported(Unsupported::LockedGoDeclarationMismatch));
            }
            if let Some(host) = host_tools.get(AdapterId::Go.as_str()) {
                host_inventory.push(host.inventory_tool(AdapterId::Go.as_str(), platform)?);
                None
            } else {
                Some(GoPlan::from_lock(lock, platform)?)
            }
        }
        (None, None) => None,
        _ => return Err(Error::Unsupported(Unsupported::GoSelectionUndeclared)),
    };
    if node.is_none()
        && uv.is_none()
        && python.is_none()
        && rustup.is_none()
        && rust.is_none()
        && artifacts.is_empty()
        && go.is_none()
        && bun.is_none()
        && yarn.is_none()
        && host_inventory.is_empty()
    {
        return Err(Error::Unsupported(Unsupported::LockSelectsNoManagedTools));
    }
    Ok(Plans {
        node,
        pnpm,
        npm,
        uv,
        rustup,
        python,
        rust,
        artifacts,
        go,
        yarn,
        bun,
        host_inventory,
    })
}

/// One difference between the previous and the published `turbo.lock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LockChange {
    Locked {
        id: String,
        version: String,
    },
    Changed {
        id: String,
        from: String,
        to: String,
    },
    Reselected {
        id: String,
        version: String,
    },
    Removed {
        id: String,
        version: String,
    },
}

pub(super) fn lock_changes(
    previous: Option<&turborepo_setup::lock::Lock>,
    current: &turborepo_setup::lock::Lock,
) -> Vec<LockChange> {
    let mut changes = Vec::new();
    for (id, tool) in current.tools() {
        let old = previous.and_then(|lock| lock.tools().get(id));
        if old == Some(tool) {
            continue;
        }
        let (id, version) = (id.clone(), tool.version.clone());
        changes.push(match old {
            Some(old) if old.version != tool.version => LockChange::Changed {
                id,
                from: old.version.clone(),
                to: version,
            },
            Some(_) => LockChange::Reselected { id, version },
            None => LockChange::Locked { id, version },
        });
    }
    for (id, tool) in previous.into_iter().flat_map(|lock| lock.tools()) {
        if !current.tools().contains_key(id) {
            changes.push(LockChange::Removed {
                id: id.clone(),
                version: tool.version.clone(),
            });
        }
    }
    changes
}

/// The lock diff as `--plan` and refresh report it.
pub(super) fn lock_report(
    previous: Option<&turborepo_setup::lock::Lock>,
    current: &turborepo_setup::lock::Lock,
) -> String {
    let mut lines = vec![format!(
        "turbo.lock {}. Commit turbo.lock to share the exact managed tool selections.",
        if previous.is_some() {
            "updated"
        } else {
            "created"
        }
    )];
    lines.extend(
        lock_changes(previous, current)
            .into_iter()
            .map(|change| match change {
                LockChange::Changed { id, from, to } => format!("{id}: {from} -> {to}"),
                LockChange::Reselected { id, version } => {
                    format!("{id}: {version} (selection changed)")
                }
                LockChange::Locked { id, version } => format!("{id}: locked {version}"),
                LockChange::Removed { id, version } => {
                    format!("{id}: {version} -> removed from lock")
                }
            }),
    );
    lines.join("\n")
}

/// Declarations lock resolution can start from. Setup and `--plan` share this
/// gate and [`resolve`], so a plan proposes exactly what setup would publish;
/// ecosystems that join resolution extend these, never one caller.
pub(super) fn resolvable(snapshot: &Snapshot) -> Result<(), Error> {
    let declared = snapshot.declarations();
    let js_manager = declared.contains_key(AdapterId::Npm.as_str())
        || declared.contains_key(AdapterId::Pnpm.as_str())
        || declared.contains_key(AdapterId::Yarn.as_str());
    if !declared.contains_key(AdapterId::Node.as_str())
        && (js_manager
            || (!declared.contains_key(AdapterId::Uv.as_str())
                && !declared.contains_key(AdapterId::Rustup.as_str())
                && !declared.contains_key(AdapterId::Go.as_str())
                && !declared.contains_key(AdapterId::Bun.as_str())))
    {
        return Err(Error::Unsupported(
            if snapshot.ecosystems().python && !js_manager {
                Unsupported::NativeNodeOrUvDeclarationRequired
            } else {
                Unsupported::NativeNodeDeclarationRequired
            },
        ));
    }
    Ok(())
}

/// The one candidate resolver behind setup's lock publication and `--plan`'s
/// proposal. Callers run their own checks before calling it, and say whether
/// this run installs what it resolves.
pub(super) fn resolve(
    setup: &SetupSession,
    request: turborepo_setup::lock::reconcile::Resolution<'_>,
    sources: &Transports,
    store: &turborepo_tool_install::UserStore,
    uv_execution: turborepo_setup::native_resolution::UvExecution,
) -> Result<turborepo_setup::lock::Lock, turborepo_setup::lock::reconcile::Error> {
    setup
        .block_on(
            turborepo_setup::native_resolution::resolve_with_rust_and_bun(
                request,
                turborepo_setup::native_resolution::Transports {
                    node: &sources.node,
                    registry: &sources.registry,
                    uv: &sources.uv,
                    python: &sources.python,
                    go: &sources.go,
                    platform: platform().map_err(|e| {
                        turborepo_setup::lock::reconcile::Error::Resolution(e.to_string())
                    })?,
                    store: Some(store),
                    uv_execution,
                },
                &sources.rustup,
                &sources.bun,
            ),
        )
        .map_err(|source| {
            turborepo_setup::lock::reconcile::Error::Resolution(format!("setup runtime: {source}"))
        })?
        .map_err(|e| turborepo_setup::lock::reconcile::Error::Resolution(e.to_string()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LockAction {
    Create,
    Update,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    discovery: &super::root::Discovery,
    snapshot: Snapshot,
    request: &super::SetupRequest,
    host_config: &HostToolConfig,
    transports: Option<Transports>,
    preflight: impl Fn() -> Result<ToolDownloadPolicy, Error>,
    lock_status: &dyn Fn(Option<&str>),
    setup: &SetupSession,
) -> Result<ToolReport, Error> {
    let (force, offline) = (request.force, request.offline);
    let mut lock_written = None;
    // The turbo.lock this run replaced: what changed, when setup has no record
    // of this clone.
    let mut replaced: Option<std::collections::BTreeMap<String, String>> = None;
    let resolution_mode = if request.update_lock {
        turborepo_setup::lock::reconcile::Mode::Refresh
    } else {
        turborepo_setup::lock::reconcile::Mode::Local
    };
    // Force and offline never enter resolution or lock publication.
    let write = request.lock == super::LockMode::Write && !force && !offline;
    let root = discovery.snapshot_root()?.as_std_path();
    let host = platform()?;
    if offline {
        let lock = snapshot
            .previous_lock()
            .ok_or(Error::Unsupported(Unsupported::OfflineLockMissingToolsOnly))?;
        if !lock.matches_native(snapshot.declarations())? || !snapshot.matches_additional(lock) {
            return Err(Error::Unsupported(Unsupported::OfflineDeclarationsChanged));
        }
    } else if request.lock == super::LockMode::Frozen {
        super::lock_diagnostics::frozen(&snapshot)?;
    }
    if write {
        resolvable(&snapshot)?;
    }
    // Ordinary setup validates matching pins before its no-op writer. Explicit
    // refresh may repair invalid native selections within this supported cohort;
    // the candidate callback still gates EVERY new selection before any writer.
    let lock_action = if !write {
        None
    } else if let Some(lock) = snapshot.previous_lock() {
        if resolution_mode == turborepo_setup::lock::reconcile::Mode::Refresh
            && lock.tools().iter().any(|(id, tool)| !supported(id, tool))
        {
            return Err(Error::Unsupported(Unsupported::ManagedToolsCohort));
        }
        let matching = resolution_mode == turborepo_setup::lock::reconcile::Mode::Local
            && lock.matches_native(snapshot.declarations())?
            && snapshot.matches_additional(lock);
        if matching {
            plans(&snapshot, lock)?;
        }
        // A matching lock makes the writer a no-op, so it gets no message.
        (!matching).then_some(LockAction::Update)
    } else {
        Some(LockAction::Create)
    };
    // User state is checked before the first writer or download, but after the
    // read-only lock/plan diagnostics above and below, which never need it.
    let tool_store = transports.as_ref().and_then(Transports::tool_store);
    let open_trust = || -> Result<super::trust::TrustStore, Error> {
        // Preserve actionable read-only source/Git diagnostics before checking
        // user state; none of these checks creates a writer or downloads tools.
        preflight()?;
        revalidate(discovery)?;
        storage(root)?;
        let store = super::trust::user_store(tool_store.as_deref(), root)?;
        let trust = super::trust::TrustStore::new(&store, root).map_err(|source| {
            crate::commands::setup::Error::Io(turbopath::IoError::new("run", source))
        })?;
        trust.preflight().map_err(|source| {
            crate::commands::setup::Error::Io(turbopath::IoError::new("run", source))
        })?;
        Ok(trust)
    };
    let mut trust = None;
    let mut transports = transports;
    let mut resolved = Vec::new();
    let snapshot = if write {
        use turborepo_setup::lock::{WriteOutcome, reconcile};
        let trust = trust.insert(open_trust()?);
        let check = || {
            trust.preflight().map_err(|source| {
                crate::commands::setup::Error::Io(turbopath::IoError::new("run", source))
            })?;
            preflight()?;
            revalidate(discovery)?;
            storage(root)?;
            Ok::<_, Error>(())
        };
        check()?;
        snapshot.ensure_current()?;
        let policy = preflight()?;
        let fixture = transports.as_mut().and_then(Transports::catalog);
        let (snapshot, tools) =
            super::catalog::resolve(snapshot, request, fixture, &policy, lock_status, setup)?;
        resolved = tools;
        let sources = transports
            .take()
            .map(Ok)
            .unwrap_or_else(|| Transports::official(&policy, discovery.policy().mirrors()))?;
        if let Some(action) = lock_action {
            let tools = snapshot.declarations().keys().map(String::as_str);
            lock_status(Some(&super::output::lock_message(action, tools)));
        }
        let outcome = reconcile::reconcile_checked(
            &snapshot,
            resolution_mode,
            false,
            |request| {
                check().map_err(|e| reconcile::Error::Resolution(e.to_string()))?;
                resolve(
                    setup,
                    request,
                    &sources,
                    trust.store(),
                    turborepo_setup::native_resolution::UvExecution::Downloaded,
                )
            },
            |candidate| {
                plans(&snapshot, candidate)
                    .map(drop)
                    .map_err(io::Error::other)
            },
            || check().map_err(io::Error::other),
        )?;
        lock_status(None);
        // Preserve the original root/sources; accepting a freshly captured lock
        // here would hide a competing candidate or concurrent declaration edit.
        check()?;
        let published = snapshot.after_publication(&outcome.lock)?;
        if outcome.publication == Some(WriteOutcome::Written) {
            lock_written = Some(match snapshot.previous_lock() {
                None => LockReminder::Created,
                Some(_) => LockReminder::Updated,
            });
        }
        replaced = snapshot.previous_lock().map(|lock| {
            lock.tools()
                .iter()
                .map(|(id, tool)| (id.clone(), tool.version.clone()))
                .collect()
        });
        transports = Some(sources);
        published
    } else {
        // Frozen mode names stale declarations instead of a generic mismatch.
        if request.lock == super::LockMode::Frozen
            && let Some(lock) = snapshot.previous_lock()
        {
            let drift = snapshot.additional_drift(lock);
            if !drift.is_empty() {
                return Err(Error::AdditionalToolDrift(drift));
            }
            use turborepo_setup::lock::reconcile;
            reconcile::reconcile(&snapshot, reconcile::Mode::Frozen, false, |_| {
                Err(reconcile::Error::Resolution(
                    "frozen setup never resolves".into(),
                ))
            })?;
        }
        snapshot
    };
    let lock = snapshot
        .previous_lock()
        .ok_or(Error::Unsupported(if force {
            Unsupported::LockedProvisioningLockRequired
        } else {
            Unsupported::FrozenLockRequired
        }))?;
    // Only skip provisioning for tools the host can supply.
    let mut exclude_dirs = vec![root.join(".turbo/bin")];
    if let Some(store) = &tool_store {
        exclude_dirs.push(store.clone());
    } else if let Ok(default_store) = turborepo_tool_install::UserStore::default_root() {
        exclude_dirs.push(default_store);
    }
    let host_tools = turborepo_setup::host_tools::probe_active_for_lock(
        &snapshot,
        lock,
        host_config,
        &exclude_dirs,
    )?;
    let plans = plans_with_host(&snapshot, lock, &host_tools)?;
    let desired = plans.tools();
    let Plans {
        node,
        pnpm,
        npm,
        uv,
        rustup,
        python,
        rust,
        artifacts,
        go,
        yarn,
        bun,
        host_inventory: _,
    } = plans;
    let trust = match trust {
        Some(trust) => trust,
        None => open_trust()?,
    };
    // Read before `ensure` publishes this run's record over it.
    let previous = trust.recorded_versions().or(replaced).unwrap_or_default();
    // Activation rejects the same shadowing, so never install a cohort that
    // `turbo run` would refuse.
    let declared: Vec<_> = artifacts.iter().map(ArtifactPlan::inventory_tool).collect();
    turborepo_setup::artifact_provision::check_exports(
        desired.iter().filter(|tool| !declared.contains(tool)),
        declared.iter().copied(),
    )?;
    let policy = preflight()?;
    let mut transports = transports
        .map(Ok)
        .unwrap_or_else(|| Transports::official(&policy, discovery.policy().mirrors()))?;
    let artifact_transport = match transports.artifact.take() {
        Some(transport) => Some(transport),
        None if artifacts.is_empty() => None,
        None => Some(ArtifactTransport::new(&policy, &artifacts)?),
    };
    revalidate(discovery)?;
    storage(root)?;
    snapshot.ensure_current()?;
    let selection = Selection::new(desired.clone())?;
    let guard = snapshot.guard()?;
    // Offline, installed trees are the only source, so each is re-hashed.
    let reuse = if force || offline {
        Reuse::Verified
    } else {
        Reuse::Sealed
    };
    let session = trust.store().begin_setup(root, reuse)?;
    // Locks may have waited behind another transaction: recheck before traffic.
    preflight()?;
    revalidate(discovery)?;
    snapshot.check_guard(&guard)?;
    if offline {
        let mut missing = Vec::new();
        for tool in &desired {
            if !tool.is_host() && session.tree(tool)?.is_none() {
                missing.push(tool.id.as_str());
            }
        }
        if !missing.is_empty() {
            return Err(Error::OfflineMissing(missing_artifacts(
                lock, host, &missing,
            )));
        }
    }
    // The store decides reuse: a sealed tree is reused, re-hashed first under
    // --force or --offline, and anything else is prepared from verified
    // artifacts.
    let preparation = turborepo_setup::Preparation::IfNeeded;
    let (
        prepared_node,
        prepared_pnpm,
        prepared_npm,
        prepared_uv,
        prepared_python,
        prepared_rustup,
        prepared_artifacts,
        prepared_go,
        prepared_yarn,
        prepared_bun,
    ) = setup
        .block_on(async {
            tokio::try_join!(
                async {
                    match &node {
                        Some(plan) => Ok::<_, Error>(
                            plan.prepare(&session, &desired, &transports.node, preparation)
                                .await?,
                        ),
                        None => Ok(None),
                    }
                },
                async {
                    match &pnpm {
                        Some(plan) => Ok::<_, Error>(
                            plan.prepare(&session, &desired, &transports.pnpm, preparation)
                                .await?,
                        ),
                        None => Ok(None),
                    }
                },
                async {
                    match &npm {
                        Some(plan) => Ok::<_, Error>(
                            plan.prepare(&session, &desired, &transports.pnpm, preparation)
                                .await?,
                        ),
                        None => Ok(None),
                    }
                },
                async {
                    match &uv {
                        Some(plan) => Ok::<_, Error>(
                            plan.prepare(&session, &desired, &transports.uv, preparation)
                                .await?,
                        ),
                        None => Ok(None),
                    }
                },
                async {
                    match &python {
                        Some(plan) => Ok::<_, Error>(
                            plan.prepare(&session, &desired, &transports.python, preparation)
                                .await?,
                        ),
                        None => Ok(None),
                    }
                },
                async {
                    match &rustup {
                        Some(plan) => Ok::<_, Error>(
                            plan.prepare(&session, &desired, &transports.rustup, preparation)
                                .await?,
                        ),
                        None => Ok(None),
                    }
                },
                async {
                    match &artifact_transport {
                        Some(transport) => {
                            let (session, desired) = (&session, &desired);
                            futures::future::try_join_all(artifacts.iter().map(|plan| async move {
                                Ok::<_, Error>(
                                    plan.prepare(session, desired, transport, preparation)
                                        .await?,
                                )
                            }))
                            .await
                        }
                        None => Ok(Vec::new()),
                    }
                },
                async {
                    match &go {
                        Some(plan) => Ok::<_, Error>(
                            plan.prepare(&session, &desired, &transports.go, preparation)
                                .await?,
                        ),
                        None => Ok(None),
                    }
                },
                async {
                    match &yarn {
                        Some(plan) => Ok::<_, Error>(
                            plan.prepare(&session, &desired, &transports.pnpm, preparation)
                                .await?,
                        ),
                        None => Ok(None),
                    }
                },
                async {
                    match &bun {
                        Some(plan) => Ok::<_, Error>(
                            plan.prepare(&session, &desired, &transports.bun, preparation)
                                .await?,
                        ),
                        None => Ok(None),
                    }
                },
            )
        })
        .map_err(|source| {
            crate::commands::setup::Error::Io(turbopath::IoError::new("run", source))
        })??;
    preflight()?;
    revalidate(discovery)?;
    snapshot.check_guard(&guard)?;
    trust.preflight().map_err(|source| {
        crate::commands::setup::Error::Io(turbopath::IoError::new("run", source))
    })?;
    let prepared_rust = match (&rust, &rustup) {
        (Some(plan), Some(rustup)) => {
            let scratch = session.scratch("rustup-")?;
            let rustup = rustup.executable(&session, prepared_rustup.as_ref(), scratch.path())?;
            setup
                .block_on(plan.prepare(
                    &session,
                    &desired,
                    &rustup,
                    &transports.rustup,
                    preparation,
                ))
                .map_err(|source| {
                    crate::commands::setup::Error::Io(turbopath::IoError::new("run", source))
                })??
        }
        _ => None,
    };
    let additional = |tool: &turborepo_tool_install::Tool| {
        let index = artifacts.iter().position(|p| p.inventory_tool() == tool)?;
        Some((&artifacts[index], prepared_artifacts[index].as_ref()))
    };
    let missing = || turborepo_tool_install::Error::InvalidInventory;
    let stage = |tool: &turborepo_tool_install::Tool, destination: &Path| {
        if let Some((_, prepared)) = additional(tool) {
            return prepared.ok_or_else(missing)?.stage(tool, destination);
        }
        match AdapterId::parse(tool.id.as_str()) {
            Some(AdapterId::Node) => prepared_node
                .as_ref()
                .ok_or_else(missing)?
                .stage(tool, destination),
            Some(AdapterId::Pnpm) => prepared_pnpm
                .as_ref()
                .ok_or_else(missing)?
                .stage(tool, destination),
            Some(AdapterId::Npm) => prepared_npm
                .as_ref()
                .ok_or_else(missing)?
                .stage(tool, destination),
            Some(AdapterId::Uv) => prepared_uv
                .as_ref()
                .ok_or_else(missing)?
                .stage(tool, destination),
            Some(AdapterId::Python) => prepared_python
                .as_ref()
                .ok_or_else(missing)?
                .stage(tool, destination),
            Some(AdapterId::Rustup) => prepared_rustup
                .as_ref()
                .ok_or_else(missing)?
                .stage(tool, destination),
            Some(AdapterId::Rust) => prepared_rust
                .as_ref()
                .ok_or_else(missing)?
                .stage(tool, destination),
            Some(AdapterId::Yarn) => prepared_yarn
                .as_ref()
                .ok_or_else(missing)?
                .stage(tool, destination),
            Some(AdapterId::Bun) => prepared_bun
                .as_ref()
                .ok_or_else(missing)?
                .stage(tool, destination),
            Some(AdapterId::Go) => prepared_go
                .as_ref()
                .ok_or_else(missing)?
                .stage(tool, destination),
            _ => Err(missing()),
        }
    };
    let ensured = session.ensure(&selection, stage, |env| {
        // The record binds this repository to the environment only once the
        // lock, sources and policy it was planned from are still current.
        trust
            .preflight()
            .map_err(|source| turborepo_tool_install::Error::Io {
                operation: "run",
                source,
            })?;
        storage(root).map_err(io::Error::other).map_err(|source| {
            turborepo_tool_install::Error::Io {
                operation: "run",
                source,
            }
        })?;
        preflight().map_err(io::Error::other).map_err(|source| {
            turborepo_tool_install::Error::Io {
                operation: "run",
                source,
            }
        })?;
        revalidate(discovery)
            .map_err(io::Error::other)
            .map_err(|source| turborepo_tool_install::Error::Io {
                operation: "run",
                source,
            })?;
        snapshot
            .check_guard(&guard)
            .map_err(io::Error::other)
            .map_err(|source| turborepo_tool_install::Error::Io {
                operation: "run",
                source,
            })?;
        trust
            .publish_with_host(env, None, &host_tools)
            .map_err(|source| turborepo_tool_install::Error::Io {
                operation: "run",
                source,
            })
    })?;
    cleanup::after_growth(
        trust.store(),
        &ensured.installed,
        offline,
        std::time::SystemTime::now(),
    );
    let mut report = ToolReport {
        downloaded_bytes: [
            prepared_node.as_ref().map(|p| p.downloaded_bytes()),
            prepared_pnpm.as_ref().map(|p| p.downloaded_bytes()),
            prepared_npm.as_ref().map(|p| p.downloaded_bytes()),
            prepared_yarn.as_ref().map(|p| p.downloaded_bytes()),
            prepared_bun.as_ref().map(|p| p.downloaded_bytes()),
            prepared_uv.as_ref().map(|p| p.downloaded_bytes()),
            prepared_python.as_ref().map(|p| p.downloaded_bytes()),
            prepared_rustup.as_ref().map(|p| p.downloaded_bytes()),
            prepared_rust.as_ref().map(|p| p.downloaded_bytes()),
            prepared_go.as_ref().map(|p| p.downloaded_bytes()),
        ]
        .into_iter()
        .flatten()
        .chain(
            prepared_artifacts
                .iter()
                .flatten()
                .map(|p| p.downloaded_bytes()),
        )
        .sum(),
        ..ToolReport::default()
    };
    for tool in &desired {
        let outcome = if tool.is_host() {
            ToolOutcome::Host
        } else {
            let reused = !ensured.installed.contains(&tool.id);
            match (reused, force) {
                (true, true) => ToolOutcome::Verified,
                (true, false) => ToolOutcome::Reused,
                (false, _) => ToolOutcome::Installed,
            }
        };
        report.rows.push(ToolRow {
            id: tool.id.clone(),
            version: tool.version.clone(),
            outcome,
        });
    }
    if let Some(npm) = lock.tools().get(AdapterId::Npm.as_str())
        && matches!(
            npm.installation,
            turborepo_setup::lock::Installation::Bundled { .. }
        )
    {
        report.rows.push(ToolRow {
            id: AdapterId::Npm.as_str().into(),
            version: npm.version.clone(),
            outcome: ToolOutcome::BundledWithNode,
        });
    }
    if offline {
        report.notes.push(Note::Offline);
    }
    report.previous = previous;
    report.lock_written = lock_written;
    report.resolved = resolved;
    Ok(report)
}
