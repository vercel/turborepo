//! Repository contributors: construction-time adapters for language ecosystems.
//!
//! A [`RepositoryContributor`] discovers ecosystem packages and contributes
//! immutable observations. JavaScript is the first implementation
//! ([`JavaScriptContributor`]); additional producers (e.g. Cargo) register
//! alongside it during package-graph construction. A [`PackageManifest`]
//! declares the manifest files through which file-oriented consumers assign
//! files to the same ecosystem's packages.
//!
//! # Design rules
//!
//! These rules keep the door open to an out-of-process plugin architecture
//! (subprocess or WASM adapters implementing this same trait) without
//! committing to one today:
//!
//! 1. Trait methods are coarse-grained and data-in/data-out: arguments and
//!    return values are serializable-shaped (paths, strings, plain structs). No
//!    internal graph types, no lifetime-carrying views, no callbacks.
//! 2. [`ToolchainId`] is an open identifier, never a closed enum. A future
//!    toolchain (or plugin) mints a new id without touching existing code.
//! 3. Contributors are construction-scoped. Runtime consumers use immutable
//!    knowledge retained by the completed package graph.
//!
//! # Known debt
//!
//! Some JavaScript machinery that predates this abstraction is still called
//! directly, outside the trait, because the build phases that need it have
//! no trait surface yet. The list below is a checklist to burn down: as the
//! trait gains a surface for each concern, the corresponding direct access
//! goes away. When the list is empty, JavaScript is fully behind the
//! abstraction.
//!
//! - [`JavaScriptContributor::package_manager`] and
//!   [`JavaScriptContributor::lockfile`]: package-manager resolution and the
//!   lockfile it resolves feed workspace links and the changed-lockfile
//!   comparison in the package graph builder.
//! - `JavaScriptContributor::workspace_manifests`: the builder classifies the
//!   root manifest's dependencies itself, and that rule resolves a workspace
//!   specifier against the workspace's declared version.
#![allow(clippy::disallowed_methods)]

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    fmt,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    process::Command,
    sync::Arc,
};

use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf,
};
use turborepo_lockfiles::Lockfile;
use turborepo_spanned::Spanned;

use crate::{
    bootstrap::javascript::ResolvedJavaScript,
    change_knowledge::ChangeObservation,
    discovery::{self, CachingPackageDiscovery, PackageDiscovery},
    external_resolution::ExternalResolutionDomain,
    package_graph::dep_splitter::classify_manifests,
    package_json::{FileSystemPackageJsonLoader, PackageJson, PackageJsonLoader},
    package_manager::JsPackageManager,
    prune_knowledge::PruneDomain,
    relationships::Relationship,
};

/// Below this many workspaces, JavaScript discovery parses `package.json`
/// manifests on the calling thread instead of the rayon pool.
const PARALLEL_MANIFEST_PARSE_MIN_WORKSPACES: usize = 32;

/// Identifies a toolchain: the language ecosystem a package belongs to.
///
/// Open by design (see the module's design rules): any string can be a
/// toolchain id, so new toolchains — including, potentially, ones loaded as
/// plugins — do not require changes to this type.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ToolchainId(Cow<'static, str>);

impl ToolchainId {
    /// The JavaScript toolchain: packages discovered from `package.json`
    /// manifests, regardless of package manager or runtime.
    pub const JAVASCRIPT: ToolchainId = ToolchainId(Cow::Borrowed("javascript"));

    /// The Rust toolchain: crates discovered from a Cargo workspace (see
    /// `turborepo-cargo`). Named for the language — the public axis users
    /// think in — while the implementation is Cargo-specific.
    /// Experimental, gated behind `futureFlags.experimentalCargoWorkspaces`.
    pub const RUST: ToolchainId = ToolchainId(Cow::Borrowed("rust"));

    /// The Python toolchain: packages discovered from a uv workspace (see
    /// `turborepo-uv`). Named for the language, like [`ToolchainId::RUST`],
    /// while the implementation is uv-specific — uv is the only supported
    /// Python package manager. Experimental, gated behind
    /// `futureFlags.experimentalPythonWorkspaces`.
    pub const PYTHON: ToolchainId = ToolchainId(Cow::Borrowed("python"));

    /// The Go toolchain: modules discovered from a `go.work` workspace (see
    /// `turborepo-go`). Experimental, gated behind
    /// `futureFlags.experimentalGoWorkspaces`.
    pub const GO: ToolchainId = ToolchainId(Cow::Borrowed("go"));

    pub fn new(id: impl Into<Cow<'static, str>>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// This toolchain's key in a task's `command` map.
    ///
    /// `turbo.json` keys per-toolchain `command` defaults by canonical
    /// toolchain id, so the key is the id itself. A scope still opts in to a
    /// key separately from its provenance, because a producer may resolve the
    /// commands of a toolchain other than its own.
    pub fn into_command_map_key(self) -> Cow<'static, str> {
        self.0
    }
}

impl Default for ToolchainId {
    fn default() -> Self {
        Self::JAVASCRIPT
    }
}

impl fmt::Display for ToolchainId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Whether a task namespace inherits the root JavaScript package's dependency
/// closure (its internal packages and its external lockfile closure) as
/// implied dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RootDependencyInputs {
    Inherited,
    NotInherited,
}

impl RootDependencyInputs {
    pub fn for_namespace(
        is_root_namespace: bool,
        contract: Option<&crate::task_contracts::ScopeTaskContract>,
    ) -> Self {
        match contract {
            _ if is_root_namespace => Self::Inherited,
            None => Self::Inherited,
            Some(contract) if contract.is_package_json_scope() => Self::Inherited,
            Some(_) => Self::NotInherited,
        }
    }
}

/// Managed-tool environment overrides passed explicitly to Turborepo's own
/// toolchain probes (`cargo`, `rustc`, `uv`, `python`, `go`) on each
/// [`Command`], avoiding process-wide `std::env::set_var` mutations.
///
/// The default value carries no overrides, so probes inherit the process
/// environment unchanged.
#[derive(Debug, Clone, Default)]
pub struct ProbeEnv {
    inner: Option<Arc<ProbeEnvInner>>,
}

#[derive(Debug, Default)]
struct ProbeEnvInner {
    vars: BTreeMap<String, String>,
    trusted_bin: Option<PathBuf>,
}

