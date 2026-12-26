//! Pure Node/npm/pnpm/Yarn/Bun/Rust/Go selection planning, plus uv/Python
//! when enabled, and repository-declared additional tools, not execution
//! authorization. A plan names the tool selection a lock implies; it never
//! reads installed tools. Consumers must separately bind the repository to
//! that selection's environment with trusted user state, gate managed mode,
//! and revalidate before use.

use std::collections::BTreeSet;

use turborepo_tool_install::{Selection, Tool};

use crate::{
    AdapterId,
    artifact_provision::{self, ArtifactPlan},
    bun_provision::BunPlan,
    execution_identity::{ExecutionContext, ExecutionSnapshot},
    go_discovery::GoVersion,
    go_provision::GoPlan,
    host_tools::{self, HostTools},
    lock::{Installation, Lock, Platform, Snapshot, StorageError},
    node_provision::NodePlan,
    npm_provision::NpmPlan,
    package_manager::{Declaration, Manager},
    pnpm_provision::{NodeBinding, PnpmPlan},
    python_provision::PythonPlan,
    rust_provision::{self, RustPlan},
    rustup_provision::RustupPlan,
    uv_provision::UvPlan,
    yarn_provision::YarnPlan,
};

const SUPPORTED: [AdapterId; 6] = [
    AdapterId::Node,
    AdapterId::Npm,
    AdapterId::Pnpm,
    AdapterId::Rust,
    AdapterId::Rustup,
    AdapterId::Go,
];

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("managed activation requires turbo.lock; run turbo setup locally and commit the lock")]
    MissingLock,
    #[error(
        "native declarations disagree with turbo.lock; run turbo setup locally and commit the lock"
    )]
    DeclarationDrift,
    #[error(
        "activation planning supports managed Node, npm, pnpm, Yarn, Bun, Rust, Go and additional \
         tools, plus uv and Python with experimentalPythonWorkspaces; use a supported setup \
         adapter"
    )]
    UnsupportedAdapter,
    /// A locked additional tool without an artifact for this platform, or
    /// whose export would shadow another selected tool.
    #[error(transparent)]
    AdditionalTool(artifact_provision::Error),
    #[error(
        "managed activation is unqualified for this platform; use a supported macOS, GNU Linux or \
         Windows x64 target"
    )]
    UnsupportedPlatform,
    #[error(
        "managed tools are not supported on musl Linux hosts such as Alpine; install the managed \
         tools on a supported macOS, GNU Linux or Windows x64 host"
    )]
    MuslHost,
    #[error(
        "invalid locked adapter metadata; run turbo setup locally and commit the repaired lock"
    )]
    InvalidLock,
    #[error("cannot capture or revalidate setup sources; run turbo setup: {0}")]
    Sources(#[from] StorageError),
    #[error("cannot select the locked execution snapshot; run turbo setup: {0}")]
    Selection(#[from] crate::execution_identity::Error),
    #[error("invalid clone-local setup selection; run turbo setup --no-lock")]
    InvalidSelection,
    #[error(transparent)]
    HostTools(#[from] host_tools::Error),
}

/// The tool selection, and execution snapshot, that a lock or clone-local
/// selection implies for one host. This is NOT a ready-to-execute capability:
/// trust/authorization and actual process wiring belong to the consumer.
pub struct ActivationPlan {
    snapshot: ExecutionSnapshot,
    selection: Selection,
}

impl ActivationPlan {
    /// A `turbo setup --no-lock` clone: plan the clone-local selection its
    /// user record holds, in place of turbo.lock, with the same declaration,
    /// adapter and installation checks. A turbo.lock in the root is the
    /// committed resolution and is never overridden. Node/npm/pnpm ecosystems
    /// only, like `--no-lock` setup. The snapshot identity is clone-local (see
    /// `ExecutionSnapshot::select_clone_local`).
    pub fn clone_local(
        sources: &Snapshot,
        context: ExecutionContext,
        recorded: &[u8],
    ) -> Result<Self, Error> {
        Self::clone_local_with_host(sources, context, recorded, &HostTools::empty())
    }

    /// [`ActivationPlan::clone_local`], substituting validated host-provided
    /// tools recorded for this clone.
    pub fn clone_local_with_host(
        sources: &Snapshot,
        context: ExecutionContext,
        recorded: &[u8],
        host_tools: &HostTools,
    ) -> Result<Self, Error> {
        Self::qualify(&context)?;
        if context.musl() {
            return Err(Error::MuslHost);
        }
        sources.ensure_current()?;
        if sources.previous_lock().is_some() {
            return Err(StorageError::Conflict.into());
        }
        let native = crate::native_baseline::NativeRecord::decode(recorded)
            .map_err(|_| Error::InvalidSelection)?;
        Self::from_selection(sources, native.selection(), true, context, host_tools)
    }

    /// Caller selects the exact sources and execution context; no root/host
    /// probes, ancestor search, system-tool fallback, resolution, or
    /// storage access. A missing lock is an error, not unconfigured-mode
    /// policy for future callers. Sources captured without Rust ecosystems
    /// ignore Rust declarations, so a lock with Rust selections is drift.
    pub fn captured(sources: &Snapshot, context: ExecutionContext) -> Result<Self, Error> {
        Self::captured_with_host(sources, context, &HostTools::empty())
    }

    /// [`ActivationPlan::captured`], substituting validated host-provided tools
    /// (`TURBO_SETUP_HOST_TOOLS`) for the active tools present in `host_tools`.
    pub fn captured_with_host(
        sources: &Snapshot,
        context: ExecutionContext,
        host_tools: &HostTools,
    ) -> Result<Self, Error> {
        Self::qualify(&context)?;
        sources.ensure_current()?;
        let lock = sources.previous_lock().ok_or(Error::MissingLock)?;
        Self::from_selection(sources, lock, false, context, host_tools)
    }

    fn qualify(context: &ExecutionContext) -> Result<(), Error> {
        let qualified = match context.artifact_platform() {
            Platform::MacosX64
            | Platform::MacosArm64
            | Platform::LinuxX64Gnu
            | Platform::LinuxArm64Gnu
            | Platform::LinuxX64Musl
            | Platform::LinuxArm64Musl => cfg!(unix),
            Platform::WindowsX64 => cfg!(windows),
            _ => false,
        };
        if !qualified {
            return Err(Error::UnsupportedPlatform);
        }
        Ok(())
    }

    /// `lock` is turbo.lock, or the clone-local selection a user record holds.
    fn from_selection(
        sources: &Snapshot,
        lock: &Lock,
        clone_local: bool,
        context: ExecutionContext,
        host_tools: &HostTools,
    ) -> Result<Self, Error> {
        // Before adapter checks, so musl users get the actionable reason.
        if context.musl() {
            return Err(Error::MuslHost);
        }
        let python = sources.ecosystems().python;
        if lock.tools().is_empty()
            || lock.tools().iter().any(|(id, tool)| {
                let adapter = AdapterId::parse(&tool.adapter);
                let builtin = id == &tool.adapter
                    && (adapter.is_some_and(|id| SUPPORTED.contains(&id))
                        || matches!(adapter, Some(AdapterId::Yarn | AdapterId::Bun))
                        || (python && matches!(adapter, Some(AdapterId::Uv | AdapterId::Python))));
                let installation = match &tool.installation {
                    Installation::Managed { .. } => true,
                    Installation::Bundled { .. } => id == AdapterId::Npm.as_str(),
                };
                !(builtin || tool.adapter == AdapterId::Artifact.as_str()) || !installation
            })
        {
            return Err(Error::UnsupportedAdapter);
        }
        // Without the Go workspace flag its declarations are unread, so a
        // locked Go selection is drift, as in setup, never activated.
        if !sources.ecosystems().go && lock.tools().contains_key(AdapterId::Go.as_str()) {
            return Err(Error::DeclarationDrift);
        }
        sources
            .check_native_coverage(Some(lock))
            .map_err(|_| Error::InvalidLock)?;
        // Additional-tool entries are projections of the root configuration,
        // so any difference, including a removed declaration, is drift.
        if !lock
            .matches_native(sources.declarations())
            .map_err(|_| Error::InvalidLock)?
            || !sources.matches_additional(lock)
        {
            return Err(Error::DeclarationDrift);
        }
        if !host_tools.is_empty() {
            host_tools.validate_for_lock(sources, lock)?;
        }
        let platform = context.artifact_platform();
        let version =
            |tool: &Tool| semver::Version::parse(&tool.version).map_err(|_| Error::InvalidLock);
        let mut tools = Vec::new();
        // Python- and Go-only repositories lock no Node; pnpm still requires it.
        let mut managed_node: Option<NodePlan> = None;
        let host_node = host_tools.get(AdapterId::Node.as_str());
        if let Some(locked_node) = lock.tools().get(AdapterId::Node.as_str()) {
            if let Some(host) = host_node {
                let locked_ver =
                    semver::Version::parse(&locked_node.version).map_err(|_| Error::InvalidLock)?;
                if !sources
                    .node_requirements()?
                    .matches_locked_version(&locked_ver)
                {
                    return Err(Error::DeclarationDrift);
                }
                tools.push(host.inventory_tool(AdapterId::Node.as_str(), platform)?);
            } else {
                let node = NodePlan::from_lock(lock, platform).map_err(|_| Error::InvalidLock)?;
                if !sources
                    .node_requirements()?
                    .matches_locked_version(&version(node.inventory_tool())?)
                {
                    return Err(Error::DeclarationDrift);
                }
                tools.push(node.inventory_tool().clone());
                managed_node = Some(node);
            }
        }
        let node_binding = match (&managed_node, host_node) {
            (Some(node), _) => Some(NodeBinding::Managed(node)),
            (None, Some(host)) => Some(NodeBinding::Host(host)),
            (None, None) => None,
        };
        if [
            AdapterId::Npm.as_str(),
            AdapterId::Pnpm.as_str(),
            AdapterId::Yarn.as_str(),
            AdapterId::Bun.as_str(),
        ]
        .iter()
        .any(|id| lock.tools().contains_key(*id))
        {
            let manager = sources.package_manager()?.ok_or(Error::DeclarationDrift)?;
            if let Some(tool) = manager_tool(lock, platform, node_binding, &manager)? {
                tools.push(tool);
            }
        }
        // A selection holds its tools in ID order.
        let host_python = host_tools.get(AdapterId::Python.as_str());
        if lock.tools().contains_key(AdapterId::Uv.as_str()) {
            let plan = UvPlan::from_lock_with_host(lock, platform, host_python)
                .map_err(|_| Error::InvalidLock)?;
            let requirement = sources.uv_requirement()?.ok_or(Error::DeclarationDrift)?;
            if !requirement.matches(&version(plan.inventory_tool())?) {
                return Err(Error::DeclarationDrift);
            }
            tools.push(plan.inventory_tool().clone());
        }
        if let Some(locked_python) = lock.tools().get(AdapterId::Python.as_str()) {
            let requirement = sources
                .python_requirement()?
                .ok_or(Error::DeclarationDrift)?;
            if let Some(host) = host_python {
                let locked_ver = semver::Version::parse(&locked_python.version)
                    .map_err(|_| Error::InvalidLock)?;
                if !requirement.matches(&locked_ver) {
                    return Err(Error::DeclarationDrift);
                }
                tools.push(host.inventory_tool(AdapterId::Python.as_str(), platform)?);
            } else {
                let plan = PythonPlan::from_lock(lock, platform).map_err(|_| Error::InvalidLock)?;
                if !requirement.matches(&version(plan.inventory_tool())?) {
                    return Err(Error::DeclarationDrift);
                }
                tools.push(plan.inventory_tool().clone());
            }
        }
        // A selection holds its tools in id order.
        let host_rust = host_tools.get(AdapterId::Rust.as_str());
        if let Some(tool) = lock.tools().get(AdapterId::Rust.as_str()) {
            if !lock.tools().contains_key(AdapterId::Rustup.as_str()) {
                return Err(Error::InvalidLock);
            }
            // Same semantic binding as setup: the exact channel and options
            // must still satisfy the captured root toolchain file.
            let toolchain = sources.rust_toolchain()?.ok_or(Error::DeclarationDrift)?;
            if !rust_provision::satisfies(&toolchain, tool) {
                return Err(Error::DeclarationDrift);
            }
            if let Some(host) = host_rust {
                tools.push(host.inventory_tool(AdapterId::Rust.as_str(), platform)?);
            } else {
                let rust = RustPlan::from_lock(lock, platform).map_err(|_| Error::InvalidLock)?;
                tools.push(rust.inventory_tool().clone());
            }
        }
        if lock.tools().contains_key(AdapterId::Rustup.as_str()) && host_rust.is_none() {
            let rustup = RustupPlan::from_lock(lock, platform).map_err(|_| Error::InvalidLock)?;
            tools.push(rustup.inventory_tool().clone());
        }
        if let Some(locked_go) = lock.tools().get(AdapterId::Go.as_str()) {
            let go_version = GoVersion::parse(&locked_go.version).ok_or(Error::InvalidLock)?;
            // Matching provenance cannot authorize a release outside the native
            // minimum or an exact `toolchain` preference.
            if !sources
                .go_requirements()?
                .is_some_and(|requirements| requirements.matches_locked(go_version))
            {
                return Err(Error::DeclarationDrift);
            }
            if let Some(host) = host_tools.get(AdapterId::Go.as_str()) {
                tools.push(host.inventory_tool(AdapterId::Go.as_str(), platform)?);
            } else {
                let go = GoPlan::from_lock(lock, platform).map_err(|_| Error::InvalidLock)?;
                tools.push(go.inventory_tool().clone());
            }
        }
        // Declared executables share the managed bin directory with the
        // built-in exports; their paths stay relative to the full installed
        // tree, so executable-relative resources keep resolving.
        let artifacts = ArtifactPlan::from_lock(lock, platform).map_err(|error| match error {
            artifact_provision::Error::MissingTarget { .. } => Error::AdditionalTool(error),
            _ => Error::InvalidLock,
        })?;
        let declared = artifacts.iter().map(ArtifactPlan::inventory_tool);
        artifact_provision::check_exports(&tools, declared.clone())
            .map_err(Error::AdditionalTool)?;
        tools.extend(declared.cloned());
        let selected: BTreeSet<_> = lock
            .tools()
            .keys()
            .filter(|id| !(host_rust.is_some() && id.as_str() == AdapterId::Rustup.as_str()))
            .cloned()
            .collect();
        let snapshot = if clone_local {
            ExecutionSnapshot::select_clone_local_with_host(lock, context, &selected, host_tools)?
        } else {
            ExecutionSnapshot::select_with_host(lock, context, &selected, host_tools)?
        };
        let selection = Selection::new(tools).map_err(|_| Error::InvalidLock)?;
        sources.ensure_current()?;
        Ok(Self {
            snapshot,
            selection,
        })
    }

    pub fn snapshot(&self) -> &ExecutionSnapshot {
        &self.snapshot
    }

    /// The selected tools, in id order.
    pub fn tools(&self) -> &[Tool] {
        self.selection.tools()
    }

    /// The selection whose environment must be installed and recorded.
    pub fn selection(&self) -> &Selection {
        &self.selection
    }
}

/// The installed identity setup provisions for the declared manager. Each plan
/// shares setup's full authored-pin validation and reuse identity, so an
/// authoritative version never erases devEngines integrity.
fn manager_tool(
    lock: &Lock,
    platform: Platform,
    node: Option<NodeBinding<'_>>,
    manager: &Declaration,
) -> Result<Option<Tool>, Error> {
    let node = || node.ok_or(Error::InvalidLock);
    let id = match manager.manager {
        Manager::Npm => AdapterId::Npm.as_str(),
        Manager::Pnpm => AdapterId::Pnpm.as_str(),
        Manager::Yarn => AdapterId::Yarn.as_str(),
        Manager::Bun => AdapterId::Bun.as_str(),
        _ => return Err(Error::UnsupportedAdapter),
    };
    if !lock.tools().contains_key(id) {
        return Err(Error::DeclarationDrift);
    }
    if manager.manager == Manager::Npm {
        return NpmPlan::from_declaration_with_node(lock, platform, node()?, manager)
            .map(|plan| plan.map(|plan| plan.inventory_tool().clone()))
            .map_err(|_| Error::InvalidLock);
    }
    Ok(Some(match manager.manager {
        Manager::Pnpm => PnpmPlan::from_declaration_with_node(lock, platform, node()?, manager)
            .map_err(|_| Error::InvalidLock)?
            .inventory_tool()
            .clone(),
        Manager::Yarn => YarnPlan::from_declaration_with_node(lock, platform, node()?, manager)
            .map_err(|_| Error::InvalidLock)?
            .inventory_tool()
            .clone(),
        _ => BunPlan::from_declaration(lock, platform, manager)
            .map_err(|_| Error::InvalidLock)?
            .inventory_tool()
            .clone(),
    }))
}

#[cfg(all(test, unix))]
mod tests;