impl ProbeEnv {
    /// Builds a probe environment from revalidated managed-tool overrides.
    /// The first entry of `PATH` (when present) is the authorized managed bin
    /// directory that `turborepo-uv` trusts even when it lives inside the
    /// repository.
    pub fn from_managed_overrides(overrides: impl IntoIterator<Item = (String, String)>) -> Self {
        let vars: BTreeMap<String, String> = overrides.into_iter().collect();
        if vars.is_empty() {
            return Self::default();
        }
        let trusted_bin = vars
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
            .and_then(|(_, path)| std::env::split_paths(path).next());
        Self {
            inner: Some(Arc::new(ProbeEnvInner { vars, trusted_bin })),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_none()
    }

    pub fn vars(&self) -> impl Iterator<Item = (&str, &str)> {
        self.inner
            .iter()
            .flat_map(|inner| inner.vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        let inner = self.inner.as_deref()?;
        if cfg!(windows) {
            inner
                .vars
                .iter()
                .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
                .map(|(_, value)| value.as_str())
        } else {
            inner.vars.get(key).map(String::as_str)
        }
    }

    /// Reads `key` from the managed overrides when present, otherwise from the
    /// process environment.
    pub fn var_os(&self, key: &str) -> Option<OsString> {
        self.get(key)
            .map(OsString::from)
            .or_else(|| std::env::var_os(key))
    }

    pub fn path(&self) -> Option<&str> {
        self.get("PATH")
    }

    /// The authorized managed bin directory, if `PATH` was provided by managed
    /// activation.
    pub fn trusted_bin(&self) -> Option<&Path> {
        self.inner
            .as_deref()
            .and_then(|inner| inner.trusted_bin.as_deref())
    }

    /// Resolves `program` against the managed `PATH` override when present, or
    /// the process `PATH` otherwise.
    pub fn which(&self, program: &str, cwd: &Path) -> Result<PathBuf, which::Error> {
        if let Some(path) = self.path() {
            which::which_in(program, Some(path), cwd)
        } else {
            which::which(program)
        }
    }

    /// Applies the managed-tool overrides onto `command`.
    pub fn apply_to(&self, command: &mut Command) {
        if let Some(inner) = &self.inner {
            command.envs(inner.vars.iter());
        }
    }

    /// Constructs a [`Command`] for `program` resolved against the managed
    /// `PATH` (when overridden) with all managed-tool variables applied.
    pub fn command(&self, program: &str, cwd: &Path) -> Command {
        let mut command = if let Some(path) = self.path() {
            match which::which_in(program, Some(path), cwd) {
                Ok(executable) => Command::new(executable),
                Err(_) => {
                    #[cfg(windows)]
                    {
                        // On Windows, `CreateProcessW` ignores the child's PATH
                        // when resolving a bare program name and would fall back
                        // to the parent process's PATH.
                        Command::new(Path::new(r"\\?\turborepo-missing-probe").join(program))
                    }
                    #[cfg(not(windows))]
                    {
                        Command::new(program)
                    }
                }
            }
        } else {
            Command::new(program)
        };
        self.apply_to(&mut command);
        command
    }
}

/// Output from native package discovery.
///
/// Identity and source facts feed [`crate::knowledge::RepositoryKnowledge`];
/// producers contribute normalized relationships and tasks directly.
#[derive(Debug, Clone)]
pub struct DiscoveredPackage {
    /// Real user-facing identity, extracted by the native producer. `None`
    /// preserves JavaScript's historical unnamed-package suppression.
    name: Option<String>,
    /// Source provenance for the authored package name, when the producer read
    /// the identity out of a manifest it can point back into.
    name_source: Option<Spanned<()>>,
    /// Whether this is a real package or an execution-only aggregate scope.
    scope_kind: DiscoveredScopeKind,
    /// Absolute path to the package's native manifest (`package.json`,
    /// `Cargo.toml`, ...).
    manifest_path: AbsoluteSystemPathBuf,
    /// Native relationship facts, already classified by the producer. An empty
    /// list declares that this package has no relationships.
    native_relationships: Vec<Relationship>,
    /// Native task facts contributed at discovery time. `None` means this scope
    /// contributes no tasks. JavaScript, Cargo, uv, and Go fill this with their
    /// own task facts.
    native_tasks: Option<Vec<crate::native_tasks::NativeTask>>,
    task_contract: Option<crate::task_contracts::ScopeTaskContract>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveredScopeKind {
    Package,
    Aggregate,
}

pub struct DiscoveredPackageParts {
    pub name: Option<String>,
    pub name_source: Option<Spanned<()>>,
    pub scope_kind: DiscoveredScopeKind,
    pub manifest_path: AbsoluteSystemPathBuf,
    pub native_relationships: Vec<Relationship>,
    pub native_tasks: Option<Vec<crate::native_tasks::NativeTask>>,
    pub task_contract: Option<crate::task_contracts::ScopeTaskContract>,
}

/// Parser-neutral observation of one contributed native workspace root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRoot {
    kind: String,
    path: AbsoluteSystemPathBuf,
}

impl WorkspaceRoot {
    pub fn new(kind: impl Into<String>, path: AbsoluteSystemPathBuf) -> Self {
        Self {
            kind: kind.into(),
            path,
        }
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }

    pub fn path(&self) -> &AbsoluteSystemPath {
        &self.path
    }
}

/// One contributor's package/scope and native workspace-root observations.
#[derive(Debug, Default, Clone)]
pub struct DiscoveredPackages {
    packages: Vec<DiscoveredPackage>,
    workspace_roots: Vec<WorkspaceRoot>,
    external_resolutions: Vec<ExternalResolutionDomain>,
    change_observations: Vec<ChangeObservation>,
    prune_domains: Vec<Arc<dyn PruneDomain>>,
}

pub type DiscoveredPackagesParts = (
    Vec<DiscoveredPackage>,
    Vec<WorkspaceRoot>,
    Vec<ExternalResolutionDomain>,
    Vec<ChangeObservation>,
    Vec<Arc<dyn PruneDomain>>,
);

impl DiscoveredPackages {
    /// Translate repository references only. Native command arguments, external
    /// dependency identities and lockfile contents keep their original names.
    pub(crate) fn qualify_names(&mut self, names: &HashMap<String, String>) {
        for package in &mut self.packages {
            if let Some(name) = package.name.as_mut()
                && let Some(identity) = names.get(name)
            {
                name.clone_from(identity);
            }
            for edge in package.native_relationships.iter_mut() {
                edge.qualify_target(names);
            }
        }
        for domain in &mut self.external_resolutions {
            domain.qualify_members(names);
        }
        for domain in &mut self.prune_domains {
            *domain = crate::prune_knowledge::qualified_domain(domain.clone(), names);
        }
    }

    pub fn new(packages: Vec<DiscoveredPackage>, workspace_roots: Vec<WorkspaceRoot>) -> Self {
        Self {
            packages,
            workspace_roots,
            external_resolutions: Vec::new(),
            change_observations: Vec::new(),
            prune_domains: Vec::new(),
        }
    }

    pub fn with_external_resolution(mut self, resolution: ExternalResolutionDomain) -> Self {
        self.external_resolutions.push(resolution);
        self
    }

    pub fn with_change_observation(mut self, observation: ChangeObservation) -> Self {
        self.change_observations.push(observation);
        self
    }

    pub fn with_prune_domain(mut self, domain: Arc<dyn PruneDomain>) -> Self {
        self.prune_domains.push(domain);
        self
    }

    pub fn packages(&self) -> &[DiscoveredPackage] {
        &self.packages
    }

    pub fn workspace_roots(&self) -> &[WorkspaceRoot] {
        &self.workspace_roots
    }

    pub fn into_parts(self) -> DiscoveredPackagesParts {
        (
            self.packages,
            self.workspace_roots,
            self.external_resolutions,
            self.change_observations,
            self.prune_domains,
        )
    }
}

impl DiscoveredPackage {
    /// Construct a real package observation. `None` preserves unnamed
    /// JavaScript package suppression.
    pub fn package(name: Option<String>, manifest_path: AbsoluteSystemPathBuf) -> Self {
        Self {
            name,
            name_source: None,
            scope_kind: DiscoveredScopeKind::Package,
            manifest_path,
            native_relationships: Vec::new(),
            native_tasks: None,
            task_contract: None,
        }
    }

    /// Construct a named aggregate execution scope.
    pub fn aggregate(name: String, manifest_path: AbsoluteSystemPathBuf) -> Self {
        Self {
            name: Some(name),
            name_source: None,
            scope_kind: DiscoveredScopeKind::Aggregate,
            manifest_path,
            native_relationships: Vec::new(),
            native_tasks: None,
            task_contract: None,
        }
    }

    /// Point back into the manifest the identity was read from, so diagnostics
    /// can render the authored name.
    pub fn with_name_source(mut self, source: Spanned<()>) -> Self {
        self.name_source = Some(source);
        self
    }

    /// Supply already-classified native relationship facts. An empty list
    /// declares that this package has no relationships.
    pub fn with_native_relationships(mut self, relationships: Vec<Relationship>) -> Self {
        self.native_relationships = relationships;
        self
    }

    /// Supply native task facts observed at discovery time.
    pub fn with_native_tasks(mut self, tasks: Vec<crate::native_tasks::NativeTask>) -> Self {
        self.native_tasks = Some(tasks);
        self
    }

    pub fn with_task_contract(
        mut self,
        contract: crate::task_contracts::ScopeTaskContract,
    ) -> Self {
        self.task_contract = Some(contract);
        self
    }

    /// The authoritative identity of this observed scope, when it has one.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Absolute path to the scope's native manifest.
    pub fn manifest_path(&self) -> &AbsoluteSystemPath {
        &self.manifest_path
    }

    pub fn scope_kind(&self) -> DiscoveredScopeKind {
        self.scope_kind
    }

    pub fn into_parts(self) -> DiscoveredPackageParts {
        let Self {
            name,
            name_source,
            scope_kind,
            manifest_path,
            native_relationships,
            native_tasks,
            task_contract,
        } = self;
        DiscoveredPackageParts {
            name,
            name_source,
            scope_kind,
            manifest_path,
            native_relationships,
            native_tasks,
            task_contract,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Discovery(#[from] discovery::Error),
    #[error(transparent)]
    Descriptor(#[from] crate::package_json::Error),
    /// A toolchain-specific failure. Boxed rather than enumerated so the
    /// generic error surface does not accumulate a variant per toolchain.
    #[error(transparent)]
    Failed(Box<dyn std::error::Error + Send + Sync>),
}

/// The future returned by [`RepositoryContributor::discover_packages`]. Boxed
/// so the contributor trait stays object-safe.
pub type DiscoverPackagesFuture<'a> =
    Pin<Box<dyn Future<Output = Result<DiscoveredPackages, Error>> + Send + 'a>>;

/// The future returned by
/// [`RepositoryContributor::discover_package_scopes`]. Boxed so the
/// contributor trait stays object-safe.
pub type DiscoverPackageScopesFuture<'a> =
    Pin<Box<dyn Future<Output = Result<DiscoveredPackageScopes, Error>> + Send + 'a>>;

/// One scope identity from a [`DiscoveredPackageScopes`] inventory: the
/// user-facing name, the native manifest that defines it, and its declared
/// package.json classification.
///
/// An inventory never claims tasks, edges, or contracts; it is scope metadata
/// for query narrowing and lazy loading, never a pretend executable task
/// graph. Its package.json classification is copied from the contributor's
/// contract in full discovery, never inferred from the manifest name.
#[derive(Debug, Clone)]
pub struct DiscoveredPackageScope {
    name: Option<String>,
    manifest_path: AbsoluteSystemPathBuf,
    scope_kind: DiscoveredScopeKind,
    package_json_scope: bool,
}

impl DiscoveredPackageScope {
    /// A real-package scope. `name: None` preserves full discovery's
    /// unnamed-package suppression.
    pub fn new(name: Option<String>, manifest_path: AbsoluteSystemPathBuf) -> Self {
        Self {
            name,
            manifest_path,
            scope_kind: DiscoveredScopeKind::Package,
            package_json_scope: false,
        }
    }

    /// Declares this scope as a JavaScript package defined by a `package.json`
    /// manifest, matching the contributor's full task contract.
    pub fn with_package_json_scope(mut self) -> Self {
        self.package_json_scope = true;
        self
    }

    /// Converts this scope into an execution-only aggregate, matching a
    /// [`DiscoveredPackage::aggregate`] observation from full discovery.
    pub fn into_aggregate(mut self) -> Self {
        self.scope_kind = DiscoveredScopeKind::Aggregate;
        self
    }

    /// The scope's user-facing identity, when it has one.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Absolute path to the scope's native manifest (`package.json`,
    /// `Cargo.toml`, `go.mod`, `pyproject.toml`, ...).
    pub fn manifest_path(&self) -> &AbsoluteSystemPath {
        &self.manifest_path
    }

    pub fn scope_kind(&self) -> DiscoveredScopeKind {
        self.scope_kind
    }

    /// Whether the contributor classifies this scope as a JavaScript package.
    pub fn is_package_json_scope(&self) -> bool {
        self.package_json_scope
    }
}

/// Cheap, exact, subprocess-free scope inventory from one contributor, as
/// returned by [`RepositoryContributor::discover_package_scopes`].
///
/// Scope names, manifest paths, and workspace roots only — see
/// [`DiscoveredPackageScope`]. Every identity here must equal the identity
/// [`RepositoryContributor::discover_packages`] contributes.
#[derive(Debug, Default, Clone)]
pub struct DiscoveredPackageScopes {
    scopes: Vec<DiscoveredPackageScope>,
    workspace_roots: Vec<WorkspaceRoot>,
}

pub type DiscoveredPackageScopesParts = (Vec<DiscoveredPackageScope>, Vec<WorkspaceRoot>);

impl DiscoveredPackageScopes {
    pub(crate) fn qualify_names(&mut self, names: &HashMap<String, String>) {
        for scope in &mut self.scopes {
            if let Some(name) = scope.name.as_mut()
                && let Some(identity) = names.get(name)
            {
                name.clone_from(identity);
            }
        }
    }

    pub fn new(scopes: Vec<DiscoveredPackageScope>, workspace_roots: Vec<WorkspaceRoot>) -> Self {
        Self {
            scopes,
            workspace_roots,
        }
    }

    /// Project a full observation envelope into its scope inventory.
    ///
    /// For contributors whose full discovery is already subprocess-free
    /// (in-process manifest parsing — JavaScript, and any in-process
    /// producer), this is a faithful `discover_package_scopes`
    /// implementation: same scopes, same roots. Contributors that shell out
    /// during full discovery must not use it by calling `discover_packages`;
    /// their inventory has to come from in-process parsing alone.
    pub fn from_full_observation(
        packages: &[DiscoveredPackage],
        workspace_roots: &[WorkspaceRoot],
    ) -> Self {
        let scopes = packages
            .iter()
            .map(|package| {
                let mut scope = DiscoveredPackageScope::new(
                    package.name().map(str::to_string),
                    package.manifest_path().to_owned(),
                );
                if matches!(package.scope_kind(), DiscoveredScopeKind::Aggregate) {
                    scope = scope.into_aggregate();
                } else if package
                    .task_contract
                    .as_ref()
                    .is_some_and(|contract| contract.is_package_json_scope())
                {
                    scope = scope.with_package_json_scope();
                }
                scope
            })
            .collect();
        Self {
            scopes,
            workspace_roots: workspace_roots.to_vec(),
        }
    }

    pub fn scopes(&self) -> &[DiscoveredPackageScope] {
        &self.scopes
    }

    pub fn workspace_roots(&self) -> &[WorkspaceRoot] {
        &self.workspace_roots
    }

    pub fn into_parts(self) -> DiscoveredPackageScopesParts {
        (self.scopes, self.workspace_roots)
    }
}

/// A command resolved from native-task knowledge, as plain data. The executor
/// turns it into a process, applying the task's environment, stdin policy,
/// and any decorations that are not toolchain concerns (e.g.
/// microfrontends proxy variables).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCommand {
    /// The program to execute. `OsString` rather than `String` only to
    /// tolerate non-UTF-8 binary paths; the value is still plain data.
    pub program: OsString,
    pub args: Vec<OsString>,
    /// Absolute directory to run in.
    pub cwd: AbsoluteSystemPathBuf,
    /// Mutually-exclusive execution group: the executor runs at most one
    /// command per group at a time, process-wide. For tools that hold
    /// global locks (e.g. Cargo's build directory), where concurrent
    /// processes cannot make progress anyway.
    pub serial_group: Option<String>,
}

/// Build a [`TaskCommand`] from a task's `command` override: element 0 is
/// the program, the rest its arguments — nothing is prepended, by any
/// toolchain. Pass-through args append verbatim (turbo cannot know an
/// arbitrary command's separator convention). The working directory is the
/// package's own, uniformly across toolchains; the caller supplies its
/// toolchain-specific serial group.
pub fn override_task_command(
    context: &crate::package_graph::PackageTaskContext<'_>,
    override_command: &[String],
    pass_through_args: Option<&[String]>,
    serial_group: Option<String>,
) -> Option<TaskCommand> {
    let (program, args) = override_command.split_first()?;
    let mut args: Vec<OsString> = args.iter().map(OsString::from).collect();
    if let Some(pass_through_args) = pass_through_args {
        args.extend(pass_through_args.iter().map(OsString::from));
    }
    Some(TaskCommand {
        program: OsString::from(program),
        args,
        cwd: context.repository_root().resolve(context.directory()),
        serial_group,
    })
}

/// One manifest file an ecosystem declares as a package boundary.
///
/// File-oriented repository consumers assign files to packages through these
/// declarations instead of matching ecosystem manifests themselves.
#[derive(Clone, Copy)]
pub struct PackageManifest {
    file_name: &'static str,
    precedence: u8,
    namespace: &'static str,
    name: fn(&str, &str) -> Option<String>,
}

impl PackageManifest {
    pub const fn new(
        file_name: &'static str,
        precedence: u8,
        namespace: &'static str,
        name: fn(&str, &str) -> Option<String>,
    ) -> Self {
        Self {
            file_name,
            precedence,
            namespace,
            name,
        }
    }

    pub fn file_name(&self) -> &'static str {
        self.file_name
    }

    /// The package `contents` define at repository-relative `dir`, named in
    /// this ecosystem's namespace.
    pub fn package(&self, contents: &str, dir: &str) -> Option<PackageBoundary> {
        (self.name)(contents, dir).map(|name| PackageBoundary {
            name: format!("{}:{name}", self.namespace),
            precedence: self.precedence,
        })
    }
}

/// One package a manifest declares, with its precedence among manifests in the
/// same directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageBoundary {
    pub name: String,
    pub precedence: u8,
}

/// A language ecosystem that contributes packages to the repository.
///
/// See the module docs for the design rules trait methods must follow.
pub trait RepositoryContributor: Send + Sync {
    /// This contributor's ecosystem identifier.
    fn id(&self) -> ToolchainId;

    /// Discover this contributor's packages/scopes and native workspace roots
    /// in one observation envelope.
    fn discover_packages(&self) -> DiscoverPackagesFuture<'_>;

    /// Hint that [`RepositoryContributor::discover_packages`] will be
    /// requested, so toolchain subprocesses may start in the background and
    /// overlap other construction work.
    ///
    /// Core only issues this hint when the run will load every owner, and
    /// only after [`RepositoryContributor::discover_package_scopes`] for this
    /// contributor has succeeded with at least one scope. Static analysis
    /// always decides eligibility first; a repository the inventory rejects
    /// or finds empty never starts a toolchain subprocess through this hint.
    /// Prefetching MUST NOT change any observable result: errors, warnings,
    /// and facts are still produced by `discover_packages`. Default: no-op.
    fn prefetch_packages(&self) {}

    /// Cheap, subprocess-free inventory of the scopes this contributor owns.
    ///
    /// This is the lazy-loading boundary: core builds a repository graph from
    /// these inventories (plus the always-in-process JavaScript discovery)
    /// without invoking any native toolchain, resolves package-level queries
    /// against it, and then calls [`RepositoryContributor::discover_packages`]
    /// — the authoritative observation — for exactly the contributors whose
    /// scopes or task metadata a run actually consults.
    ///
    /// Contract:
    ///
    /// - Implementations MUST NOT invoke toolchain subprocesses. Manifest and
    ///   workspace-definition parsing happens in-process.
    /// - Implementations MUST report exactly the scope names, manifest paths,
    ///   workspace roots, and package.json scope classification that
    ///   [`RepositoryContributor::discover_packages`] would contribute.
    ///   Identity and membership may not diverge between the two methods; that
    ///   invariant is what lets core narrow queries against an inventory
    ///   without loading the toolchain.
    /// - Implementations MUST NOT claim tasks, edges, relationships, task
    ///   contracts, external resolutions, change observations, or prune
    ///   domains. Those are authoritative full-discovery facts; an inventory
    ///   that guessed them would be a pretend task graph.
    /// - A scope with no name is still reported (`name: None`) so the
    ///   unnamed-package suppression matches full discovery.
    ///
    /// Errors use the existing diagnostics for the underlying cause (for
    /// example a malformed manifest). Core does not fall back to
    /// [`RepositoryContributor::discover_packages`] on failure: doing so would
    /// silently run subprocesses for runs that never touch this toolchain.
    fn discover_package_scopes(&self) -> DiscoverPackageScopesFuture<'_>;

    /// Subprocess-free, conservative package inputs for affectedness only.
    /// Separate from identity inventory and authoritative task relationships.
    /// Some must cover every real package and include every possible local
    /// input across target/feature/marker choices. Unknown inputs must be
    /// marked unresolved. None means this contributor cannot provide static
    /// dependency knowledge.
    fn discover_static_dependencies(&self) -> DiscoverStaticDependenciesFuture<'_> {
        Box::pin(async { Ok(None) })
    }
}

pub type DiscoverStaticDependenciesFuture<'a> = Pin<
    Box<
        dyn Future<
                Output = Result<
                    Option<Vec<crate::static_dependencies::StaticPackageDependencies>>,
                    Error,
                >,
            > + Send
            + 'a,
    >,
>;

/// Watch classification projected from immutable change knowledge.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchSpec {
    /// Manifest file names that define the toolchain's workspace membership
    /// or edges wherever they appear in the repository (outside
    /// [`WatchSpec::ignore_prefixes`]): a change means the package set may
    /// have changed, requiring full rediscovery.
    pub definition_file_names: Vec<String>,
    /// Repo-root-relative unix paths that define the workspace, with the
    /// same rediscovery consequence.
    pub definition_paths: Vec<String>,
    /// Repo-root-relative unix directory prefixes containing the
    /// toolchain's own build byproducts. Events under them are dropped:
    /// they are written by the very tasks a change would re-trigger, and
    /// must not feed back into the watcher even when not gitignored.
    pub ignore_prefixes: Vec<String>,
}

/// Default task behavior supplied by task-contract knowledge.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct TaskDefaults {
    /// Whether task logs and outputs are cacheable.
    pub cache: Option<bool>,
}

/// Platform-aware environment projection for one toolchain's I/O derivation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskIOEnvironment {
    values: std::collections::HashMap<String, String>,
    case_insensitive: bool,
}

impl TaskIOEnvironment {
    pub fn new(values: std::collections::HashMap<String, String>) -> Self {
        Self {
            values,
            case_insensitive: cfg!(windows),
        }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        if self.case_insensitive {
            self.values
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        } else {
            self.values.get(name).map(String::as_str)
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    #[cfg(test)]
    fn case_insensitive(values: std::collections::HashMap<String, String>) -> Self {
        Self {
            values,
            case_insensitive: true,
        }
    }
}

impl Default for TaskIOEnvironment {
    fn default() -> Self {
        Self::new(Default::default())
    }
}

/// Run-scoped inputs that can affect toolchain-derived task I/O.
#[derive(Debug, Clone, Copy)]
pub struct TaskIOContext<'a> {
    pub task_args: Option<&'a [String]>,
    pub environment: &'a TaskIOEnvironment,
}

/// Whether a toolchain can resolve a task's automatic outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DerivedOutputs {
    /// Output paths relative to the package directory. An empty list means the
    /// task has no toolchain-derived outputs.
    Resolved(Vec<String>),
    /// The task produces outputs, but their paths cannot be resolved safely.
    Unavailable,
}

impl Default for DerivedOutputs {
    fn default() -> Self {
        Self::Resolved(Vec::new())
    }
}

/// Whether all toolchain-derived inputs can participate in task hashing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DerivedInputSafety {
    #[default]
    Tracked,
    /// The task can read inputs that Turborepo cannot hash automatically.
    Untracked,
}

/// Hash wiring derived by task-contract knowledge for one task.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DerivedTaskIO {
    /// Extra input globs, relative to the package directory.
    pub input_globs: Vec<String>,
    /// When `Some`, overrides whether the package's own default (git-index
    /// based) file hashing applies to this task.
    pub package_default_inputs: Option<bool>,
    /// Env vars that participate in the task hash.
    pub env: Vec<String>,
    /// Directory prefixes that must not be cached as task outputs.
    pub forbidden_output_prefixes: Vec<String>,
    pub input_safety: DerivedInputSafety,
    /// User-facing explanation when derived inputs or outputs disable implicit
    /// caching.
    pub cache_reason: Option<String>,
    pub outputs: DerivedOutputs,
}

/// Input globs covering the sources of a directory a toolchain task reads
/// besides its own package, such as a local dependency.
///
/// Explicit input globs hash the filesystem (unlike default hashing, which is
/// git-index based), so files written by Git, Turborepo, and JavaScript
/// package managers inside the directory are excluded. Otherwise a
/// dependency's task logs or `node_modules` would change its dependents'
/// hashes.
pub fn directory_source_globs(directory: &str) -> [String; 4] {
    [
        format!("{directory}/**"),
        format!("!{directory}/.git/**"),
        format!("!{directory}/.turbo/**"),
        format!("!{directory}/**/node_modules/**"),
    ]
}

/// The JavaScript contributor: packages discovered from `package.json`
/// manifests.
///
/// Wraps a [`PackageDiscovery`] strategy (local filesystem walk,
/// daemon-backed, or a composition) — the strategy decides *how* manifests
/// are found, the contributor owns *what a JavaScript package is*: it either
/// loads and parses discovered manifests or accepts typed pre-parsed manifests,
/// then attaches the same JavaScript package contract to both paths.
pub struct JavaScriptContributor {
    discovery: CachingPackageDiscovery,
    repo_root: AbsoluteSystemPathBuf,
    known_package_manager: Option<JsPackageManager>,
    resolved_javascript: Option<ResolvedJavaScript>,
    package_json_loader: Arc<dyn PackageJsonLoader>,
    root_package_json: Option<PackageJson>,
    /// Whether discovery reads the lockfile and computes each package's
    /// external versions. Graphs built without external dependencies skip it.
    resolve_external_dependencies: bool,
    /// A caller-supplied lockfile
    /// (`PackageGraphBuilder::with_lockfile`) used instead of reading the
    /// repository's lockfile.
    injected_lockfile: Option<Arc<dyn Lockfile>>,
    /// The lockfile the most recent discovery resolved against.
    ///
    /// Known debt (see module docs): the package graph builder keeps its
    /// remaining lockfile consumers — workspace links and the changed-lockfile
    /// comparison — until JavaScript facts move to one graph view.
    lockfile: std::sync::Mutex<Option<Arc<dyn Lockfile>>>,
    /// The workspace manifests from the most recent discovery, keyed by their
    /// repository-relative path. The package graph builder still classifies the
    /// root manifest's dependencies itself, and that rule needs each
    /// workspace's declared version — documented debt, see the module docs.
    workspace_manifests: std::sync::Mutex<Arc<HashMap<AnchoredSystemPathBuf, PackageJson>>>,
    /// The original manifest text captured with the same discovery, keyed by
    /// repository-relative path, for generation-owned prune planning.
    workspace_manifest_contents: std::sync::Mutex<Arc<HashMap<AnchoredSystemPathBuf, String>>>,
    repo_files: crate::repo_files::RepoFiles,
}

type LockfileRead = Result<Box<dyn Lockfile>, crate::package_manager::Error>;

impl JavaScriptContributor {
    pub fn new(
        discovery: CachingPackageDiscovery,
        repo_root: AbsoluteSystemPathBuf,
        known_package_manager: Option<JsPackageManager>,
        root_package_json: Option<PackageJson>,
    ) -> Self {
        Self {
            discovery,
            repo_root,
            known_package_manager,
            resolved_javascript: None,
            package_json_loader: Arc::new(FileSystemPackageJsonLoader),
            root_package_json,
            resolve_external_dependencies: true,
            injected_lockfile: None,
            lockfile: std::sync::Mutex::new(None),
            workspace_manifests: std::sync::Mutex::new(Arc::default()),
            workspace_manifest_contents: std::sync::Mutex::new(Arc::default()),
            repo_files: crate::repo_files::RepoFiles::new(),
        }
    }

    /// The workspace manifests parsed by the most recent discovery, keyed by
    /// their repository-relative path.
    ///
    /// Known debt (see module docs): the package graph builder classifies the
    /// root manifest's dependencies against the workspace set, which needs each
    /// workspace's declared version to resolve a workspace specifier.
    pub(crate) fn workspace_manifests(&self) -> Arc<HashMap<AnchoredSystemPathBuf, PackageJson>> {
        self.workspace_manifests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn workspace_manifest_contents(
        &self,
    ) -> Arc<HashMap<AnchoredSystemPathBuf, String>> {
        self.workspace_manifest_contents
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn with_repo_files(mut self, repo_files: crate::repo_files::RepoFiles) -> Self {
        self.repo_files = repo_files;
        self
    }

    pub(crate) fn with_resolved_javascript(mut self, resolved: Option<ResolvedJavaScript>) -> Self {
        self.resolved_javascript = resolved;
        self
    }

    pub(crate) fn with_package_json_loader(mut self, loader: Arc<dyn PackageJsonLoader>) -> Self {
        self.package_json_loader = loader;
        self
    }

    /// Use a caller-supplied lockfile instead of reading the repository's.
    pub(crate) fn with_lockfile(mut self, lockfile: Option<Arc<dyn Lockfile>>) -> Self {
        self.injected_lockfile = lockfile;
        self
    }

    /// Whether discovery reads the lockfile and computes each package's
    /// external versions.
    pub(crate) fn with_external_dependencies(mut self, resolve: bool) -> Self {
        self.resolve_external_dependencies = resolve;
        self
    }

    /// The lockfile the most recent discovery resolved against.
    pub(crate) fn lockfile(&self) -> Option<Arc<dyn Lockfile>> {
        self.lockfile
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set_lockfile(&self, lockfile: Option<Arc<dyn Lockfile>>) {
        *self
            .lockfile
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = lockfile;
    }

    /// The repository's JavaScript package manager.
    ///
    /// Known debt (see module docs): dependency splitting and the changed
    /// lockfile comparison in the package graph builder are not yet trait
    /// concerns, so they reach into the JavaScript toolchain directly for this.
    pub async fn package_manager(&self) -> Result<JsPackageManager, discovery::Error> {
        match self.known_package_manager.as_ref() {
            Some(package_manager) => Ok(*package_manager),
            None => Ok(self.discovery.discover_packages().await?.package_manager),
        }
    }

    pub(crate) async fn workspace_root(&self) -> Result<WorkspaceRoot, Error> {
        let package_manager = self.package_manager().await?;
        Ok(WorkspaceRoot::new(
            package_manager.command(),
            self.repo_root.clone(),
        ))
    }

    /// Starts the lockfile read on its own thread so it overlaps package
    /// discovery and manifest parsing, as the graph builder's read did.
    fn start_lockfile_read(&self) -> Option<std::thread::JoinHandle<LockfileRead>> {
        if !self.resolve_external_dependencies || self.injected_lockfile.is_some() {
            return None;
        }
        let package_manager = self.known_package_manager?;
        let root_package_json = self.root_package_json.clone()?;
        let repo_root = self.repo_root.clone();
        let repo_files = self.repo_files.clone();
        let globs = self
            .resolved_javascript
            .as_ref()
            .and_then(ResolvedJavaScript::workspace_globs)
            .cloned();
        std::thread::Builder::new()
            .name("javascript-lockfile".to_string())
            .spawn(move || {
                package_manager.read_lockfile_with_globs(
                    &repo_root,
                    &root_package_json,
                    &repo_files,
                    globs.as_ref(),
                )
            })
            .ok()
    }

    /// The lockfile this observation resolves against: the caller's, the
    /// overlapping read, or a read now that the package manager is known.
    /// `None` when the lockfile could not be read or parsed.
    fn resolve_lockfile(
        &self,
        package_manager: &JsPackageManager,
        pending: Option<std::thread::JoinHandle<LockfileRead>>,
    ) -> Option<Arc<dyn Lockfile>> {
        if !self.resolve_external_dependencies {
            return None;
        }
        if let Some(lockfile) = self.injected_lockfile.clone() {
            return Some(lockfile);
        }
        let read = match pending {
            Some(handle) => turborepo_rayon_compat::block_in_place(|| {
                handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            }),
            None => {
                let root_package_json = self.root_package_json.as_ref()?;
                let globs = self
                    .resolved_javascript
                    .as_ref()
                    .and_then(ResolvedJavaScript::workspace_globs);
                package_manager.read_lockfile_with_globs(
                    &self.repo_root,
                    root_package_json,
                    &self.repo_files,
                    globs,
                )
            }
        };
        match read {
            Ok(lockfile) => Some(Arc::from(lockfile)),
            Err(error) => {
                crate::package_graph::javascript::warn_lockfile_read_error(
                    package_manager,
                    &self.repo_root,
                    error,
                );
                None
            }
        }
    }

    /// Completes one observation: joins the overlapping lockfile read (or
    /// reads now that the package manager is known) and retains the lockfile
    /// for the graph's external-version computation.
    fn finish_observation(
        &self,
        package_manager: &JsPackageManager,
        packages: Vec<DiscoveredPackage>,
        pending_lockfile: Option<std::thread::JoinHandle<LockfileRead>>,
    ) -> DiscoveredPackages {
        let lockfile = self.resolve_lockfile(package_manager, pending_lockfile);
        self.set_lockfile(lockfile);
        let workspace_root = WorkspaceRoot::new(package_manager.command(), self.repo_root.clone());
        DiscoveredPackages::new(packages, vec![workspace_root])
    }

    /// Computes this contributor's external resolution domain: the external
    /// versions each JavaScript package resolves to through the lockfile
    /// discovery read.
    ///
    /// Membership and classified relationships only exist once every
    /// contributor's scopes are known, so the graph asks the contributor for
    /// its domain during assembly rather than during discovery.
    pub(crate) fn external_resolution_domain(
        &self,
        knowledge: &crate::knowledge::RepositoryKnowledge,
        relationships: &crate::knowledge::RelationshipKnowledge,
        package_manager: &JsPackageManager,
    ) -> Result<ExternalResolutionDomain, crate::package_graph::javascript::ResolutionError> {
        let definition_source = AnchoredSystemPathBuf::try_from(package_manager.lockfile_name())
            .map_err(|error| {
                crate::package_graph::javascript::ResolutionError::from(error.to_string())
            })?;
        let lockfile = self.lockfile();
        turborepo_rayon_compat::block_in_place(|| {
            crate::package_graph::javascript::knowledge_resolution_domain(
                &self.repo_root,
                knowledge,
                relationships,
                lockfile.as_deref(),
                definition_source,
            )
        })
    }

    /// Converts parsed manifests into JavaScript packages: each manifest's
    /// dependencies are classified against the discovered workspaces and its
    /// `scripts` become its native tasks.
    fn packages_from_manifests(
        &self,
        package_manager: &JsPackageManager,
        manifests: Vec<(AbsoluteSystemPathBuf, PackageJson, String)>,
    ) -> Vec<DiscoveredPackage> {
        let package_manager = package_manager.with_resolved_nub_lockfile(&self.repo_root);
        let (link_workspace_packages, catalogs) = match &self.resolved_javascript {
            Some(resolved) => {
                let settings = resolved.pnpm_settings();
                (
                    package_manager.link_workspace_packages_resolved(&self.repo_root, settings),
                    package_manager.read_catalogs_resolved(&self.repo_root, settings),
                )
            }
            None => (
                package_manager.link_workspace_packages(&self.repo_root, &self.repo_files),
                package_manager.read_catalogs(&self.repo_root, &self.repo_files),
            ),
        };
        let relative_paths: Vec<AnchoredSystemPathBuf> = manifests
            .iter()
            .map(|(manifest_path, _, _)| {
                AnchoredSystemPathBuf::relative_path_between(&self.repo_root, manifest_path)
            })
            .collect();
        let inputs: Vec<(&AnchoredSystemPath, &PackageJson)> = relative_paths
            .iter()
            .zip(manifests.iter())
            .map(|(path, (_, package_json, _))| (path.as_ref(), package_json))
            .collect();
        let contents: Vec<&str> = manifests
            .iter()
            .map(|(_, _, contents)| contents.as_str())
            .collect();
        self.record_workspace_manifests(&inputs, &contents);
        let classified = classify_manifests(
            &self.repo_root,
            &inputs,
            self.root_package_json.as_ref(),
            link_workspace_packages,
            catalogs.as_ref(),
        );
        manifests
            .into_iter()
            .zip(classified)
            .map(|((manifest_path, descriptor, _), relationships)| {
                let name = descriptor.name.as_ref().map(|name| name.as_inner().clone());
                let name_source = descriptor
                    .name
                    .as_ref()
                    .filter(|source| name.as_deref() == Some(source.as_str()))
                    .map(|source| source.to(()));
                let tasks = crate::native_tasks::observation_from_package_json(
                    name.clone().unwrap_or_default(),
                    &descriptor,
                )
                .tasks;
                let package = DiscoveredPackage::package(name, manifest_path)
                    .with_native_relationships(relationships)
                    .with_native_tasks(tasks)
                    .with_task_contract(crate::task_contracts::ScopeTaskContract::javascript());
                match name_source {
                    Some(name_source) => package.with_name_source(name_source),
                    None => package,
                }
            })
            .collect()
    }

    /// Retains what this discovery read, so graph construction can resolve a
    /// workspace specifier against the workspace's declared version.
    fn record_workspace_manifests(
        &self,
        inputs: &[(&AnchoredSystemPath, &PackageJson)],
        contents: &[&str],
    ) {
        let parsed = inputs
            .iter()
            .map(|(path, package_json)| ((*path).to_owned(), (*package_json).clone()))
            .collect();
        *self
            .workspace_manifests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(parsed);
        let captured = inputs
            .iter()
            .zip(contents)
            .map(|((path, _), contents)| ((*path).to_owned(), (*contents).to_owned()))
            .collect();
        *self
            .workspace_manifest_contents
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(captured);
    }

    /// Converts typed pre-parsed manifests into the same package and workspace
    /// observations as filesystem discovery, including explicit JS contracts.
    pub(crate) async fn discover_preparsed_packages(
        &self,
        package_jsons: std::collections::HashMap<AbsoluteSystemPathBuf, PackageJson>,
    ) -> Result<DiscoveredPackages, Error> {
        let pending_lockfile = self.start_lockfile_read();
        let package_manager = self.package_manager().await?;
        let manifests = package_jsons
            .into_iter()
            .map(|(path, package_json)| {
                let contents = path
                    .read_to_string()
                    .unwrap_or_else(|_| serde_json::to_string(&package_json).unwrap_or_default());
                (path, package_json, contents)
            })
            .collect();
        let packages = turborepo_rayon_compat::block_in_place(|| {
            self.packages_from_manifests(&package_manager, manifests)
        });
        Ok(self.finish_observation(&package_manager, packages, pending_lockfile))
    }
}

#[cfg(windows)]
// Avoid npm.cmd so Windows Ctrl+C reaches npm/node without cmd.exe emitting
// "Terminate batch job (Y/N)?" during graceful shutdown.
fn npm_direct_command(
    package_manager_binary: &std::path::Path,
) -> Option<(std::path::PathBuf, OsString)> {
    if package_manager_binary.file_name()?.to_str()? != "npm.cmd" {
        return None;
    }

    let node_dir = package_manager_binary.parent()?;
    let node = node_dir.join("node.exe");
    let npm_cli = node_dir
        .join("node_modules")
        .join("npm")
        .join("bin")
        .join("npm-cli.js");

    (node.is_file() && npm_cli.is_file()).then(|| (node, npm_cli.into_os_string()))
}

#[cfg(windows)]
fn pnpm_direct_command(
    package_manager_binary: &std::path::Path,
) -> Option<(std::path::PathBuf, Vec<OsString>)> {
    if !package_manager_binary
        .file_name()?
        .to_str()?
        .eq_ignore_ascii_case("pnpm.cmd")
    {
        return None;
    }

    let bin_dir = package_manager_binary.parent()?;
    // npm installs pnpm next to its shim. Prefer the native executable so
    // Ctrl+C does not leave cmd.exe waiting at its batch termination prompt.
    let pnpm_exe = bin_dir.join("node_modules").join("pnpm").join("pnpm.exe");
    // Match the full template to preserve Corepack and custom launcher behavior.
    if pnpm_exe.is_file()
        && std::fs::read_to_string(package_manager_binary).is_ok_and(|shim| {
            shim.lines()
                .eq(include_str!("fixtures/pnpm-native.cmd").lines())
        })
    {
        return Some((pnpm_exe, Vec::new()));
    }

    let node = bin_dir.join("node.exe");
    let pnpm_cli = bin_dir
        .parent()?
        .join("node_modules")
        .join("pnpm")
        .join("bin")
        .join("pnpm.mjs");

    (node.is_file() && pnpm_cli.is_file()).then(|| (node, vec![pnpm_cli.into_os_string()]))
}

/// The program and leading arguments of a `.cmd` file that only forwards its
/// arguments to files, as `turbo setup` writes one for each package manager:
///
/// ```text
/// @"C:\store\trees\<tree>\root\node.exe" "C:\store\trees\<tree>\root\bin\pnpm.mjs" %*
/// ```
///
/// Every word is the quoted absolute path of a file. `None` for every other
/// file, so that cmd.exe still runs whatever this cannot read exactly. A
/// literal argument is never read: task errors print the command, and a
/// private shim can pass a credential.
#[cfg(windows)]
fn forwarded_command(
    package_manager_binary: &std::path::Path,
) -> Option<(std::path::PathBuf, Vec<std::path::PathBuf>)> {
    let extension = package_manager_binary.extension()?.to_str()?;
    if !extension.eq_ignore_ascii_case("cmd") {
        return None;
    }
    let script = std::fs::read_to_string(package_manager_binary).ok()?;
    let line = script.strip_suffix('\n').unwrap_or(&script);
    let line = line.strip_suffix('\r').unwrap_or(line);
    let words = line.strip_prefix("@\"")?.strip_suffix("\" %*")?;
    let mut files = words.split("\" \"").map(|word| {
        let file = std::path::Path::new(word);
        // cmd.exe expands `%` and `!` even between quotes.
        let literal = !word.contains(['"', '%', '!', '\r', '\n']);
        (literal && file.is_absolute() && file.is_file()).then(|| file.to_path_buf())
    });
    let program = files.next()??;
    Some((program, files.collect::<Option<_>>()?))
}

#[cfg(windows)]
pub(crate) fn package_manager_command(
    package_manager: &JsPackageManager,
    package_manager_binary: &std::path::Path,
) -> (OsString, Vec<OsString>) {
    // A managed environment's bin has a forwarder to the package manager, not
    // the package manager's own files.
    let forwarded = forwarded_command(package_manager_binary);
    let (binary, leading) = match &forwarded {
        Some((program, args)) => (program.as_path(), args.as_slice()),
        None => (package_manager_binary, [].as_slice()),
    };

    if leading.is_empty()
        && package_manager.family() == turborepo_package_manager::Family::Npm
        && let Some((node, npm_cli)) = npm_direct_command(binary)
    {
        return (node.into_os_string(), vec![npm_cli]);
    }

    if leading.is_empty()
        && package_manager.family() == turborepo_package_manager::Family::Pnpm
        && let Some((program, args)) = pnpm_direct_command(binary)
    {
        return (program.into_os_string(), args);
    }

    // Like `npm.cmd`, a forwarder would leave cmd.exe at its batch termination
    // prompt after Ctrl+C. An executable that it names runs without cmd.exe.
    let executable = binary
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
    if forwarded.is_some() && executable {
        let leading = leading.iter().map(OsString::from).collect();
        return (binary.as_os_str().to_owned(), leading);
    }

    (package_manager_binary.as_os_str().to_owned(), Vec::new())
}

#[cfg(not(windows))]
pub(crate) fn package_manager_command(
    _package_manager: &JsPackageManager,
    package_manager_binary: &std::path::Path,
) -> (OsString, Vec<OsString>) {
    (package_manager_binary.as_os_str().to_owned(), Vec::new())
}

impl RepositoryContributor for JavaScriptContributor {
    fn id(&self) -> ToolchainId {
        ToolchainId::JAVASCRIPT
    }

    fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
        Box::pin(async move {
            use tracing::Instrument;
            // The lockfile read starts before package discovery so it overlaps
            // discovery and manifest parsing, as the builder's read did.
            let pending_lockfile = self.start_lockfile_read();
            let response = self
                .discovery
                .discover_packages()
                .instrument(tracing::info_span!("workspace_discovery"))
                .await?;
            let package_manager = match self.known_package_manager.as_ref() {
                Some(known) if known.command() != response.package_manager.command() => {
                    return Err(discovery::Error::InvalidResponse(format!(
                        "package manager family `{}` does not match authoritative family `{}`",
                        response.package_manager.command(),
                        known.command()
                    ))
                    .into());
                }
                Some(known) => *known,
                None => response.package_manager,
            };
            // Parse manifests in parallel; manifest parsing dominates discovery
            // time on large repositories. A handful of manifests parse faster on
            // the calling thread than fanned out across the rayon pool, where
            // every woken worker also allocates in its own memory region.
            let packages = {
                let _span = tracing::info_span!("manifest_parse").entered();
                turborepo_rayon_compat::block_in_place(|| {
                    let parse = |workspace: discovery::WorkspaceData| -> Result<_, Error> {
                        let (package_json, _) = workspace.into_paths();
                        let (descriptor, contents) =
                            self.package_json_loader.load_with_contents(&package_json)?;
                        Ok((package_json, descriptor, contents))
                    };
                    let manifests =
                        if response.workspaces.len() < PARALLEL_MANIFEST_PARSE_MIN_WORKSPACES {
                            response
                                .workspaces
                                .into_iter()
                                .map(parse)
                                .collect::<Result<Vec<_>, Error>>()
                        } else {
                            use rayon::prelude::*;
                            response
                                .workspaces
                                .into_par_iter()
                                .map(parse)
                                .collect::<Result<Vec<_>, Error>>()
                        }?;
                    Ok::<_, Error>(self.packages_from_manifests(&package_manager, manifests))
                })?
            };
            Ok(self.finish_observation(&package_manager, packages, pending_lockfile))
        })
    }

    /// JavaScript discovery parses already-located `package.json` manifests
    /// in-process, so its scope inventory is a projection of its full
    /// observation: same scopes, same workspace roots, no subprocesses.
    fn discover_package_scopes(&self) -> DiscoverPackageScopesFuture<'_> {
        Box::pin(async move {
            let output = self.discover_packages().await?;
            Ok(DiscoveredPackageScopes::from_full_observation(
                output.packages(),
                output.workspace_roots(),
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        relationships::{DependencyKind, RelationshipTarget},
        test_support::StaticPackageDiscovery,
    };

    #[test]
    fn test_toolchain_id_is_open() {
        let js = ToolchainId::default();
        assert_eq!(js, ToolchainId::JAVASCRIPT);
        assert_eq!(js.as_str(), "javascript");

        // Any string is a valid id; no closed set to extend.
        let custom = ToolchainId::new("gleam");
        assert_ne!(custom, js);
        assert_eq!(custom.to_string(), "gleam");
        let dynamic = ToolchainId::new(String::from("python-uv"));
        assert_eq!(dynamic.as_str(), "python-uv");
    }

    #[test]
    fn root_dependency_inputs_follow_package_json_scope_declaration() {
        let package_json =
            crate::task_contracts::ScopeTaskContract::empty().with_package_json_scope();
        let native = crate::task_contracts::ScopeTaskContract::empty();
        assert_eq!(
            RootDependencyInputs::for_namespace(false, Some(&package_json)),
            RootDependencyInputs::Inherited
        );
        assert_eq!(
            RootDependencyInputs::for_namespace(false, Some(&native)),
            RootDependencyInputs::NotInherited
        );
        assert_eq!(
            RootDependencyInputs::for_namespace(true, Some(&native)),
            RootDependencyInputs::Inherited
        );
        assert_eq!(
            RootDependencyInputs::for_namespace(false, None),
            RootDependencyInputs::Inherited
        );
    }

    #[test]
    fn pure_native_root_override_uses_repository_context() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let directory = turbopath::AnchoredSystemPath::new("").unwrap();
        let context = crate::package_graph::PackageTaskContext::new_for_test(
            crate::package_graph::PackageName::Root,
            &root,
            directory,
            crate::package_graph::PackageTaskContextKind::Root,
            None,
        );
        let argv = ["./scripts/release".to_string(), "check".to_string()];
        let pass_through = ["--locked".to_string()];

        let command = override_task_command(&context, &argv, Some(&pass_through), None)
            .expect("non-empty root override resolves");

        assert_eq!(command.program, OsString::from("./scripts/release"));
        assert_eq!(
            command.args,
            vec![OsString::from("check"), OsString::from("--locked")]
        );
        assert_eq!(command.cwd, root);
        assert_eq!(command.serial_group, None);
    }

    #[test]
    fn discovered_package_constructor_keeps_one_identity() {
        let path = AbsoluteSystemPathBuf::new(if cfg!(windows) {
            r"C:\repo\package.json"
        } else {
            "/repo/package.json"
        })
        .unwrap();

        let package =
            DiscoveredPackage::package(Some("app".to_string()), path.clone()).into_parts();
        assert_eq!(package.name.as_deref(), Some("app"));
        assert_eq!(package.name_source, None);

        let unnamed = DiscoveredPackage::package(None, path.clone()).into_parts();
        assert_eq!(unnamed.name, None);
        assert_eq!(unnamed.name_source, None);

        let authored_name = Spanned::new("app".to_string())
            .with_range(9..15)
            .with_text(r#"{"name": "app"}"#)
            .with_path("package.json".into());
        let sourced = DiscoveredPackage::package(Some("app".to_string()), path.clone())
            .with_name_source(authored_name.to(()))
            .into_parts();
        assert_eq!(sourced.name.as_deref(), Some("app"));
        assert_eq!(sourced.name_source, Some(authored_name.to(())));

        let aggregate = DiscoveredPackage::aggregate("workspace".to_string(), path).into_parts();
        assert_eq!(aggregate.name.as_deref(), Some("workspace"));
        assert_eq!(aggregate.name_source, None);
        assert_eq!(aggregate.scope_kind, DiscoveredScopeKind::Aggregate);
    }

    #[tokio::test]
    async fn javascript_discovery_reports_only_the_base_canonical_manager_root() {
        let tempdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let package_root = repo_root.join_components(&["packages", "app"]);
        std::fs::create_dir_all(package_root.as_std_path()).unwrap();
        let package_json = package_root.join_component("package.json");
        package_json
            .create_with_contents(r#"{"name":"app"}"#)
            .unwrap();
        let toolchain = JavaScriptContributor::new(
            CachingPackageDiscovery::new(StaticPackageDiscovery::from(
                discovery::DiscoveryResponse {
                    workspaces: vec![discovery::WorkspaceData::new(package_json, None).unwrap()],
                    package_manager: JsPackageManager::pnpm6(),
                },
            )),
            repo_root.clone(),
            None,
            None,
        );

        let discovered = toolchain.discover_packages().await.unwrap();
        assert_eq!(discovered.packages().len(), 1);
        assert_eq!(discovered.workspace_roots().len(), 1);
        assert_eq!(discovered.workspace_roots()[0].kind(), "pnpm");
        assert_eq!(discovered.workspace_roots()[0].path(), repo_root.as_ref());
        let contract = discovered.packages()[0]
            .clone()
            .into_parts()
            .task_contract
            .expect("JavaScript discovery supplies its task contract");
        assert_eq!(contract.toolchain(), Some(&ToolchainId::JAVASCRIPT));
        assert_eq!(
            contract.command_map_argv(&[("javascript".into(), vec!["node".into()])]),
            Some(vec!["node".into()])
        );
    }

    #[tokio::test]
    async fn javascript_discovery_classifies_relationships_and_scripts_into_tasks() {
        let tempdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let app_root = repo_root.join_components(&["packages", "app"]);
        let lib_root = repo_root.join_components(&["packages", "lib"]);
        std::fs::create_dir_all(app_root.as_std_path()).unwrap();
        std::fs::create_dir_all(lib_root.as_std_path()).unwrap();
        let app_json = app_root.join_component("package.json");
        let lib_json = lib_root.join_component("package.json");
        app_json
            .create_with_contents(
                r#"{"name":"app","version":"1.0.0","dependencies":{"lib":"workspace:*","react":"^18.0.0"},"scripts":{"build":"next build"}}"#,
            )
            .unwrap();
        lib_json
            .create_with_contents(r#"{"name":"lib","version":"1.0.0"}"#)
            .unwrap();
        let toolchain = JavaScriptContributor::new(
            CachingPackageDiscovery::new(StaticPackageDiscovery::from(
                discovery::DiscoveryResponse {
                    workspaces: vec![
                        discovery::WorkspaceData::new(app_json, None).unwrap(),
                        discovery::WorkspaceData::new(lib_json, None).unwrap(),
                    ],
                    package_manager: JsPackageManager::pnpm6(),
                },
            )),
            repo_root.clone(),
            None,
            None,
        );

        let discovered = toolchain.discover_packages().await.unwrap();
        let app = discovered
            .packages()
            .iter()
            .find(|package| package.name() == Some("app"))
            .unwrap()
            .clone()
            .into_parts();
        assert_eq!(
            app.native_relationships,
            vec![
                Relationship::internal("lib", DependencyKind::Production),
                Relationship::new(
                    "react",
                    DependencyKind::Production,
                    RelationshipTarget::UnresolvedExternal {
                        name: "react".to_string(),
                        specifier: "^18.0.0".to_string(),
                    },
                ),
            ]
        );
        let tasks = app
            .native_tasks
            .expect("JavaScript discovery supplies native tasks");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].name(), "build");
        assert_eq!(tasks[0].display(), Some("next build"));

        let lib = discovered
            .packages()
            .iter()
            .find(|package| package.name() == Some("lib"))
            .unwrap()
            .clone()
            .into_parts();
        assert!(lib.native_relationships.is_empty());
    }

    #[test]
    fn test_javascript_task_command() {
        let repo_root_buf =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let repo_root = repo_root_buf.as_ref() as &AbsoluteSystemPath;
        let package_directory = turbopath::AnchoredSystemPath::new("apps/web").unwrap();
        let tasks = crate::native_tasks::observation_from_package_json(
            "web",
            &PackageJson::from_value(serde_json::json!({
                "name": "stale-web",
                "scripts": { "build": "next build", "empty": "" }
            }))
            .unwrap(),
        );
        let context = crate::package_graph::PackageTaskContext::new_for_test_with_native_tasks(
            "web".into(),
            repo_root,
            package_directory,
            crate::package_graph::PackageTaskContextKind::Package,
            Some(&ToolchainId::JAVASCRIPT),
            Some(tasks.tasks),
            None,
        );

        let command = crate::native_tasks::resolve_task_command(
            &context,
            context.native_tasks().get("build").expect("build task"),
            Some(&JsPackageManager::npm()),
            which::which("npm").ok().as_deref(),
            None,
            Some(&["--watch".to_string()]),
            None,
        )
        .unwrap()
        .expect("script exists, command resolves");
        // The program is the resolved npm binary (or node.exe on Windows);
        // the invocation shape is what matters.
        assert!(
            command
                .args
                .ends_with(&["run", "build", "--", "--watch"].map(OsString::from)),
            "expected package-manager separator and pass-through args, got {:?}",
            command.args
        );
        assert_eq!(
            command.cwd,
            repo_root.join_components(&["apps", "web"]),
            "command runs in the package directory"
        );
        assert_eq!(command.serial_group, None);

        // Missing and empty scripts are no-ops.
        assert!(!context.native_tasks().defines("lint"));
        assert!(!context.native_tasks().defines("empty"));

        // Display shows the script text itself.
        assert_eq!(
            context
                .native_tasks()
                .get("build")
                .and_then(|task| task.display()),
            Some("next build")
        );
        assert_eq!(
            context
                .native_tasks()
                .get("lint")
                .and_then(|task| task.display()),
            None
        );

        // A `command` override replaces the whole package-manager
        // indirection: argv[0] is the program, nothing is prepended, cwd is
        // the package directory. It also defines tasks no script does, and
        // pass-through args append verbatim.
        let override_argv = vec!["vitest".to_string(), "run".to_string()];
        let cmd = override_task_command(
            &context,
            &override_argv,
            Some(&["--bail".to_string()]),
            None,
        )
        .expect("override defines the task");
        assert_eq!(cmd.program, OsString::from("vitest"));
        assert_eq!(
            cmd.args,
            vec![OsString::from("run"), OsString::from("--bail")]
        );
        assert_eq!(cmd.cwd, repo_root.resolve(package_directory));
        assert_eq!(cmd.serial_group, None);
    }

    #[test]
    fn task_io_environment_supports_windows_casing() {
        let environment = TaskIOEnvironment::case_insensitive(std::collections::HashMap::from([(
            "Cargo_Build_Target".to_string(),
            "x86_64-pc-windows-msvc".to_string(),
        )]));
        assert_eq!(
            environment.get("CARGO_BUILD_TARGET"),
            Some("x86_64-pc-windows-msvc")
        );
    }

    #[cfg(windows)]
    #[test]
    fn npm_cmd_unwraps_to_node_and_npm_cli() {
        let tempdir = tempfile::tempdir().unwrap();
        let npm_cmd = tempdir.path().join("npm.cmd");
        let node = tempdir.path().join("node.exe");
        let npm_cli = tempdir
            .path()
            .join("node_modules")
            .join("npm")
            .join("bin")
            .join("npm-cli.js");

        std::fs::write(&npm_cmd, "").unwrap();
        std::fs::write(&node, "").unwrap();
        std::fs::create_dir_all(npm_cli.parent().unwrap()).unwrap();
        std::fs::write(&npm_cli, "").unwrap();

        let (program, args) = package_manager_command(&JsPackageManager::npm(), &npm_cmd);

        assert_eq!(program, node.into_os_string());
        assert_eq!(args, vec![npm_cli.into_os_string()]);
    }

    #[cfg(windows)]
    #[test]
    fn npm_cmd_falls_back_when_npm_cli_missing() {
        let tempdir = tempfile::tempdir().unwrap();
        let npm_cmd = tempdir.path().join("npm.cmd");
        std::fs::write(&npm_cmd, "").unwrap();

        let (program, args) = package_manager_command(&JsPackageManager::npm(), &npm_cmd);

        assert_eq!(program, npm_cmd.into_os_string());
        assert!(args.is_empty());
    }

    /// A managed environment on Windows: each tool's files in its own
    /// directory, and a `bin` whose `.cmd` files forward to them.
    #[cfg(windows)]
    fn forwarder(
        bin: &std::path::Path,
        name: &str,
        words: &[&std::path::Path],
    ) -> std::path::PathBuf {
        let words: Vec<_> = words
            .iter()
            .map(|word| format!("\"{}\"", word.display()))
            .collect();
        std::fs::create_dir_all(bin).unwrap();
        let forwarder = bin.join(name);
        std::fs::write(&forwarder, format!("@{} %*\r\n", words.join(" "))).unwrap();
        forwarder
    }

    #[cfg(windows)]
    #[test]
    fn a_forwarder_to_npm_cmd_unwraps_to_node_and_npm_cli() {
        let tempdir = tempfile::tempdir().unwrap();
        let tree = tempdir.path().join("trees").join("node").join("root");
        let node = tree.join("node.exe");
        let npm_cli = tree
            .join("node_modules")
            .join("npm")
            .join("bin")
            .join("npm-cli.js");
        std::fs::create_dir_all(npm_cli.parent().unwrap()).unwrap();
        for file in [&tree.join("npm.cmd"), &node, &npm_cli] {
            std::fs::write(file, "").unwrap();
        }
        let bin = tempdir.path().join("envs").join("env").join("bin");
        let npm_cmd = forwarder(&bin, "npm.cmd", &[&tree.join("npm.cmd")]);
        // The environment's `node.exe` is beside the forwarder, and npm's
        // files are not.
        std::fs::write(bin.join("node.exe"), "").unwrap();

        let (program, args) = package_manager_command(&JsPackageManager::npm(), &npm_cmd);

        assert_eq!(program, node.into_os_string());
        assert_eq!(args, vec![npm_cli.into_os_string()]);
    }

    #[cfg(windows)]
    #[test]
    fn a_forwarder_to_an_executable_unwraps_to_its_command() {
        let tempdir = tempfile::tempdir().unwrap();
        let bin = tempdir.path().join("envs").join("env").join("bin");
        let node = tempdir.path().join("trees").join("node").join("node.exe");
        let pnpm_cli = tempdir.path().join("trees").join("pnpm").join("pnpm.mjs");
        let pnpm_exe = tempdir.path().join("trees").join("pnpm").join("pnpm.exe");
        let yarn_js = tempdir.path().join("trees").join("yarn").join("yarn.js");
        for file in [&node, &pnpm_cli, &pnpm_exe, &yarn_js] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "").unwrap();
        }

        // pnpm as a JavaScript entry point on the managed Node.js.
        let pnpm_cmd = forwarder(&bin, "pnpm.cmd", &[&node, &pnpm_cli]);
        let (program, args) = package_manager_command(&JsPackageManager::pnpm(), &pnpm_cmd);
        assert_eq!(program, node.clone().into_os_string());
        assert_eq!(args, vec![pnpm_cli.clone().into_os_string()]);

        // Native pnpm.
        let pnpm_cmd = forwarder(&bin, "pnpm.cmd", &[&pnpm_exe]);
        let (program, args) = package_manager_command(&JsPackageManager::pnpm(), &pnpm_cmd);
        assert_eq!(program, pnpm_exe.into_os_string());
        assert!(args.is_empty());

        // Every package manager, not only the ones with their own shims.
        let yarn_cmd = forwarder(&bin, "yarn.cmd", &[&node, &yarn_js]);
        let (program, args) = package_manager_command(&JsPackageManager::berry(), &yarn_cmd);
        assert_eq!(program, node.into_os_string());
        assert_eq!(args, vec![yarn_js.into_os_string()]);
    }

    #[cfg(windows)]
    #[test]
    fn a_cmd_file_that_does_more_than_forward_runs_as_it_is() {
        let tempdir = tempfile::tempdir().unwrap();
        let node = tempdir.path().join("node.exe");
        std::fs::write(&node, "").unwrap();
        let node = node.display();
        for script in [
            // A literal argument, which could be a credential.
            format!("@\"{node}\" \"--token=secret\" %*\r\n"),
            format!("@\"{node}\" dlx %*\r\n"),
            // A file that does not exist.
            format!("@\"{node}\" \"{node}.missing\" %*\r\n"),
            // cmd.exe would expand a variable.
            "@\"%~dp0\\node.exe\" %*\r\n".to_owned(),
            format!("@\"{node}\" \"%USERPROFILE%\\cli.js\" %*\r\n"),
            // More than one command.
            format!("@\"{node}\" %*\r\n@echo done\r\n"),
            format!("@\"{node}\" & echo done %*\r\n"),
            format!("@\"{node}\" > log.txt %*\r\n"),
            // Arguments that it does not pass on.
            format!("@\"{node}\"\r\n"),
            // A program that cmd.exe would find on PATH.
            "@\"node.exe\" %*\r\n".to_owned(),
            "@node.exe %*\r\n".to_owned(),
        ] {
            let yarn_cmd = tempdir.path().join("yarn.cmd");
            std::fs::write(&yarn_cmd, &script).unwrap();

            let (program, args) = package_manager_command(&JsPackageManager::berry(), &yarn_cmd);

            assert_eq!(program, yarn_cmd.into_os_string(), "{script}");
            assert!(args.is_empty(), "{script}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn pnpm_cmd_unwraps_global_virtual_store_shim() {
        let tempdir = tempfile::tempdir().unwrap();
        let slot = tempdir
            .path()
            .join("First Last")
            .join("store")
            .join("links");
        let bin_dir = slot.join("bin");
        let pnpm_cmd = bin_dir.join("pnpm.CMD");
        let node = bin_dir.join("node.exe");
        let pnpm_cli = slot
            .join("node_modules")
            .join("pnpm")
            .join("bin")
            .join("pnpm.mjs");

        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::write(&pnpm_cmd, "").unwrap();
        std::fs::write(&node, "").unwrap();
        std::fs::create_dir_all(pnpm_cli.parent().unwrap()).unwrap();
        std::fs::write(&pnpm_cli, "").unwrap();

        let (program, args) = package_manager_command(&JsPackageManager::pnpm(), &pnpm_cmd);

        assert_eq!(program, node.into_os_string());
        assert_eq!(args, vec![pnpm_cli.into_os_string()]);
    }

    #[cfg(windows)]
    #[test]
    fn pnpm_cmd_unwraps_npm_installation() {
        for (package_manager, shim_name, with_node, line_ending) in [
            (JsPackageManager::pnpm(), "pnpm.cmd", false, "\n"),
            (JsPackageManager::pnpm6(), "pnpm.CMD", true, "\r\n"),
            (JsPackageManager::pnpm9(), "pnpm.cmd", true, "\n"),
            (JsPackageManager::pnpm(), "pnpm.CMD", false, "\r\n"),
        ] {
            let tempdir = tempfile::tempdir().unwrap();
            let prefix = tempdir.path().join("First Last");
            let pnpm_cmd = prefix.join(shim_name);
            let pnpm_exe = prefix.join("node_modules").join("pnpm").join("pnpm.exe");
            std::fs::create_dir_all(pnpm_exe.parent().unwrap()).unwrap();
            // Generated by npm's cmd-shim 7.0.0 for pnpm.exe.
            let shim = include_str!("fixtures/pnpm-native.cmd")
                .replace("\r\n", "\n")
                .replace('\n', line_ending);
            std::fs::write(&pnpm_cmd, shim).unwrap();
            std::fs::write(&pnpm_exe, "").unwrap();
            if with_node {
                std::fs::write(prefix.join("node.exe"), "").unwrap();
            }

            let (program, args) = package_manager_command(&package_manager, &pnpm_cmd);

            assert_eq!(program, pnpm_exe.into_os_string());
            assert!(args.is_empty());
        }
    }

    #[cfg(windows)]
    #[test]
    fn pnpm_cmd_preserves_other_launchers_with_adjacent_executable() {
        let npm_shim = include_str!("fixtures/pnpm-native.cmd");
        for shim in [
            include_str!("fixtures/pnpm-corepack.cmd").to_string(),
            format!("{npm_shim}\necho additional behavior\n"),
            npm_shim.replace("SET dp0=%~dp0", "SET dp0=C:\\other"),
            npm_shim.replace("pnpm.exe", "another.exe"),
            "@echo off\nrem node_modules\\pnpm\\pnpm.exe\ncustom-launcher %*\n".to_string(),
        ] {
            let tempdir = tempfile::tempdir().unwrap();
            let pnpm_cmd = tempdir.path().join("pnpm.cmd");
            let pnpm_exe = tempdir
                .path()
                .join("node_modules")
                .join("pnpm")
                .join("pnpm.exe");
            std::fs::create_dir_all(pnpm_exe.parent().unwrap()).unwrap();
            std::fs::write(&pnpm_cmd, shim).unwrap();
            std::fs::write(&pnpm_exe, "").unwrap();

            let (program, args) = package_manager_command(&JsPackageManager::pnpm(), &pnpm_cmd);

            assert_eq!(program, pnpm_cmd.into_os_string());
            assert!(args.is_empty());
        }
    }

    #[cfg(windows)]
    #[test]
    fn pnpm_cmd_falls_back_when_native_shim_cannot_be_read() {
        for unreadable in ["missing", "directory", "invalid utf8"] {
            let tempdir = tempfile::tempdir().unwrap();
            let pnpm_cmd = tempdir.path().join("pnpm.cmd");
            let pnpm_exe = tempdir
                .path()
                .join("node_modules")
                .join("pnpm")
                .join("pnpm.exe");
            std::fs::create_dir_all(pnpm_exe.parent().unwrap()).unwrap();
            std::fs::write(&pnpm_exe, "").unwrap();
            match unreadable {
                "directory" => std::fs::create_dir(&pnpm_cmd).unwrap(),
                "invalid utf8" => std::fs::write(&pnpm_cmd, [0xff]).unwrap(),
                _ => {}
            }
            assert!(std::fs::read_to_string(&pnpm_cmd).is_err());

            let (program, args) = package_manager_command(&JsPackageManager::pnpm(), &pnpm_cmd);

            assert_eq!(program, pnpm_cmd.into_os_string());
            assert!(args.is_empty());
        }
    }

    #[cfg(windows)]
    #[test]
    fn pnpm_cmd_falls_back_when_npm_executable_is_a_directory() {
        let tempdir = tempfile::tempdir().unwrap();
        let pnpm_cmd = tempdir.path().join("pnpm.cmd");
        let pnpm_exe = tempdir
            .path()
            .join("node_modules")
            .join("pnpm")
            .join("pnpm.exe");
        std::fs::write(&pnpm_cmd, include_str!("fixtures/pnpm-native.cmd")).unwrap();
        std::fs::create_dir_all(&pnpm_exe).unwrap();

        let (program, args) = package_manager_command(&JsPackageManager::pnpm(), &pnpm_cmd);

        assert_eq!(program, pnpm_cmd.into_os_string());
        assert!(args.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn pnpm_cmd_falls_back_for_other_installation_layouts() {
        let tempdir = tempfile::tempdir().unwrap();
        let pnpm_cmd = tempdir.path().join("pnpm.cmd");
        std::fs::write(&pnpm_cmd, "").unwrap();

        let (program, args) = package_manager_command(&JsPackageManager::pnpm(), &pnpm_cmd);

        assert_eq!(program, pnpm_cmd.into_os_string());
        assert!(args.is_empty());
    }

    #[test]
    fn probe_env_var_os_prefers_managed_overrides() {
        let empty = ProbeEnv::default();
        assert!(empty.is_empty());
        assert!(empty.path().is_none());
        assert!(empty.trusted_bin().is_none());

        let env = ProbeEnv::from_managed_overrides([
            ("CARGO_HOME".to_string(), "/managed/cargo".to_string()),
            ("RUSTUP_TOOLCHAIN".to_string(), "1.99.0-host".to_string()),
        ]);
        assert!(!env.is_empty());
        assert_eq!(
            env.var_os("CARGO_HOME").as_deref(),
            Some(std::ffi::OsStr::new("/managed/cargo"))
        );
        assert_eq!(
            env.var_os("RUSTUP_TOOLCHAIN").as_deref(),
            Some(std::ffi::OsStr::new("1.99.0-host"))
        );
        assert_ne!(
            std::env::var_os("CARGO_HOME").as_deref(),
            Some(std::ffi::OsStr::new("/managed/cargo"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn probe_env_resolves_managed_path_and_passes_vars_without_mutating_process_env() {
        use std::os::unix::fs::PermissionsExt;

        let tempdir = tempfile::tempdir().unwrap();
        let managed_bin = tempdir.path().join("managed-bin");
        std::fs::create_dir(&managed_bin).unwrap();
        let probe = managed_bin.join("probe-tool");
        std::fs::write(
            &probe,
            "#!/bin/sh\nprintf '%s|%s\\n' \"$0\" \"$MANAGED_PROBE_SENTINEL\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let path = std::env::join_paths([
            managed_bin.as_path(),
            Path::new("/usr/bin"),
            Path::new("/bin"),
        ])
        .unwrap()
        .into_string()
        .unwrap();
        let env = ProbeEnv::from_managed_overrides([
            ("PATH".to_string(), path),
            ("MANAGED_PROBE_SENTINEL".to_string(), "ok-42".to_string()),
        ]);

        assert_eq!(env.trusted_bin(), Some(managed_bin.as_path()));
        assert_eq!(env.which("probe-tool", tempdir.path()).unwrap(), probe);
        assert!(std::env::var_os("MANAGED_PROBE_SENTINEL").is_none());

        let output = env.command("probe-tool", tempdir.path()).output().unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(stdout.trim(), format!("{}|ok-42", probe.display()));
        assert!(std::env::var_os("MANAGED_PROBE_SENTINEL").is_none());

        let empty_dir = tempdir.path().join("empty-bin");
        std::fs::create_dir(&empty_dir).unwrap();
        let restricted = ProbeEnv::from_managed_overrides([(
            "PATH".to_string(),
            empty_dir.to_string_lossy().into_owned(),
        )]);
        let err = restricted
            .command("sh", tempdir.path())
            .output()
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }
}
