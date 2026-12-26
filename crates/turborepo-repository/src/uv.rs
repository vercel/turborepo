//! The uv toolchain: Python packages as Turborepo packages.
//!
//! Turborepo does not replace uv — uv owns resolution, environments, and
//! installation. Turborepo's job is orchestration: decide *which* packages
//! are in scope and *whether* anything changed, then hand the work to uv
//! and get out of the way. uv is the only supported Python package manager.
//!
//! Discovery parses the root `pyproject.toml`'s `[tool.uv.workspace]` table
//! in-process: member globs are expanded against the filesystem and each
//! member's `pyproject.toml` is parsed for its identity, task configuration,
//! and internal relationships. Exact external resolution comes from
//! `uv workspace metadata --frozen --offline`, avoiding direct interpretation
//! of uv's unstable lockfile schema. Discovery also probes uv and its selected
//! Python interpreter so command tasks can be cached safely.
//!
//! Buildable packages register `build` (`uv build --package=<name>`), and all
//! packages register `format` and `check`. A synthetic package
//! anchored at the root `pyproject.toml` and depending on every member
//! represents the workspace itself; it registers workspace-wide versions of the
//! same quality tasks. A root pytest declaration registers one workspace-wide
//! `test` task, while a member pytest declaration registers `test` only for
//! that member. Every other task comes from normal task definitions (via the
//! `command` map's `python` key). The
//! workspace package's name is declared by the user in the root manifest —
//! using Turborepo with Python requires naming the workspace:
//!
//! ```toml
//! [tool.turbo]
//! name = "acme"
//! ```
//!
//! External dependencies hash from uv's workspace metadata per member (see
//! [`external_closures`]), scoped to each member's transitive closure, so a
//! dependency bump only invalidates the packages that depend on it. Resolved
//! uv and Python identities participate in every Python package hash.
//!
//! Support is experimental and gated behind
//! `futureFlags.experimentalPythonWorkspaces`.
#![allow(clippy::disallowed_methods)]

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
    process::Command,
    sync::Arc,
};

use serde::Deserialize;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf, MAX_CONFIG_FILE_BYTES,
};

use crate::{
    change_knowledge::ChangeObservation,
    external_resolution::{
        ExternalPackageIdentity, ExternalResolutionData, ExternalResolutionDomain,
        ExternalResolutionDomainId, PackageResolution, PackageResolutionChange,
        ResolutionCompleteness,
    },
    package_graph::ChangedPackagesError,
    prune_knowledge::{
        PruneDomain, PruneDomainId, PruneFile, PruneFileTarget, PruneOptions, PrunePlan,
    },
    relationships::{DependencyKind, Relationship},
    resolution_diff::{ResolutionDiff, ResolutionDiffContext},
    task_contracts::{
        DependencySourceInputs, PrunePackageMode, ScopeTaskContract, TaskContract,
        TaskEntrypointDomain, TaskEnvironmentDomain, TaskEnvironmentRequirement,
    },
    toolchain::{
        self, DiscoverPackageScopesFuture, DiscoverPackagesFuture, DiscoveredPackage,
        DiscoveredPackageScope, DiscoveredPackageScopes, DiscoveredPackages, ProbeEnv,
        RepositoryContributor, ToolchainId, WorkspaceRoot,
    },
};

/// The conventional file name for a Python project manifest.
pub const PYPROJECT_TOML: &str = "pyproject.toml";

/// The conventional file name for a uv lockfile.
pub const UV_LOCK: &str = "uv.lock";

/// External resolution domain for uv lockfile data.
pub static RESOLUTION_DOMAIN: ExternalResolutionDomainId =
    ExternalResolutionDomainId::from_static("python");

/// Native prune domain for Python (uv) workspaces.
pub static PRUNE_DOMAIN: PruneDomainId = PruneDomainId::from_static("python");

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("failed to read {path}: {source}")]
    ManifestRead {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("failed to parse {path}: {source}")]
    ManifestParse {
        path: String,
        #[source]
        source: Box<toml::de::Error>,
    },
    #[error("failed to parse root pyproject.toml: {0}")]
    ManifestEdit(#[from] Box<toml_edit::TomlError>),
    #[error(transparent)]
    WorkspaceGlob(#[from] crate::workspaces::Error),
    #[error("invalid [tool.uv.workspace] exclude pattern {pattern:?}: {source}")]
    InvalidExclude {
        pattern: String,
        #[source]
        source: glob::PatternError,
    },
    #[error("uv workspace member at {0} has no [project].name")]
    MissingMemberName(String),
    #[error("root pyproject.toml has no [tool.uv.workspace] table")]
    NotAWorkspace,
    #[error(
        "The uv workspace has no name.\n\nTurborepo needs a name for the workspace's tasks \
         (`<name>#check`), filters (`--filter=<name>`), and configuration. Add one to the root \
         pyproject.toml:\n\n    [tool.turbo]\n    name = \"my-workspace\""
    )]
    MissingWorkspaceName,
    #[error(
        "invalid uv workspace name {name:?}: {reason}. Set a valid name in the root \
         pyproject.toml under `[tool.turbo] name`."
    )]
    InvalidWorkspaceName { name: String, reason: String },
    #[error(
        "the uv workspace name {name:?} collides with the package of the same name at {dir}. Pick \
         a different `[tool.turbo] name`."
    )]
    WorkspaceNameCollision { name: String, dir: String },
    #[error(
        "uv workspace members {first} and {second} share the normalized package name {name:?}. \
         Rename one of them."
    )]
    DuplicateMemberName {
        name: String,
        first: String,
        second: String,
    },
    #[error("uv.lock is required for Python workspaces. Run `uv lock` and commit the result.")]
    MissingLockfile,
    #[error("failed to read uv.lock: {0}")]
    LockfileRead(#[source] io::Error),
    #[error("failed to run `uv workspace metadata --frozen`: {0}")]
    MetadataSpawn(#[source] io::Error),
    #[error("`uv workspace metadata --frozen` failed: {0}")]
    MetadataCommand(String),
    #[error("failed to parse `uv workspace metadata` output: {0}")]
    MetadataParse(#[source] serde_json::Error),
    #[error("uv workspace metadata references unknown resolution node {0:?}")]
    UnknownMetadataNode(String),
    #[error(
        "uv workspace metadata contains reachable local dependency {0:?}, but only uv workspace \
         members are supported. Add it to [tool.uv.workspace] or replace it with a non-local \
         source."
    )]
    UnsupportedLocalMetadataNode(String),
    #[error(
        "{manifest} declares local path source {path:?} for {dependency:?}, but only uv workspace \
         members are supported. Add it to [tool.uv.workspace] or replace it with a non-local \
         source."
    )]
    UnsupportedLocalPathSource {
        manifest: String,
        dependency: String,
        path: String,
    },
    #[error(transparent)]
    Lockfile(#[from] turborepo_lockfiles::UvLockError),
    #[error("uv workspace member manifest has no parent directory: {0}")]
    InvalidMemberManifestPath(String),
    #[error("uv workspace metadata returned member path outside the repository: {0}")]
    MetadataMemberOutsideRepository(String),
    #[error("uv dependency resolution is unavailable: {0}")]
    ResolutionUnavailable(String),
    #[error(transparent)]
    ResolutionPath(#[from] turbopath::PathError),
}

/// Normalize a Python package name per PEP 503: lowercase, with runs of
/// `-`, `_`, and `.` collapsed to a single `-`. uv.lock entries and
/// distribution file names use the normalized form; manifests may use any
/// spelling, so every name comparison must normalize first.
pub fn normalize_name(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    let mut last_was_separator = false;
    for char in name.chars() {
        if matches!(char, '-' | '_' | '.') {
            last_was_separator = true;
        } else {
            if last_was_separator && !normalized.is_empty() {
                normalized.push('-');
            }
            last_was_separator = false;
            normalized.push(char.to_ascii_lowercase());
        }
    }
    normalized
}

/// The distribution-name form of a normalized package name: `-` becomes
/// `_`, matching the file names `uv build` writes to the dist directory
/// (PEP 625 / the wheel file name convention).
fn dist_name(normalized_name: &str) -> String {
    normalized_name.replace('-', "_")
}

/// Extract the package name from a PEP 508 dependency string: the leading
/// identifier before any extras (`[...]`), version specifier, URL (`@`),
/// or environment marker (`;`). Returns `None` for strings that do not
/// start with a valid name.
fn pep508_name(dependency: &str) -> Option<&str> {
    let dependency = dependency.trim_start();
    let end = dependency
        .find(|char: char| !(char.is_ascii_alphanumeric() || matches!(char, '-' | '_' | '.')))
        .unwrap_or(dependency.len());
    (end > 0).then(|| &dependency[..end])
}

/// Whether `name` is a valid uv workspace name for our purposes. The name
/// becomes a package name — it appears in task keys (`<name>#check`) and
/// `--filter` expressions — so it follows the same shape rules as package
/// names.
pub fn is_valid_workspace_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

// ---------------------------------------------------------------------------
// pyproject.toml parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct PyProjectManifest {
    project: Option<ProjectTable>,
    #[serde(rename = "build-system")]
    build_system: Option<BuildSystemTable>,
    #[serde(default, rename = "dependency-groups")]
    dependency_groups: BTreeMap<String, toml::Value>,
    tool: Option<ToolTable>,
}

#[derive(Debug, Default, Deserialize)]
struct BuildSystemTable {
    #[serde(default)]
    requires: Vec<String>,
    #[serde(rename = "build-backend")]
    build_backend: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ProjectTable {
    name: Option<String>,
    #[serde(default)]
    dependencies: Vec<String>,
    #[serde(default, rename = "optional-dependencies")]
    optional_dependencies: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
struct ToolTable {
    uv: Option<UvToolTable>,
    turbo: Option<TurboToolTable>,
}

#[derive(Debug, Default, Deserialize)]
struct UvToolTable {
    workspace: Option<UvWorkspaceTable>,
    #[serde(default)]
    sources: BTreeMap<String, toml::Value>,
    #[serde(default, rename = "dev-dependencies")]
    dev_dependencies: Vec<String>,
    #[serde(default, rename = "default-groups")]
    default_groups: Option<toml::Value>,
    package: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct UvWorkspaceTable {
    #[serde(default)]
    members: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct TurboToolTable {
    name: Option<toml::Value>,
}

/// Recognize a uv workspace using the native root-manifest parser only.
/// Member expansion, workspace naming, and toolchain discovery stay lazy.
pub(crate) fn is_workspace_root(dir: &AbsoluteSystemPath) -> Result<bool, Error> {
    Ok(
        PyProjectManifest::load(&dir.join_component(PYPROJECT_TOML))?
            .is_some_and(|manifest| manifest.has_workspace()),
    )
}

impl PyProjectManifest {
    fn load(path: &AbsoluteSystemPath) -> Result<Option<Self>, Error> {
        let contents = match path.read_to_string_bounded(MAX_CONFIG_FILE_BYTES) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(Error::ManifestRead {
                    path: path.to_string(),
                    source,
                });
            }
        };
        toml::from_str(&contents)
            .map(Some)
            .map_err(|source| Error::ManifestParse {
                path: path.to_string(),
                source: Box::new(source),
            })
    }

    fn has_workspace(&self) -> bool {
        self.tool
            .as_ref()
            .and_then(|tool| tool.uv.as_ref())
            .and_then(|uv| uv.workspace.as_ref())
            .is_some()
    }

    fn uv(&self) -> Option<&UvToolTable> {
        self.tool.as_ref()?.uv.as_ref()
    }

    fn project_name(&self) -> Option<&str> {
        self.project.as_ref()?.name.as_deref()
    }

    fn workspace(&self) -> Option<&UvWorkspaceTable> {
        self.uv()?.workspace.as_ref()
    }

    /// The package's `[tool.uv.sources]` override, if any, as a three-state
    /// fact: `Some(true)` targets the workspace, `Some(false)` is any other
    /// override (index, git, url, path), and `None` means no override was
    /// declared.
    ///
    /// The distinction matters: a member override such as
    /// `lib = { index = "pypi" }` must not fall through to a root
    /// `lib = { workspace = true }` and be misread as an internal edge.
    fn source_override(&self, package: &str) -> Option<bool> {
        let source = self.source(package)?;
        Some(
            source
                .as_table()
                .and_then(|table| table.get("workspace"))
                .and_then(toml::Value::as_bool)
                .unwrap_or(false),
        )
    }

    /// The raw `[tool.uv.sources]` entry for a normalized package name.
    fn source(&self, package: &str) -> Option<&toml::Value> {
        self.uv()?
            .sources
            .iter()
            .find_map(|(name, source)| (normalize_name(name) == package).then_some(source))
    }

    fn is_buildable(&self) -> bool {
        self.build_system.is_some() || self.uv().and_then(|uv| uv.package) == Some(true)
    }

    fn bundled_uv_build_requirement(&self) -> Option<&str> {
        let build_system = self.build_system.as_ref()?;
        (build_system.build_backend.as_deref() == Some("uv_build")
            && build_system.requires.len() == 1
            && normalize_name(pep508_name(&build_system.requires[0])?) == "uv-build")
            .then(|| build_system.requires[0].as_str())
    }

    /// All declared dependency strings, tagged with their semantic role.
    /// PEP 735 dependency groups can nest `{ include-group = "…" }` tables;
    /// only the string entries carry package names, and every group is
    /// walked, so includes add nothing.
    fn dependencies_with_kind(&self) -> impl Iterator<Item = (&str, DependencyKind)> {
        let project = self.project.as_ref();
        let dependencies = project
            .map(|project| project.dependencies.as_slice())
            .unwrap_or_default()
            .iter()
            .map(|dependency| (dependency.as_str(), DependencyKind::Production));
        let optional = project
            .map(|project| &project.optional_dependencies)
            .into_iter()
            .flatten()
            .flat_map(|(_, dependencies)| dependencies)
            .map(|dependency| (dependency.as_str(), DependencyKind::Optional));
        let groups = self
            .dependency_groups
            .values()
            .filter_map(toml::Value::as_array)
            .flatten()
            .filter_map(toml::Value::as_str)
            .map(|dependency| (dependency, DependencyKind::Development));
        let legacy_dev = self
            .uv()
            .into_iter()
            .flat_map(|uv| &uv.dev_dependencies)
            .map(|dependency| (dependency.as_str(), DependencyKind::Development));
        dependencies.chain(optional).chain(groups).chain(legacy_dev)
    }

    fn tool_declarations(&self, owner: DeclarationOwner) -> ToolDeclarations {
        let mut declarations = ToolDeclarations::default();
        for dependency in self
            .project
            .as_ref()
            .map(|project| project.dependencies.as_slice())
            .unwrap_or_default()
        {
            if let Some(tool) = PythonTool::from_dependency(dependency) {
                declarations.insert(tool, owner, None);
            }
        }

        let default_groups = self.default_dependency_groups();
        for dependency in self.uv().into_iter().flat_map(|uv| &uv.dev_dependencies) {
            if let Some(tool) = PythonTool::from_dependency(dependency) {
                declarations.insert(
                    tool,
                    owner,
                    Some(DependencyGroup {
                        name: "dev".to_string(),
                        is_default: default_groups.contains("dev"),
                    }),
                );
            }
        }

        let group_tools = self.dependency_group_tools();
        for group in self.dependency_groups.keys() {
            let declaration_group = DependencyGroup {
                name: group.clone(),
                is_default: default_groups.contains(group),
            };
            for tool in group_tools.get(group.as_str()).into_iter().flatten() {
                declarations.insert(*tool, owner, Some(declaration_group.clone()));
            }
        }
        declarations
    }

    /// The tools each dependency group declares, following `include-group`
    /// entries into the groups they include. Every group is resolved once and
    /// inherited whole, so a contributor-controlled include graph that reaches
    /// one subgroup by many paths costs its edges rather than one walk per path
    /// through it.
    fn dependency_group_tools(&self) -> HashMap<&str, HashSet<PythonTool>> {
        let mut tools: HashMap<&str, HashSet<PythonTool>> =
            HashMap::with_capacity(self.dependency_groups.len());
        let mut includers: HashMap<&str, Vec<&str>> = HashMap::new();
        for (group, value) in &self.dependency_groups {
            let declared = tools.entry(group.as_str()).or_default();
            for entry in value.as_array().into_iter().flatten() {
                if let Some(dependency) = entry.as_str() {
                    if let Some(tool) = PythonTool::from_dependency(dependency) {
                        declared.insert(tool);
                    }
                } else if let Some(included) = entry
                    .as_table()
                    .and_then(|table| table.get("include-group"))
                    .and_then(toml::Value::as_str)
                {
                    includers.entry(included).or_default().push(group.as_str());
                }
            }
        }

        // A group's declarations only ever grow, and the set of tools is small
        // and fixed, so handing each growth to the groups that include it
        // settles every group, cycles included, in work bounded by the edges.
        let mut pending: Vec<&str> = self.dependency_groups.keys().map(String::as_str).collect();
        while let Some(group) = pending.pop() {
            let Some(inherited) = tools.get(group).cloned() else {
                continue;
            };
            if inherited.is_empty() {
                continue;
            }
            for &includer in includers.get(group).into_iter().flatten() {
                let declared = tools.entry(includer).or_default();
                let mut grew = false;
                for tool in &inherited {
                    grew |= declared.insert(*tool);
                }
                if grew {
                    pending.push(includer);
                }
            }
        }
        tools
    }

    fn default_dependency_groups(&self) -> HashSet<String> {
        match self.uv().and_then(|uv| uv.default_groups.as_ref()) {
            Some(toml::Value::String(value)) if value == "all" => self
                .dependency_groups
                .keys()
                .cloned()
                .chain(std::iter::once("dev".to_string()))
                .collect(),
            Some(toml::Value::Array(values)) => values
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_string)
                .collect(),
            _ => HashSet::from(["dev".to_string()]),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum PythonTool {
    Ruff,
    Black,
    Mypy,
    Ty,
    Pyright,
    Pytest,
}

impl PythonTool {
    fn name(self) -> &'static str {
        match self {
            Self::Ruff => "ruff",
            Self::Black => "black",
            Self::Mypy => "mypy",
            Self::Ty => "ty",
            Self::Pyright => "pyright",
            Self::Pytest => "pytest",
        }
    }

    fn from_dependency(dependency: &str) -> Option<Self> {
        if dependency.contains(';') {
            return None;
        }
        match normalize_name(pep508_name(dependency)?).as_str() {
            "ruff" => Some(Self::Ruff),
            "black" => Some(Self::Black),
            "mypy" => Some(Self::Mypy),
            "ty" => Some(Self::Ty),
            "pyright" => Some(Self::Pyright),
            "pytest" => Some(Self::Pytest),
            _ => None,
        }
    }

    fn supports_role(self, role: ToolRole) -> bool {
        match self {
            Self::Ruff => matches!(role, ToolRole::Lint | ToolRole::Format),
            Self::Black => role == ToolRole::Format,
            Self::Mypy | Self::Ty | Self::Pyright => role == ToolRole::Check,
            Self::Pytest => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolRole {
    Lint,
    Format,
    Check,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeclarationOwner {
    Root,
    Member,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DependencyGroup {
    name: String,
    is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolDeclaration {
    owner: DeclarationOwner,
    group: Option<DependencyGroup>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ToolDeclarations(BTreeMap<PythonTool, ToolDeclaration>);

impl ToolDeclarations {
    fn insert(
        &mut self,
        tool: PythonTool,
        owner: DeclarationOwner,
        group: Option<DependencyGroup>,
    ) {
        let rank = |group: &Option<DependencyGroup>| match group {
            None => (0, String::new()),
            Some(group) if group.is_default => (1, group.name.clone()),
            Some(group) => (2, group.name.clone()),
        };
        match self.0.entry(tool) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(ToolDeclaration { owner, group });
            }
            std::collections::btree_map::Entry::Occupied(mut entry)
                if rank(&group) < rank(&entry.get().group) =>
            {
                entry.insert(ToolDeclaration { owner, group });
            }
            std::collections::btree_map::Entry::Occupied(_) => {}
        }
    }

    fn for_role(&self, role: ToolRole) -> Self {
        Self(
            self.0
                .iter()
                .filter(|(tool, _)| tool.supports_role(role))
                .map(|(tool, declaration)| (*tool, declaration.clone()))
                .collect(),
        )
    }

    fn execution(&self, tool: PythonTool) -> Option<ToolExecution> {
        let declaration = self.0.get(&tool)?;
        Some(ToolExecution {
            owner: match declaration.owner {
                DeclarationOwner::Root => ExecutionOwner::Root,
                DeclarationOwner::Member => ExecutionOwner::Member,
            },
            group: declaration.group.clone(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExecutionOwner {
    Root,
    Member,
    AllMembers,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolExecution {
    owner: ExecutionOwner,
    group: Option<DependencyGroup>,
}

impl ToolExecution {
    fn activation_group(&self) -> Option<&str> {
        self.group
            .as_ref()
            .filter(|group| !group.is_default)
            .map(|group| group.name.as_str())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct QualityPlan {
    lint: BTreeMap<PythonTool, ToolExecution>,
    format: BTreeMap<PythonTool, ToolExecution>,
    check: BTreeMap<PythonTool, ToolExecution>,
    lint_homogeneous: bool,
    format_homogeneous: bool,
    check_homogeneous: bool,
}

impl QualityPlan {
    fn effective(root: &ToolDeclarations, member: &ToolDeclarations) -> Self {
        let role = |role| {
            let member = member.for_role(role);
            let declarations = if member.0.is_empty() {
                root.for_role(role)
            } else {
                member
            };
            declarations
                .0
                .into_iter()
                .map(|(tool, declaration)| {
                    let owner = match declaration.owner {
                        DeclarationOwner::Root => ExecutionOwner::Root,
                        DeclarationOwner::Member => ExecutionOwner::Member,
                    };
                    (
                        tool,
                        ToolExecution {
                            owner,
                            group: declaration.group,
                        },
                    )
                })
                .collect()
        };
        Self {
            lint: role(ToolRole::Lint),
            format: role(ToolRole::Format),
            check: role(ToolRole::Check),
            lint_homogeneous: true,
            format_homogeneous: true,
            check_homogeneous: true,
        }
    }

    fn homogeneous(plans: &[Self]) -> Self {
        let merge = |select: fn(&Self) -> &BTreeMap<PythonTool, ToolExecution>| {
            let Some(first) = plans.first().map(select) else {
                return (false, BTreeMap::new());
            };
            if !plans
                .iter()
                .all(|plan| select(plan).keys().eq(first.keys()))
            {
                return (false, BTreeMap::new());
            }

            let mut tools = BTreeMap::new();
            for (tool, execution) in first {
                let executions: Vec<_> = plans.iter().map(|plan| &select(plan)[tool]).collect();
                let owner = if executions.iter().all(|candidate| {
                    candidate.owner == ExecutionOwner::Root
                        && candidate.activation_group() == execution.activation_group()
                }) {
                    ExecutionOwner::Root
                } else if executions.iter().all(|candidate| {
                    candidate.owner == ExecutionOwner::Member
                        && candidate.activation_group() == execution.activation_group()
                }) {
                    ExecutionOwner::AllMembers
                } else {
                    return (false, BTreeMap::new());
                };
                tools.insert(
                    *tool,
                    ToolExecution {
                        owner,
                        group: execution
                            .group
                            .as_ref()
                            .filter(|group| !group.is_default)
                            .cloned(),
                    },
                );
            }
            (true, tools)
        };
        let (lint_homogeneous, lint) = merge(|plan| &plan.lint);
        let (format_homogeneous, format) = merge(|plan| &plan.format);
        let (check_homogeneous, check) = merge(|plan| &plan.check);
        Self {
            lint,
            format,
            check,
            lint_homogeneous,
            format_homogeneous,
            check_homogeneous,
        }
    }

    #[allow(dead_code, reason = "quality-plan ownership assertion helper")]
    fn uses_root_tools(&self) -> bool {
        self.lint
            .values()
            .chain(self.format.values())
            .chain(self.check.values())
            .any(|execution| execution.owner == ExecutionOwner::Root)
    }
}

/// Extract and validate the user-declared workspace name from the
/// `[tool.turbo]` table.
fn workspace_name(
    manifest: &PyProjectManifest,
    emit_warnings: bool,
) -> Result<Option<String>, Error> {
    let Some(value) = manifest
        .tool
        .as_ref()
        .and_then(|tool| tool.turbo.as_ref())
        .and_then(|turbo| turbo.name.as_ref())
    else {
        return Ok(None);
    };
    let Some(name) = value.as_str() else {
        return Err(Error::InvalidWorkspaceName {
            name: value.to_string(),
            reason: "must be a string".to_string(),
        });
    };
    if !is_valid_workspace_name(name) {
        return Err(Error::InvalidWorkspaceName {
            name: name.to_string(),
            reason: "names may only contain alphanumeric characters, `-`, and `_`".to_string(),
        });
    }
    // Legal, but re-introduces exactly the toolchain-id/package-name
    // confusion user-chosen names exist to remove. Gated on `emit_warnings`:
    // the scope inventory stays silent because it only reports names, while
    // full discovery owns the advice and emits it exactly once.
    if emit_warnings && (name == "python" || name == "javascript" || name == "rust") {
        tracing::warn!(
            "the uv workspace is named {name:?}, which is also a toolchain id; consider a more \
             distinctive name"
        );
    }
    Ok(Some(name.to_string()))
}

// ---------------------------------------------------------------------------
// Workspace discovery
// ---------------------------------------------------------------------------

/// A single Python package discovered within a uv workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UvPackage {
    /// The package's PEP 503-normalized name. uv.lock and distribution file
    /// names use this form, and it is the package's Turborepo identity.
    pub name: String,
    /// Absolute path to the package's `pyproject.toml`.
    pub manifest_path: AbsoluteSystemPathBuf,
    /// Direct relationships to other workspace packages. Dependency-group
    /// edges that would make task ordering cyclic remain as
    /// hash/affectedness inputs without participating in ordering.
    pub relationships: Vec<Relationship>,
    /// Whether uv can build this member as a Python distribution.
    pub buildable: bool,
    bundled_uv_build_requirement: Option<String>,
    quality_plan: QualityPlan,
    pytest: Option<ToolExecution>,
}

/// The result of uv workspace discovery: the member packages plus the
/// user-declared workspace name.
#[derive(Debug)]
pub struct DiscoveredWorkspace {
    /// The workspace's name from `[tool.turbo] name`, validated against the
    /// package set when present. Not required at this layer — it only
    /// becomes mandatory when the workspace package is actually synthesized
    /// (see [`RepositoryContributor::discover_packages`]), so manifests
    /// without members don't demand a name for nothing.
    pub name: Option<String>,
    pub packages: Vec<UvPackage>,
    /// The normalized name of the root `[project]`, when the workspace root
    /// is itself a package rather than a virtual workspace. The root
    /// project is not modeled as a Turborepo package (its directory would
    /// be the entire repository), but its uv.lock entry participates in
    /// workspace-scoped hashing and pruning.
    pub root_project_name: Option<String>,
    #[allow(dead_code, reason = "consumed by native task synthesis layer")]
    quality_plan: QualityPlan,
    pytest: Option<ToolExecution>,
}

/// `[tool.uv.workspace] exclude`, matched the way uv matches it. Each entry is
/// normalized like a path and tested by the `glob` crate against one member's
/// repository-relative directory. `*` crosses `/`, and an excluded directory
/// does not hide members nested below it.
struct UvExclusions(Vec<glob::Pattern>);

impl UvExclusions {
    fn new(patterns: &[String]) -> Result<Self, Error> {
        patterns
            .iter()
            .map(|pattern| {
                let mut components = Vec::new();
                for component in std::path::Path::new(pattern).components() {
                    match component {
                        std::path::Component::Normal(part) => {
                            components.push(part.to_string_lossy())
                        }
                        std::path::Component::ParentDir => {
                            components.pop();
                        }
                        _ => {}
                    }
                }
                glob::Pattern::new(&components.join("/")).map_err(|source| Error::InvalidExclude {
                    pattern: pattern.clone(),
                    source,
                })
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }

    fn excludes(&self, member_dir: &str) -> bool {
        self.0.iter().any(|pattern| pattern.matches(member_dir))
    }
}

/// Discover package membership and internal relationships without consulting
/// uv.lock. Exact metadata remains authoritative when available, but this
/// snapshot keeps graph construction usable when lockfile resolution fails.
/// It does not validate dependency sources: full discovery's fallback pairs it
/// with [`reject_unsupported_local_sources`], while the lazy callers only need
/// scope identity.
///
/// `emit_warnings` follows the caller: the lazy scope inventory passes `false`
/// because it only reports names and full discovery owns every user-facing
/// warning, while full discovery's manifest fallback passes `true`.
fn discover_workspace_from_manifests(
    repo_root: &AbsoluteSystemPath,
    emit_warnings: bool,
) -> Result<DiscoveredWorkspace, Error> {
    let root_manifest_path = repo_root.join_component(PYPROJECT_TOML);
    let Some(root_manifest) = PyProjectManifest::load(&root_manifest_path)? else {
        return Ok(empty_workspace(None));
    };
    let name = workspace_name(&root_manifest, emit_warnings)?;
    let Some(workspace) = root_manifest.workspace() else {
        return Ok(empty_workspace(name));
    };
    let globs = crate::workspaces::WorkspaceGlobs::new(workspace.members.clone(), Vec::new())?;
    let exclusions = UvExclusions::new(&workspace.exclude)?;
    let mut parsed = Vec::new();
    let mut seen = HashMap::<String, String>::new();
    for manifest_path in globs.get_manifests(repo_root, PYPROJECT_TOML)? {
        let member_dir = manifest_path
            .parent()
            .ok_or_else(|| Error::InvalidMemberManifestPath(manifest_path.to_string()))?;
        let member_dir = repo_root.anchor(member_dir)?.to_unix();
        if exclusions.excludes(member_dir.as_str()) {
            continue;
        }
        let Some(manifest) = PyProjectManifest::load(&manifest_path)? else {
            continue;
        };
        let raw_name = manifest
            .project_name()
            .ok_or_else(|| Error::MissingMemberName(manifest_path.to_string()))?;
        let package_name = normalize_name(raw_name);
        if let Some(first) = seen.insert(package_name.clone(), manifest_path.to_string()) {
            return Err(Error::DuplicateMemberName {
                name: package_name,
                first,
                second: manifest_path.to_string(),
            });
        }
        parsed.push((package_name, manifest_path, manifest));
    }
    parsed.sort_by(|left, right| left.0.cmp(&right.0));
    let package_names = parsed
        .iter()
        .map(|(package, _, _)| package.clone())
        .collect::<HashSet<_>>();
    let internal_dependencies = parsed
        .iter()
        .map(|(package, _, manifest)| {
            let dependencies = manifest
                .dependencies_with_kind()
                .filter_map(|(dependency, _)| pep508_name(dependency))
                .map(normalize_name)
                .filter(|dependency| {
                    package_names.contains(dependency)
                        && manifest
                            .source_override(dependency)
                            .or_else(|| root_manifest.source_override(dependency))
                            .unwrap_or(false)
                })
                .collect();
            (package.clone(), dependencies)
        })
        .collect();
    let root_tools = root_manifest.tool_declarations(DeclarationOwner::Root);
    let pytest = root_tools.execution(PythonTool::Pytest);
    let packages = connect_packages(parsed, internal_dependencies, &root_tools);
    let quality_plan = QualityPlan::homogeneous(
        &packages
            .iter()
            .map(|package| package.quality_plan.clone())
            .collect::<Vec<_>>(),
    );
    let root_project_name = root_manifest.project_name().map(normalize_name);
    if let Some(name) = &name {
        if let Some(package) = packages.iter().find(|package| &package.name == name) {
            return Err(Error::WorkspaceNameCollision {
                name: name.clone(),
                dir: package
                    .manifest_path
                    .parent()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
            });
        }
        if root_project_name.as_deref() == Some(name) {
            return Err(Error::WorkspaceNameCollision {
                name: name.clone(),
                dir: repo_root.to_string(),
            });
        }
    }
    Ok(DiscoveredWorkspace {
        name,
        packages,
        root_project_name,
        quality_plan,
        pytest,
    })
}

/// Reject local `path` sources that full discovery's manifest fallback cannot
/// hash or prune, failing closed like exact discovery does for the same
/// dependencies (see [`Error::UnsupportedLocalMetadataNode`]).
///
/// A local path dependency outside the workspace belongs to no package, so
/// edits to its files would never invalidate dependent tasks. Every declared
/// dependency of each member and of the root project is checked against its
/// effective source: the declaring manifest's own `[tool.uv.sources]` entry,
/// else the root's, with paths resolved relative to the manifest that declares
/// the source. Paths resolving to a member directory (or to the root project)
/// are allowed, as are `workspace`, `git`, `url`, and `index` sources.
fn reject_unsupported_local_sources(
    repo_root: &AbsoluteSystemPath,
    workspace: &DiscoveredWorkspace,
) -> Result<(), Error> {
    let root_manifest_path = repo_root.join_component(PYPROJECT_TOML);
    let Some(root_manifest) = PyProjectManifest::load(&root_manifest_path)? else {
        return Ok(());
    };
    let mut member_dirs = workspace
        .packages
        .iter()
        .filter_map(|package| package.manifest_path.parent())
        .collect::<Vec<_>>();
    if workspace.root_project_name.is_some() {
        member_dirs.push(repo_root);
    }
    let mut manifests = Vec::new();
    for package in &workspace.packages {
        let Some(manifest) = PyProjectManifest::load(&package.manifest_path)? else {
            continue;
        };
        manifests.push((package.manifest_path.clone(), manifest));
    }
    let root_project = workspace
        .root_project_name
        .is_some()
        .then_some((root_manifest_path.clone(), &root_manifest));
    for (manifest_path, manifest) in manifests
        .iter()
        .map(|(path, manifest)| (path.clone(), manifest))
        .chain(root_project)
    {
        for (requirement, _) in manifest.dependencies_with_kind() {
            let Some(name) = pep508_name(requirement) else {
                continue;
            };
            let dependency = normalize_name(name);
            // uv sources override even direct references. Resolve the member's
            // override before the root's, and validate only the effective source.
            let source = manifest
                .source(&dependency)
                .map(|source| (source, &manifest_path))
                .or_else(|| {
                    root_manifest
                        .source(&dependency)
                        .map(|source| (source, &root_manifest_path))
                });
            if let Some((source, declared_in)) = source {
                let base = declared_in
                    .parent()
                    .ok_or_else(|| Error::InvalidMemberManifestPath(declared_in.to_string()))?;
                if let Some(path) = non_member_path_source(source, base, &member_dirs) {
                    return Err(Error::UnsupportedLocalPathSource {
                        manifest: declared_in.to_string(),
                        dependency,
                        path: path.to_string(),
                    });
                }
                continue;
            }
            // Without a source override, a direct reference to a local file
            // (`name @ file:///...`) is just as unhashable as a path source.
            if let Some((_, reference)) = requirement.split_once('@')
                && let Some(url) = reference.split(';').next().map(str::trim)
                && url
                    .get(..5)
                    .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
            {
                return Err(Error::UnsupportedLocalPathSource {
                    manifest: manifest_path.to_string(),
                    dependency,
                    path: url.to_string(),
                });
            }
        }
    }
    Ok(())
}

/// The first `path` in a `[tool.uv.sources]` entry (or list of
/// marker-scoped entries) that does not resolve to a workspace member.
fn non_member_path_source<'a>(
    source: &'a toml::Value,
    base: &AbsoluteSystemPath,
    member_dirs: &[&AbsoluteSystemPath],
) -> Option<&'a str> {
    if let Some(sources) = source.as_array() {
        return sources
            .iter()
            .find_map(|source| non_member_path_source(source, base, member_dirs));
    }
    let path = source.get("path")?.as_str()?;
    let resolved = AbsoluteSystemPathBuf::from_unknown(base, path);
    (!member_dirs
        .iter()
        .any(|dir| dir.as_std_path() == resolved.as_std_path()))
    .then_some(path)
}

/// Discover the uv workspace from uv's authoritative metadata, parsing member
/// manifests only for Turborepo task synthesis and dependency-kind labels.
fn discover_workspace_from_metadata(
    repo_root: &AbsoluteSystemPath,
    metadata: &UvWorkspaceMetadata,
) -> Result<DiscoveredWorkspace, Error> {
    let root_manifest_path = repo_root.join_component(PYPROJECT_TOML);
    let Some(root_manifest) = PyProjectManifest::load(&root_manifest_path)? else {
        return Ok(DiscoveredWorkspace {
            name: None,
            packages: Vec::new(),
            root_project_name: None,
            quality_plan: QualityPlan::default(),
            pytest: None,
        });
    };
    let name = workspace_name(&root_manifest, true)?;
    if !root_manifest.has_workspace() {
        tracing::warn!(
            "the root pyproject.toml has no [tool.uv.workspace] table; Turborepo's Python support \
             requires a uv workspace, so no Python packages were discovered"
        );
        return Ok(DiscoveredWorkspace {
            name,
            packages: Vec::new(),
            root_project_name: None,
            quality_plan: QualityPlan::default(),
            pytest: None,
        });
    }

    let real_repo_root = repo_root.to_realpath()?;
    let mut parsed = Vec::new();
    let mut root_project_name = None;
    for member in &metadata.members {
        let member_path = AbsoluteSystemPathBuf::from_cwd(&member.path)?;
        let real_member = member_path.to_realpath()?;
        if !real_member.starts_with(&real_repo_root) {
            return Err(Error::MetadataMemberOutsideRepository(member.path.clone()));
        }
        let normalized = normalize_name(&member.name);
        if real_member == real_repo_root {
            root_project_name = Some(normalized);
            continue;
        }
        let manifest_path = member_path.join_component(PYPROJECT_TOML);
        let Some(manifest) = PyProjectManifest::load(&manifest_path)? else {
            continue;
        };
        parsed.push((normalized, manifest_path, manifest));
    }
    parsed.sort_by(|left, right| left.0.cmp(&right.0));

    let root_tools = root_manifest.tool_declarations(DeclarationOwner::Root);
    let pytest = root_tools.execution(PythonTool::Pytest);
    let packages = connect_packages(
        parsed,
        metadata_internal_dependencies(metadata),
        &root_tools,
    );
    let quality_plan = QualityPlan::homogeneous(
        &packages
            .iter()
            .map(|package| package.quality_plan.clone())
            .collect::<Vec<_>>(),
    );

    if let Some(name) = &name {
        let collision = packages
            .iter()
            .find(|package| &package.name == name)
            .map(|package| {
                package
                    .manifest_path
                    .parent()
                    .map(|dir| dir.to_string())
                    .unwrap_or_default()
            })
            .or_else(|| {
                (root_project_name.as_deref() == Some(name.as_str())).then(|| repo_root.to_string())
            });
        if let Some(dir) = collision {
            return Err(Error::WorkspaceNameCollision {
                name: name.clone(),
                dir,
            });
        }
    }

    Ok(DiscoveredWorkspace {
        name,
        packages,
        root_project_name,
        quality_plan,
        pytest,
    })
}

/// Resolve dependency edges to package names. Dependency-group
/// (development) edges that would form a cycle remain compilation inputs
/// but do not order tasks, since PEP 735 groups permit cycles while the
/// task graph is a DAG.
fn metadata_internal_dependencies(
    metadata: &UvWorkspaceMetadata,
) -> HashMap<String, HashSet<String>> {
    let members_by_id = metadata
        .members
        .iter()
        .map(|member| (member.id.as_str(), normalize_name(&member.name)))
        .collect::<HashMap<_, _>>();
    metadata
        .members
        .iter()
        .map(|member| {
            let mut dependencies = HashSet::new();
            let mut pending = metadata
                .resolution
                .get(&member.id)
                .into_iter()
                .flat_map(|node| {
                    node.dependencies
                        .iter()
                        .chain(&node.optional_dependencies)
                        .chain(&node.dependency_groups)
                })
                .map(|dependency| dependency.id.as_str())
                .collect::<Vec<_>>();
            let mut visited = HashSet::new();
            while let Some(id) = pending.pop() {
                if !visited.insert(id) {
                    continue;
                }
                if let Some(name) = members_by_id.get(id) {
                    dependencies.insert(name.clone());
                    continue;
                }
                let Some(node) = metadata.resolution.get(id) else {
                    continue;
                };
                if node.kind.is_object() {
                    pending.extend(
                        node.dependencies
                            .iter()
                            .chain(&node.optional_dependencies)
                            .chain(&node.dependency_groups)
                            .map(|dependency| dependency.id.as_str()),
                    );
                }
            }
            (normalize_name(&member.name), dependencies)
        })
        .collect()
}

fn connect_packages(
    parsed: Vec<(String, AbsoluteSystemPathBuf, PyProjectManifest)>,
    internal_dependencies: HashMap<String, HashSet<String>>,
    root_tools: &ToolDeclarations,
) -> Vec<UvPackage> {
    let mut graph = petgraph::Graph::<(), ()>::new();
    let node_indices: HashMap<&str, petgraph::graph::NodeIndex> = parsed
        .iter()
        .map(|(name, _, _)| (name.as_str(), graph.add_node(())))
        .collect();
    let mut relationships: HashMap<String, Vec<Relationship>> = HashMap::new();
    let mut dev_edges: Vec<(String, String)> = Vec::new();
    for (name, _, manifest) in &parsed {
        let from = name.as_str();
        relationships.entry(from.to_string()).or_default();
        for (dependency, kind) in manifest.dependencies_with_kind() {
            let Some(dependency_name) = pep508_name(dependency) else {
                continue;
            };
            let to = normalize_name(dependency_name);
            if to == *from
                || !internal_dependencies
                    .get(from)
                    .is_some_and(|dependencies| dependencies.contains(&to))
            {
                continue;
            }
            if kind == DependencyKind::Development {
                dev_edges.push((from.to_string(), to));
            } else {
                graph.add_edge(node_indices[from], node_indices[to.as_str()], ());
                relationships
                    .entry(from.to_string())
                    .or_default()
                    .push(Relationship::internal(to, kind));
            }
        }
    }
    dev_edges.sort();
    dev_edges.dedup();
    for (from, to) in &dev_edges {
        graph.add_edge(node_indices[from.as_str()], node_indices[to.as_str()], ());
    }
    let sccs = petgraph::algo::tarjan_scc(&graph);
    let mut scc_of = HashMap::with_capacity(node_indices.len());
    for (scc, nodes) in sccs.iter().enumerate() {
        for &node in nodes {
            scc_of.insert(node, (scc, nodes.len()));
        }
    }
    for (from, to) in dev_edges {
        let from_scc = scc_of[&node_indices[from.as_str()]];
        let to_scc = scc_of[&node_indices[to.as_str()]];
        if from_scc.0 == to_scc.0 && from_scc.1 > 1 {
            tracing::debug!(
                "dropping dependency-group edge {from} -> {to}: it would create a cycle in the \
                 package graph"
            );
            relationships
                .entry(from)
                .or_default()
                .push(Relationship::internal_input(
                    to,
                    DependencyKind::Development,
                ));
        } else {
            relationships
                .entry(from)
                .or_default()
                .push(Relationship::internal(to, DependencyKind::Development));
        }
    }

    parsed
        .into_iter()
        .map(|(name, manifest_path, manifest)| {
            let member_tools = manifest.tool_declarations(DeclarationOwner::Member);
            let mut package_relationships = relationships.remove(name.as_str()).unwrap_or_default();
            package_relationships
                .sort_by(|left, right| left.declaration_name().cmp(right.declaration_name()));
            package_relationships.dedup();
            UvPackage {
                name,
                manifest_path,
                relationships: package_relationships,
                buildable: manifest.is_buildable(),
                bundled_uv_build_requirement: manifest
                    .bundled_uv_build_requirement()
                    .map(str::to_string),
                quality_plan: QualityPlan::effective(root_tools, &member_tools),
                pytest: member_tools.execution(PythonTool::Pytest),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Native tasks
// ---------------------------------------------------------------------------

/// How a Python-toolchain package participates in task execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UvPackageKind {
    /// A buildable workspace member.
    Package,
    /// A workspace member uv cannot build as a distribution. It receives the
    /// quality tasks but no built-in build task.
    VirtualPackage,
    /// The user-named workspace aggregate hosting workspace-scoped quality
    /// tasks.
    Workspace,
}

/// Package scope and identified toolchain used when generating uv tasks.
#[derive(Clone, Copy)]
struct PythonTaskContext<'a> {
    kind: UvPackageKind,
    package: &'a str,
    package_directory: &'a str,
    workspace_directories: &'a [String],
    toolchain_identified: bool,
}

/// Per-scope behavior that does not belong to the package identity.
#[derive(Clone, Copy)]
struct PythonTaskOptions {
    emit_formatter_warning: bool,
    build_cacheable: bool,
}

fn uv_command_task(
    kind: UvPackageKind,
    name: &str,
    prefix: Vec<String>,
    suffix: Vec<String>,
    serial_group: Option<String>,
    cacheable: bool,
) -> crate::native_tasks::NativeTask {
    use crate::native_tasks::{
        NativeCommandArguments, NativeCommandProgram, NativeTask, NativeTaskContract,
        PassThroughPlacement, WorkingDirectoryPolicy,
    };

    let display = std::iter::once("uv".to_string())
        .chain(prefix.iter().cloned())
        .chain(suffix.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ");
    NativeTask::command_task(
        name,
        display,
        NativeCommandProgram::Tool("uv".to_string()),
        NativeCommandArguments {
            prefix,
            pass_through_placement: PassThroughPlacement::BeforeSuffix,
            pass_through_separator: None,
            suffix,
        },
        serial_group,
        WorkingDirectoryPolicy::RepositoryRoot,
    )
    .with_contract(NativeTaskContract::new(
        toolchain::TaskDefaults {
            cache: Some(cacheable),
        },
        Some(uv_task_entrypoint(kind, name)),
        true,
    ))
}

fn uv_task_entrypoint(kind: UvPackageKind, task: &str) -> crate::native_tasks::TaskEntrypoint {
    use crate::native_tasks::TaskEntrypoint;

    match (kind, task) {
        (UvPackageKind::Workspace, "test") => TaskEntrypoint::Candidate,
        (UvPackageKind::Workspace, _) => TaskEntrypoint::PreferredOnly,
        (UvPackageKind::Package | UvPackageKind::VirtualPackage, _) => TaskEntrypoint::Candidate,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UvTaskClass {
    Build,
    Quality,
    Test,
}

fn fallback_task_class(kind: UvPackageKind, task: &str) -> Option<UvTaskClass> {
    match (kind, task) {
        (UvPackageKind::Package, "build") => Some(UvTaskClass::Build),
        (
            _,
            "lint:ruff" | "format" | "format:ruff" | "format:black" | "check" | "check:mypy"
            | "check:ty" | "check:pyright",
        ) => Some(UvTaskClass::Quality),
        (_, "test") => Some(UvTaskClass::Test),
        _ => None,
    }
}

fn excluded_uv_task(name: &str) -> crate::native_tasks::NativeTask {
    use crate::native_tasks::{NativeTask, NativeTaskContract, TaskEntrypoint};

    NativeTask::contract_task(
        name,
        NativeTaskContract::new(
            toolchain::TaskDefaults::default(),
            Some(TaskEntrypoint::Excluded),
            false,
        ),
    )
}

/// Build the built-in uv fallbacks used when no authored command exists.
pub fn native_tasks_for_package(
    kind: UvPackageKind,
    package: &str,
    package_directory: &str,
    workspace_directories: &[String],
    toolchain_identified: bool,
    build_cacheable: bool,
) -> Vec<crate::native_tasks::NativeTask> {
    let mut tasks = Vec::with_capacity(3);
    if kind == UvPackageKind::Package {
        tasks.push(uv_command_task(
            kind,
            "build",
            vec!["build".to_string(), format!("--package={package}")],
            Vec::new(),
            None,
            build_cacheable,
        ));
    }

    let format_arguments = match kind {
        UvPackageKind::Package | UvPackageKind::VirtualPackage => {
            vec![
                "format".to_string(),
                "--".to_string(),
                package_directory.to_string(),
            ]
        }
        UvPackageKind::Workspace => std::iter::once("format".to_string())
            .chain(std::iter::once("--".to_string()))
            .chain(workspace_directories.iter().cloned())
            .collect(),
    };
    tasks.push(uv_command_task(
        kind,
        "format",
        format_arguments,
        Vec::new(),
        None,
        false,
    ));

    let check_arguments = match kind {
        UvPackageKind::Package | UvPackageKind::VirtualPackage => vec![
            "check".to_string(),
            "--frozen".to_string(),
            format!("--package={package}"),
        ],
        UvPackageKind::Workspace => vec![
            "check".to_string(),
            "--frozen".to_string(),
            "--all-packages".to_string(),
        ],
    };
    tasks.push(uv_command_task(
        kind,
        "check",
        check_arguments,
        Vec::new(),
        Some("uv".to_string()),
        toolchain_identified,
    ));

    if kind != UvPackageKind::Package {
        tasks.push(excluded_uv_task("build"));
    }
    tasks
}

fn aggregate_task(
    kind: UvPackageKind,
    name: &str,
    children: Vec<String>,
) -> crate::native_tasks::NativeTask {
    use crate::native_tasks::{NativeTask, NativeTaskContract};

    NativeTask::aggregate(name, children).with_contract(NativeTaskContract::new(
        toolchain::TaskDefaults::default(),
        Some(uv_task_entrypoint(kind, name)),
        false,
    ))
}

fn declared_tool_task(
    context: PythonTaskContext<'_>,
    task: &str,
    tool: PythonTool,
    execution: &ToolExecution,
    targets: &[String],
    serial_group: Option<String>,
) -> crate::native_tasks::NativeTask {
    let PythonTaskContext {
        kind,
        package,
        toolchain_identified,
        ..
    } = context;
    let mut prefix = vec![
        "run".to_string(),
        "--active".to_string(),
        "--frozen".to_string(),
    ];
    match execution.owner {
        ExecutionOwner::Root if kind == UvPackageKind::Workspace && tool == PythonTool::Pytest => {
            prefix.push("--all-packages".to_string());
        }
        ExecutionOwner::Root => {}
        ExecutionOwner::Member => {
            prefix.extend(["--package".to_string(), package.to_string()]);
        }
        ExecutionOwner::AllMembers => prefix.push("--all-packages".to_string()),
    }
    if let Some(group) = execution.activation_group() {
        prefix.extend([
            "--no-default-groups".to_string(),
            "--group".to_string(),
            group.to_string(),
        ]);
    }
    prefix.push(tool.name().to_string());
    match tool {
        PythonTool::Ruff => prefix.push(
            if task.starts_with("lint") {
                "check"
            } else {
                "format"
            }
            .to_string(),
        ),
        PythonTool::Ty => prefix.push("check".to_string()),
        PythonTool::Black | PythonTool::Mypy | PythonTool::Pyright | PythonTool::Pytest => {}
    }
    uv_command_task(
        kind,
        task,
        prefix,
        targets.to_vec(),
        serial_group,
        toolchain_identified && !task.starts_with("format"),
    )
}

fn pytest_task(
    context: PythonTaskContext<'_>,
    execution: &ToolExecution,
) -> crate::native_tasks::NativeTask {
    let targets = match context.kind {
        UvPackageKind::Package | UvPackageKind::VirtualPackage => {
            vec![context.package_directory.to_string()]
        }
        UvPackageKind::Workspace => Vec::new(),
    };
    declared_tool_task(
        context,
        "test",
        PythonTool::Pytest,
        execution,
        &targets,
        None,
    )
}

fn warn_formatter_precedence(scope: &str, formatters: &[PythonTool], selected: PythonTool) {
    if formatters.len() < 2 {
        return;
    }
    let detected = formatters
        .iter()
        .map(|tool| tool.name())
        .collect::<Vec<_>>()
        .join(", ");
    let alternatives = formatters
        .iter()
        .map(|tool| format!("format:{}", tool.name()))
        .collect::<Vec<_>>()
        .join(", ");
    tracing::warn!(
        "Python scope {scope:?} declares multiple formatters ({detected}); selected {} because \
         the formatter precedence is Ruff before Black. Run a qualified task to choose \
         explicitly: {alternatives}.",
        selected.name()
    );
}

/// Layer declared tools over the built-in uv fallback tasks.
fn python_tasks_for_package(
    context: PythonTaskContext<'_>,
    plan: &QualityPlan,
    pytest: Option<&ToolExecution>,
    options: PythonTaskOptions,
) -> Vec<crate::native_tasks::NativeTask> {
    let PythonTaskContext {
        kind,
        package,
        package_directory,
        workspace_directories,
        toolchain_identified,
    } = context;
    let PythonTaskOptions {
        emit_formatter_warning,
        build_cacheable,
    } = options;
    let targets = match kind {
        UvPackageKind::Package | UvPackageKind::VirtualPackage => {
            vec![package_directory.to_string()]
        }
        UvPackageKind::Workspace => workspace_directories.to_vec(),
    };
    let mut tasks = native_tasks_for_package(
        kind,
        package,
        package_directory,
        workspace_directories,
        toolchain_identified,
        build_cacheable,
    );

    if plan.lint_homogeneous {
        let children: Vec<_> = plan
            .lint
            .iter()
            .map(|(tool, execution)| {
                let name = format!("lint:{}", tool.name());
                tasks.push(declared_tool_task(
                    context,
                    &name,
                    *tool,
                    execution,
                    &targets,
                    Some("uv".to_string()),
                ));
                name
            })
            .collect();
        if !children.is_empty() {
            tasks.push(aggregate_task(kind, "lint", children));
        }
    }

    if plan.format_homogeneous {
        let formatters: Vec<_> = plan.format.keys().copied().collect();
        if let Some(selected) = [PythonTool::Ruff, PythonTool::Black]
            .into_iter()
            .find(|tool| plan.format.contains_key(tool))
        {
            tasks.retain(|task| task.name() != "format");
            for (tool, execution) in &plan.format {
                let name = format!("format:{}", tool.name());
                tasks.push(declared_tool_task(
                    context,
                    &name,
                    *tool,
                    execution,
                    &targets,
                    Some("uv".to_string()),
                ));
            }
            if emit_formatter_warning {
                warn_formatter_precedence(package, &formatters, selected);
            }
            tasks.push(declared_tool_task(
                context,
                "format",
                selected,
                &plan.format[&selected],
                &targets,
                Some("uv".to_string()),
            ));
        }
    } else {
        tasks.retain(|task| task.name() != "format");
    }

    if plan.check_homogeneous {
        let children: Vec<_> = plan
            .check
            .iter()
            .map(|(tool, execution)| {
                let name = format!("check:{}", tool.name());
                tasks.push(declared_tool_task(
                    context,
                    &name,
                    *tool,
                    execution,
                    &targets,
                    Some("uv".to_string()),
                ));
                name
            })
            .collect();
        if !children.is_empty() {
            tasks.retain(|task| task.name() != "check");
            tasks.push(aggregate_task(kind, "check", children));
        }
    } else {
        tasks.retain(|task| task.name() != "check");
    }

    if let Some(execution) = pytest {
        tasks.push(pytest_task(context, execution));
    }

    const CLASSIFIED_TASKS: &[&str] = &[
        "build",
        "lint",
        "lint:ruff",
        "format",
        "format:ruff",
        "format:black",
        "check",
        "check:mypy",
        "check:ty",
        "check:pyright",
    ];
    for name in CLASSIFIED_TASKS {
        if !tasks.iter().any(|task| task.name() == *name) {
            tasks.push(excluded_uv_task(name));
        }
    }
    tasks
}

// ---------------------------------------------------------------------------
// Task contract
// ---------------------------------------------------------------------------

/// Standard uv environment variables that can change what an invocation
/// executes or builds. Download locations are deliberately excluded because
/// frozen tasks are identified by their lockfile closure and URLs can contain
/// credentials, which must never enter a task hash.
pub const HASHED_ENV_VARS: &[&str] = &[
    "UV_BUILD_CONSTRAINT",
    "UV_COMPILE_BYTECODE",
    "UV_CONFIG_FILE",
    "UV_CONSTRAINT",
    "UV_EXCLUDE",
    "UV_ENV_FILE",
    "UV_FORK_STRATEGY",
    "UV_GIT_LFS",
    "UV_LINK_MODE",
    "UV_NO_BUILD_ISOLATION",
    "UV_NO_BUILD_ISOLATION_PACKAGE",
    "UV_PROJECT",
    "UV_PROJECT_ENVIRONMENT",
    "UV_NO_BINARY",
    "UV_NO_BINARY_PACKAGE",
    "UV_NO_BUILD",
    "UV_NO_BUILD_PACKAGE",
    "UV_NO_CONFIG",
    "UV_NO_DEFAULT_GROUPS",
    "UV_NO_DEV",
    "UV_NO_EDITABLE",
    "UV_NO_ENV_FILE",
    "UV_NO_PROJECT",
    "UV_NO_GROUP",
    "UV_NO_SOURCES_PACKAGE",
    "UV_NO_SYSTEM_CONFIG",
    "UV_NO_SOURCES",
    "UV_NO_SYNC",
    "UV_OFFLINE",
    "UV_OVERRIDE",
    "UV_ISOLATED",
    "UV_WORKING_DIR",
    "PYTHONHOME",
    "PYTHONPATH",
    "VIRTUAL_ENV",
];

/// Variables needed for task-I/O derivation or strict-mode execution whose raw
/// values are represented semantically elsewhere rather than in the task hash.
pub(crate) const PROJECTED_ONLY_ENV_VARS: &[&str] = &[
    // Config roots locate uv configuration. Frozen verification tasks classify
    // its fields, while builds conservatively disable implicit caching.
    "APPDATA",
    "HOME",
    "XDG_CONFIG_HOME",
    // Interpreter policy and selectors are represented by the exact resolved
    // Python executable, version, and host compatibility identity.
    "UV_MANAGED_PYTHON",
    "UV_NO_MANAGED_PYTHON",
    "UV_PYTHON",
    "UV_PYTHON_DOWNLOADS",
    "UV_PYTHON_PREFERENCE",
    // Frozen resolution is represented by the lockfile closure. Keep download
    // policy available to uv without hashing URLs that may embed credentials.
    "UV_DEFAULT_INDEX",
    "UV_EXCLUDE_NEWER",
    "UV_INDEX",
    "UV_INDEX_STRATEGY",
    "UV_INDEX_URL",
    "UV_EXTRA_INDEX_URL",
    "UV_FIND_LINKS",
    "UV_INSECURE_HOST",
    "UV_RESOLUTION",
    "UV_PRERELEASE",
    "UV_SYSTEM_CERTS",
    "PIP_INDEX_URL",
    "PIP_EXTRA_INDEX_URL",
];

const UV_DOWNLOAD_POLICY_ENV_VARS: &[&str] = &[
    "UV_DEFAULT_INDEX",
    "UV_EXCLUDE_NEWER",
    "UV_INDEX",
    "UV_INDEX_STRATEGY",
    "UV_INDEX_URL",
    "UV_EXTRA_INDEX_URL",
    "UV_FIND_LINKS",
    "UV_INSECURE_HOST",
    "UV_RESOLUTION",
    "UV_PRERELEASE",
    "UV_SYSTEM_CERTS",
    "PIP_INDEX_URL",
    "PIP_EXTRA_INDEX_URL",
];

const UV_PATH_ENV_VARS: &[&str] = &[
    "UV_BUILD_CONSTRAINT",
    "UV_CONFIG_FILE",
    "UV_CONSTRAINT",
    "UV_ENV_FILE",
    "UV_EXCLUDE",
    "UV_OVERRIDE",
    "UV_PROJECT",
    "UV_WORKING_DIR",
    "PYTHONHOME",
    "PYTHONPATH",
];

fn effective_virtual_environment(environment: &toolchain::TaskIOEnvironment) -> &str {
    environment
        .get("VIRTUAL_ENV")
        .filter(|path| !path.is_empty())
        .or_else(|| {
            environment
                .get("UV_PROJECT_ENVIRONMENT")
                .filter(|path| !path.is_empty())
        })
        .unwrap_or(".venv")
}

fn virtual_environment_path(
    package: &crate::package_graph::PackageTaskContext<'_>,
    environment: &toolchain::TaskIOEnvironment,
) -> Option<String> {
    let configured = effective_virtual_environment(environment);
    let absolute = AbsoluteSystemPathBuf::from_unknown(package.repository_root(), configured);
    let repo_root = package.repository_root().to_realpath().ok()?;
    let absolute = absolute.to_realpath().unwrap_or(absolute);
    let repo_relative = repo_root.anchor(&absolute).ok()?;
    Some(
        turbopath::AnchoredSystemPathBuf::relative_path_between(
            &repo_root.resolve(package.directory()),
            &repo_root.resolve(&repo_relative),
        )
        .to_unix()
        .to_string(),
    )
}

fn environment_flag(environment: &toolchain::TaskIOEnvironment, name: &str) -> bool {
    environment.get(name).is_some_and(|value| {
        !matches!(
            value.to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no"
        )
    })
}

const FROZEN_VERIFICATION_CONFIG_KEYS: &[&str] = &[
    // Resolution and download policy cannot change an already-locked frozen
    // invocation. Credentials are deliberately neither inspected nor hashed.
    "allow-insecure-host",
    "default-index",
    "exclude-newer",
    "exclude-newer-package",
    "extra-index-url",
    "find-links",
    "fork-strategy",
    "index",
    "index-strategy",
    "index-url",
    "keyring-provider",
    "native-tls",
    "offline",
    "prerelease",
    "resolution",
    "system-certs",
    // These only control local storage or environment materialization.
    "cache-dir",
    "compile-bytecode",
    "link-mode",
    "no-cache",
    "refresh",
    "refresh-package",
];

fn external_uv_config_paths(environment: &toolchain::TaskIOEnvironment) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    if let Some(config_home) = environment.get("XDG_CONFIG_HOME") {
        paths.push(std::path::PathBuf::from(config_home).join("uv/uv.toml"));
    } else if let Some(home) = environment.get("HOME") {
        paths.push(std::path::PathBuf::from(home).join(".config/uv/uv.toml"));
    }
    if let Some(app_data) = environment.get("APPDATA") {
        paths.push(std::path::PathBuf::from(app_data).join("uv/uv.toml"));
    }
    if let Some(program_data) = std::env::var_os("PROGRAMDATA") {
        paths.push(std::path::PathBuf::from(program_data).join("uv/uv.toml"));
    }
    #[cfg(unix)]
    paths.push(std::path::PathBuf::from("/etc/uv/uv.toml"));
    paths
}

fn external_uv_config_is_safe_for_frozen_verification(path: &std::path::Path) -> bool {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(toml::Value::Table(settings)) = toml::from_str(&contents) else {
        return false;
    };
    settings
        .keys()
        .all(|key| FROZEN_VERIFICATION_CONFIG_KEYS.contains(&key.as_str()))
}

fn untracked_uv_configuration_reason(
    task_class: UvTaskClass,
    environment: &toolchain::TaskIOEnvironment,
) -> Option<String> {
    if let Some(name) = UV_PATH_ENV_VARS
        .iter()
        .find(|name| environment.get(name).is_some())
    {
        return Some(format!("{name} points to inputs Turborepo cannot hash"));
    }
    if task_class == UvTaskClass::Build
        && let Some(name) = UV_DOWNLOAD_POLICY_ENV_VARS
            .iter()
            .find(|name| environment.get(name).is_some())
    {
        return Some(format!(
            "{name} can change build inputs without exposing credentials to the task hash"
        ));
    }
    if environment_flag(environment, "UV_NO_SYNC") {
        return Some("UV_NO_SYNC can use an environment Turborepo cannot hash".to_string());
    }
    if environment_flag(environment, "UV_NO_PROJECT") {
        return Some("UV_NO_PROJECT can select inputs Turborepo cannot hash".to_string());
    }
    if environment_flag(environment, "UV_NO_CONFIG") {
        return None;
    }

    let external_config = external_uv_config_paths(environment)
        .into_iter()
        .filter(|path| path.is_file())
        .any(|path| {
            task_class == UvTaskClass::Build
                || !external_uv_config_is_safe_for_frozen_verification(&path)
        });
    external_config
        .then(|| "user or system uv configuration contains untracked semantic inputs".to_string())
}

/// Configuration files read by uv and the Python tools it runs, hashed at
/// the repository root.
const CONFIG_FILES: [&str; 17] = [
    PYPROJECT_TOML,
    "uv.toml",
    ".python-version",
    "ruff.toml",
    ".ruff.toml",
    "mypy.ini",
    ".mypy.ini",
    "pyrightconfig.json",
    ".pytest.ini",
    ".pytest.toml",
    "pytest.ini",
    "pytest.toml",
    "setup.py",
    "setup.cfg",
    "tox.ini",
    "ty.toml",
    "conftest.py",
];

/// Configuration files that also apply from directories between the
/// repository root and a package. uv tasks run from the repository root, so
/// configuration discovered from the working directory (`uv.toml`,
/// `.python-version`, mypy, pyright, ty) only matters at the root. Ruff and
/// pytest instead resolve configuration per file or path: ruff uses the
/// closest `ruff.toml`, `.ruff.toml`, or `pyproject.toml` above each file,
/// pytest searches for its ini file upward from the common ancestor of its
/// arguments, and pytest loads `conftest.py` files from its rootdir down.
const INTERMEDIATE_CONFIG_FILES: [&str; 10] = [
    PYPROJECT_TOML,
    "ruff.toml",
    ".ruff.toml",
    ".pytest.ini",
    ".pytest.toml",
    "pytest.ini",
    "pytest.toml",
    "setup.cfg",
    "tox.ini",
    "conftest.py",
];

/// Paths of the directories strictly between a directory and the one
/// `path` is relative to, ordered by length: `../../..` yields `..` then
/// `../..`, and `packages/group/app` yields `packages` then
/// `packages/group`. Empty when `path` has fewer than two components.
fn intermediate_prefixes(path: &str) -> Vec<String> {
    let components: Vec<&str> = path
        .split('/')
        .filter(|component| !component.is_empty() && *component != ".")
        .collect();
    (1..components.len())
        .map(|depth| components[..depth].join("/"))
        .collect()
}

/// [`INTERMEDIATE_CONFIG_FILES`] globs for every directory strictly between
/// the two ends of `path` (see [`intermediate_prefixes`]).
fn intermediate_config_globs(path: &str) -> impl Iterator<Item = String> {
    intermediate_prefixes(path)
        .into_iter()
        .flat_map(|directory| INTERMEDIATE_CONFIG_FILES.map(|rel| format!("{directory}/{rel}")))
}

/// Input globs whose changes should invalidate a Python task's cache: the
/// workspace root manifest (workspace membership, sources, and
/// requires-python live there), uv's optional configuration file, the
/// pinned interpreter version, and tool configuration — expressed relative
/// to the task's package directory via `prefix` (the path from the package
/// to the repo root, e.g. `../..`; empty for the workspace package). Globs
/// that don't match anything (e.g. a missing `.python-version`) simply
/// contribute nothing.
///
/// Root entries come first, followed by the ruff and pytest configuration
/// of each directory strictly between the package and the root (nearest the
/// package first; see [`INTERMEDIATE_CONFIG_FILES`]). The package's own
/// directory is covered by its default inputs.
///
/// uv.lock is deliberately absent: uv workspace metadata supplies each package
/// task's external-dependency hash, scoped to that package's transitive closure
/// (see [`external_closures`]), so a dependency bump only invalidates packages
/// that actually depend on it.
pub fn hash_input_globs(prefix: &str) -> Vec<String> {
    CONFIG_FILES
        .iter()
        .map(|rel| join_prefix(prefix, rel))
        .chain(intermediate_config_globs(prefix))
        .collect()
}

const PYTHON_CACHE_GLOBS: [&str; 7] = [
    "**/.venv/**",
    "**/.pytest_cache/**",
    "**/.ruff_cache/**",
    "**/.mypy_cache/**",
    "**/.pyright/**",
    "**/.ty/**",
    "**/__pycache__/**",
];

fn join_prefix(prefix: &str, rel: &str) -> String {
    if prefix.is_empty() {
        rel.to_string()
    } else {
        format!("{prefix}/{rel}")
    }
}

/// uv-specific details captured in immutable task-contract knowledge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UvTaskContract {
    kind: UvPackageKind,
    /// The package's distribution file-name stem (normalized name with `_`
    /// separators), used to derive `uv build` output globs. Empty for the
    /// workspace aggregate.
    dist_name: String,
    /// Repository-relative member directories for workspace-wide quality
    /// tasks. Empty for member packages.
    workspace_directories: Vec<String>,
}

impl UvTaskContract {
    fn new(kind: UvPackageKind, package_name: &str) -> Self {
        Self {
            kind,
            dist_name: match kind {
                UvPackageKind::Package | UvPackageKind::VirtualPackage => dist_name(package_name),
                UvPackageKind::Workspace => String::new(),
            },
            workspace_directories: Vec::new(),
        }
    }

    fn workspace(package_name: &str, workspace_directories: Vec<String>) -> Self {
        Self {
            workspace_directories,
            ..Self::new(UvPackageKind::Workspace, package_name)
        }
    }

    pub(crate) fn into_scope_contract(self) -> ScopeTaskContract {
        let mut environment_vars = HASHED_ENV_VARS.to_vec();
        environment_vars.extend(PROJECTED_ONLY_ENV_VARS);
        ScopeTaskContract::dynamic(
            ToolchainId::PYTHON,
            Some(TaskEnvironmentRequirement::new(
                TaskEnvironmentDomain::new("uv-task-io"),
                environment_vars,
            )),
            Arc::new(self),
        )
        .with_command_map_key(ToolchainId::PYTHON.into_command_map_key())
        .with_entrypoint_domain(TaskEntrypointDomain::new("uv"))
        .with_prune_package_mode(PrunePackageMode::NativeDomain(PRUNE_DOMAIN.clone()))
    }
}

impl TaskContract for UvTaskContract {
    /// Classifies Python package sources for dependent derived-input
    /// closures. Workspace aggregates have no package source directory to
    /// include.
    fn dependency_source_inputs(&self) -> DependencySourceInputs {
        match self.kind {
            UvPackageKind::Package | UvPackageKind::VirtualPackage => {
                DependencySourceInputs::Include
            }
            UvPackageKind::Workspace => DependencySourceInputs::Exclude,
        }
    }

    fn derived_task_io(
        &self,
        package: &crate::package_graph::PackageTaskContext<'_>,
        task: &str,
        path_to_root: &str,
        dependencies: &[crate::package_graph::PackageTaskContext<'_>],
        wants_automatic_inputs: bool,
        context: &toolchain::TaskIOContext<'_>,
    ) -> Option<toolchain::DerivedTaskIO> {
        let task_class = fallback_task_class(self.kind, task)?;
        let mut io = toolchain::DerivedTaskIO {
            input_globs: hash_input_globs(path_to_root),
            env: HASHED_ENV_VARS.iter().map(|var| var.to_string()).collect(),
            ..Default::default()
        };
        io.input_globs
            .extend(PYTHON_CACHE_GLOBS.map(|cache| format!("!{cache}")));
        if let Some(venv) = virtual_environment_path(package, context.environment) {
            io.input_globs.push(format!("!{venv}/**"));
            io.forbidden_output_prefixes.push(venv);
        }
        // These variables point at files whose contents affect uv. Until the
        // paths can be resolved against the repository safely, fail closed
        // instead of restoring an artifact hashed only by the path string.
        if let Some(reason) = untracked_uv_configuration_reason(task_class, context.environment) {
            io.input_safety = toolchain::DerivedInputSafety::Untracked;
            io.cache_reason = Some(reason);
        }
        if context.task_args.is_some_and(|args| !args.is_empty()) {
            // Native tools accept path-valued and mutating options that cannot
            // be inferred uniformly. Explicit cache configuration can opt in.
            io.input_safety = toolchain::DerivedInputSafety::Untracked;
            io.cache_reason =
                Some("pass-through arguments can select inputs Turborepo cannot hash".to_string());
        }
        match self.kind {
            UvPackageKind::Package | UvPackageKind::VirtualPackage => {
                if wants_automatic_inputs {
                    io.package_default_inputs = Some(true);
                    if task == "test" || task == "check" || task.starts_with("check:") {
                        let mut unknown = false;
                        let mut globs: Vec<String> = dependencies
                            .iter()
                            .filter(|dependency| {
                                match dependency.task_contract().dependency_source_inputs() {
                                    DependencySourceInputs::Include => true,
                                    DependencySourceInputs::Exclude => false,
                                    DependencySourceInputs::Unknown => {
                                        unknown = true;
                                        false
                                    }
                                }
                            })
                            .flat_map(|dependency| {
                                let directory = join_prefix(
                                    path_to_root,
                                    dependency.directory().to_unix().as_str(),
                                );
                                toolchain::directory_source_globs(&directory)
                                    .into_iter()
                                    .chain(
                                        PYTHON_CACHE_GLOBS
                                            .map(|cache| format!("!{directory}/{cache}")),
                                    )
                            })
                            .collect();
                        globs.sort();
                        globs.dedup();
                        io.input_globs.extend(globs);
                        if unknown {
                            io.input_safety = toolchain::DerivedInputSafety::Untracked;
                            io.cache_reason.get_or_insert_with(|| {
                                "a Python dependency has unclassified source inputs".to_string()
                            });
                        }
                    }
                }
                if task_class == UvTaskClass::Build {
                    // `uv build` writes `<dist_name>-<version>*` sdists and
                    // wheels into the workspace root's dist directory. Extra
                    // task args can relocate the output (`--out-dir`), so
                    // outputs resolve only for the bare invocation.
                    io.outputs = if context.task_args.is_some_and(|args| !args.is_empty()) {
                        toolchain::DerivedOutputs::Unavailable
                    } else {
                        toolchain::DerivedOutputs::Resolved(vec![join_prefix(
                            path_to_root,
                            &format!("dist/{}-*", self.dist_name),
                        )])
                    };
                }
            }
            UvPackageKind::Workspace => {
                if wants_automatic_inputs {
                    if task_class == UvTaskClass::Test {
                        // Bare pytest can collect root tests and files outside
                        // uv members, so the workspace test hashes the whole
                        // repository rather than guessing collection roots.
                        io.package_default_inputs = Some(true);
                    } else {
                        // Quality aggregates target only discovered members;
                        // default-hashing the entire repository would be wrong.
                        io.package_default_inputs = Some(false);
                        let mut globs: Vec<String> = self
                            .workspace_directories
                            .iter()
                            .flat_map(|directory| {
                                // Tools resolve configuration per file, so
                                // config between the root and each member
                                // applies as well.
                                let ancestors: Vec<String> = intermediate_config_globs(directory)
                                    .map(|glob| join_prefix(path_to_root, &glob))
                                    .collect();
                                let directory = join_prefix(path_to_root, directory);
                                toolchain::directory_source_globs(&directory)
                                    .into_iter()
                                    .chain(
                                        PYTHON_CACHE_GLOBS
                                            .map(|cache| format!("!{directory}/{cache}")),
                                    )
                                    .chain(ancestors)
                            })
                            .collect();
                        globs.sort();
                        globs.dedup();
                        io.input_globs.extend(globs);
                    }
                }
            }
        }
        Some(io)
    }
}

// ---------------------------------------------------------------------------
// External dependency hashing
// ---------------------------------------------------------------------------

struct UvToolchainIdentity {
    packages: [turborepo_lockfiles::Package; 2],
    uv_version: node_semver::Version,
}

fn bundled_uv_build_matches(requirement: &str, uv_version: &node_semver::Version) -> bool {
    let Some(name) = pep508_name(requirement) else {
        return false;
    };
    if normalize_name(name) != "uv-build" {
        return false;
    }
    let specifier = requirement[name.len()..].trim();
    if specifier.is_empty() {
        return true;
    }
    let mut range = Vec::new();
    for clause in specifier.split(',').map(str::trim) {
        let Some((operator, version)) =
            [">=", "<=", "==", ">", "<"]
                .into_iter()
                .find_map(|operator| {
                    clause
                        .strip_prefix(operator)
                        .map(|version| (operator, version))
                })
        else {
            return false;
        };
        if version.is_empty()
            || !version
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
        {
            return false;
        }
        let mut release = version.split('.').collect::<Vec<_>>();
        if release.len() > 3 || release.iter().any(|component| component.is_empty()) {
            return false;
        }
        release.resize(3, "0");
        let version = release.join(".");
        range.push(format!(
            "{}{version}",
            if operator == "==" { "=" } else { operator }
        ));
    }
    node_semver::Range::parse(range.join(" ")).is_ok_and(|range| range.satisfies(uv_version))
}

#[cfg(any(target_os = "linux", windows))]
fn host_compatibility_identity() -> Option<String> {
    Some(format!(
        "{}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    ))
}

#[cfg(target_os = "macos")]
fn host_compatibility_identity() -> Option<String> {
    let mut command = Command::new("/usr/bin/sw_vers");
    command.arg("-productVersion");
    successful_stdout(command)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn host_compatibility_identity() -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
fn successful_stdout(mut command: Command) -> Option<String> {
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = std::str::from_utf8(&output.stdout).ok()?.trim();
    (!stdout.is_empty()).then(|| stdout.to_string())
}

fn identity_stdout(mut command: Command, probe: &str) -> Result<String, String> {
    let output = command
        .output()
        .map_err(|error| format!("unable to run {probe}: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = if stderr.trim().is_empty() {
            String::new()
        } else {
            format!(": {}", stderr.trim())
        };
        return Err(format!("{probe} exited with {}{detail}", output.status));
    }
    let stdout = std::str::from_utf8(&output.stdout)
        .map_err(|_| format!("{probe} returned non-UTF-8 output"))?
        .trim();
    (!stdout.is_empty())
        .then(|| stdout.to_string())
        .ok_or_else(|| format!("{probe} returned no output"))
}

/// A uv inside the repository could be repository content, so its identity is
/// never trusted, unless it is exactly the managed uv.
fn trusted_uv(
    uv: &std::path::Path,
    repo_root: &AbsoluteSystemPath,
    managed_bin: Option<&std::path::Path>,
) -> Result<(), String> {
    if uv.starts_with(repo_root.as_std_path()) && uv.parent() != managed_bin {
        return Err("the uv executable is inside the repository".to_string());
    }
    Ok(())
}

/// Resolve the exact uv frontend and Python interpreter selected for this
/// workspace. Discovery remains available without either binary, but native
/// command tasks stay uncached until both identities can be proven.
fn toolchain_identities(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<UvToolchainIdentity, String> {
    let uv = probe_env
        .which("uv", repo_root.as_std_path())
        .map_err(|error| format!("unable to find uv: {error}"))?;
    trusted_uv(&uv, repo_root, probe_env.trusted_bin())?;
    let mut uv_version = Command::new(&uv);
    probe_env.apply_to(&mut uv_version);
    uv_version
        .arg("--version")
        .current_dir(repo_root.as_std_path());
    let uv_version_output = identity_stdout(uv_version, "uv --version")?;
    let version = uv_version_output
        .strip_prefix("uv ")
        .and_then(|version| version.split_whitespace().next())
        .ok_or_else(|| format!("unexpected uv version output: {uv_version_output}"))?;
    let uv_version = node_semver::Version::parse(version)
        .map_err(|error| format!("unable to parse uv version {version:?}: {error}"))?;
    let uv_identity = uv_version_output;

    let mut python = Command::new(&uv);
    probe_env.apply_to(&mut python);
    python
        .args(["python", "find", "--resolve-links", "--no-python-downloads"])
        .current_dir(repo_root.as_std_path());
    let python_path = std::path::PathBuf::from(identity_stdout(python, "uv python find")?);
    let host = host_compatibility_identity()
        .ok_or_else(|| "unable to identify host compatibility".to_string())?;

    let mut python_version = Command::new(&python_path);
    probe_env.apply_to(&mut python_version);
    python_version
        .args(["--version"])
        .current_dir(repo_root.as_std_path());
    let python_version = identity_stdout(python_version, "Python --version")?;
    let python_identity = format!("{python_version}\nhost:{host}");

    Ok(UvToolchainIdentity {
        packages: [
            turborepo_lockfiles::Package {
                key: "uv".to_string(),
                version: uv_identity,
            },
            turborepo_lockfiles::Package {
                key: "python".to_string(),
                version: python_identity,
            },
        ],
        uv_version,
    })
}

#[derive(Debug, Clone, Deserialize)]
struct UvWorkspaceMetadata {
    members: Vec<UvMetadataMember>,
    resolution: HashMap<String, UvMetadataNode>,
}

#[derive(Debug, Clone, Deserialize)]
struct UvMetadataMember {
    name: String,
    path: String,
    id: String,
}

#[derive(Debug, Clone, Deserialize)]
struct UvMetadataNode {
    name: Option<String>,
    version: Option<String>,
    #[serde(default)]
    kind: serde_json::Value,
    source: Option<serde_json::Value>,
    #[serde(default)]
    dependencies: Vec<UvMetadataDependency>,
    #[serde(default)]
    optional_dependencies: Vec<UvMetadataDependency>,
    #[serde(default)]
    dependency_groups: Vec<UvMetadataDependency>,
    sdist: Option<UvMetadataArtifact>,
    #[serde(default)]
    wheels: Vec<UvMetadataArtifact>,
}

#[derive(Debug, Clone, Deserialize)]
struct UvMetadataDependency {
    id: String,
}

#[derive(Debug, Clone, Deserialize)]
struct UvMetadataArtifact {
    #[serde(default)]
    hashes: BTreeMap<String, String>,
}

fn workspace_metadata(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<UvWorkspaceMetadata, Error> {
    let output = probe_env
        .command("uv", repo_root.as_std_path())
        .args([
            "workspace",
            "metadata",
            "--frozen",
            "--offline",
            "--preview-features",
            "workspace-metadata",
        ])
        .current_dir(repo_root.as_std_path())
        .output()
        .map_err(Error::MetadataSpawn)?;
    if !output.status.success() {
        return Err(Error::MetadataCommand(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    serde_json::from_slice(&output.stdout).map_err(Error::MetadataParse)
}

pub fn discover_workspace(repo_root: &AbsoluteSystemPath) -> Result<DiscoveredWorkspace, Error> {
    let root_manifest_path = repo_root.join_component(PYPROJECT_TOML);
    let Some(root_manifest) = PyProjectManifest::load(&root_manifest_path)? else {
        return Ok(empty_workspace(None));
    };
    let name = workspace_name(&root_manifest, true)?;
    if !root_manifest.has_workspace() {
        return Ok(empty_workspace(name));
    }
    let metadata = workspace_metadata(repo_root, &ProbeEnv::default())?;
    discover_workspace_from_metadata(repo_root, &metadata)
}

fn empty_workspace(name: Option<String>) -> DiscoveredWorkspace {
    DiscoveredWorkspace {
        name,
        packages: Vec::new(),
        root_project_name: None,
        quality_plan: QualityPlan::default(),
        pytest: None,
    }
}

fn canonical_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "null".to_string(),
        serde_json::Value::Bool(value) => value.to_string(),
        serde_json::Value::Number(value) => value.to_string(),
        serde_json::Value::String(value) => value.clone(),
        serde_json::Value::Array(values) => values
            .iter()
            .map(canonical_json)
            .collect::<Vec<_>>()
            .join(","),
        serde_json::Value::Object(values) => {
            let mut values = values.iter().collect::<Vec<_>>();
            values.sort_unstable_by_key(|(key, _)| *key);
            values
                .into_iter()
                .map(|(key, value)| format!("{key}={}", canonical_json(value)))
                .collect::<Vec<_>>()
                .join(",")
        }
    }
}

fn metadata_package_identity(node: &UvMetadataNode) -> Option<turborepo_lockfiles::Package> {
    let source = node.source.as_ref()?.as_object()?;
    let name = node.name.clone()?;
    let mut version = node.version.clone().unwrap_or_default();
    for (key, value) in source {
        version.push(' ');
        version.push_str(key);
        version.push('+');
        version.push_str(&canonical_json(value));
    }
    let mut hashes = node
        .sdist
        .iter()
        .chain(&node.wheels)
        .flat_map(|artifact| &artifact.hashes)
        .map(|(algorithm, hash)| format!("{algorithm}:{hash}"))
        .collect::<Vec<_>>();
    hashes.sort_unstable();
    hashes.dedup();
    for hash in hashes {
        version.push(' ');
        version.push_str(&hash);
    }
    Some(turborepo_lockfiles::Package { key: name, version })
}

fn collect_metadata_nodes<'a>(
    metadata: &'a UvWorkspaceMetadata,
    root: &'a str,
    visited: &mut HashSet<&'a str>,
) -> Result<(), Error> {
    let mut pending = vec![root];
    while let Some(id) = pending.pop() {
        if !visited.insert(id) {
            continue;
        }
        let node = metadata
            .resolution
            .get(id)
            .ok_or_else(|| Error::UnknownMetadataNode(id.to_string()))?;
        pending.extend(
            node.dependencies
                .iter()
                .chain(&node.optional_dependencies)
                .chain(&node.dependency_groups)
                .map(|dependency| dependency.id.as_str()),
        );
    }
    Ok(())
}

fn metadata_closure(
    metadata: &UvWorkspaceMetadata,
    root: &str,
) -> Result<HashSet<turborepo_lockfiles::Package>, Error> {
    let member_ids = metadata
        .members
        .iter()
        .map(|member| member.id.as_str())
        .collect::<HashSet<_>>();
    let mut pending = vec![root];
    let mut visited = HashSet::new();
    let mut packages = HashSet::new();
    while let Some(id) = pending.pop() {
        if !visited.insert(id) {
            continue;
        }
        let node = metadata
            .resolution
            .get(id)
            .ok_or_else(|| Error::UnknownMetadataNode(id.to_string()))?;
        let is_local = node
            .source
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .is_some_and(|source| {
                source.keys().any(|key| {
                    matches!(key.as_str(), "editable" | "virtual" | "directory" | "path")
                })
            });
        if is_local && node.kind == "package" && !member_ids.contains(id) {
            return Err(Error::UnsupportedLocalMetadataNode(id.to_string()));
        }
        if !is_local && let Some(package) = metadata_package_identity(node) {
            packages.insert(package);
        }
        pending.extend(
            node.dependencies
                .iter()
                .chain(&node.optional_dependencies)
                .chain(&node.dependency_groups)
                .map(|dependency| dependency.id.as_str()),
        );
    }
    Ok(packages)
}

/// Per-package external dependency closures from uv's supported metadata API.
fn external_closures(
    metadata: &UvWorkspaceMetadata,
    members: &[String],
) -> Result<HashMap<String, HashSet<turborepo_lockfiles::Package>>, Error> {
    let member_ids = metadata
        .members
        .iter()
        .map(|member| (normalize_name(&member.name), member.id.as_str()))
        .collect::<HashMap<_, _>>();
    members
        .iter()
        .map(|member| {
            let id = member_ids
                .get(member)
                .ok_or_else(|| Error::UnknownMetadataNode(member.clone()))?;
            Ok((member.clone(), metadata_closure(metadata, id)?))
        })
        .collect()
}

fn read_lockfile(repo_root: &AbsoluteSystemPath) -> Result<String, Error> {
    match repo_root.join_component(UV_LOCK).read_to_string() {
        Ok(contents) => Ok(contents),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(Error::MissingLockfile),
        Err(error) => Err(Error::LockfileRead(error)),
    }
}

fn package_resolution(
    package: impl Into<String>,
    identities: &HashSet<turborepo_lockfiles::Package>,
) -> PackageResolution {
    PackageResolution::new(
        package,
        identities.iter().map(|identity| {
            ExternalPackageIdentity::new(identity.key.clone(), identity.version.clone())
        }),
    )
}

// ---------------------------------------------------------------------------
// Prune
// ---------------------------------------------------------------------------

/// Rewrite the workspace root manifest for a pruned repository.
pub fn prune_root_manifest(
    contents: &str,
    kept_dirs: &[String],
    kept_names: &HashSet<String>,
) -> Result<String, Error> {
    let mut document: toml_edit::DocumentMut = contents.parse().map_err(Box::new)?;
    let normalized_kept: HashSet<String> = kept_dirs.iter().map(|dir| normalize_dir(dir)).collect();

    let uv = document
        .get_mut("tool")
        .and_then(|item| item.as_table_like_mut())
        .and_then(|tool| tool.get_mut("uv"))
        .and_then(|item| item.as_table_like_mut())
        .ok_or(Error::NotAWorkspace)?;

    {
        let workspace = uv
            .get_mut("workspace")
            .and_then(|item| item.as_table_like_mut())
            .ok_or(Error::NotAWorkspace)?;
        let mut members = toml_edit::Array::new();
        let mut sorted_dirs = kept_dirs.to_vec();
        sorted_dirs.sort();
        sorted_dirs.dedup();
        for dir in &sorted_dirs {
            members.push(dir.as_str());
        }
        workspace.insert("members", toml_edit::value(members));
        workspace.remove("exclude");
    }

    if let Some(sources) = uv
        .get_mut("sources")
        .and_then(|item| item.as_table_like_mut())
    {
        let removed: Vec<String> = sources
            .iter()
            .filter(|(name, value)| {
                let workspace_target = value
                    .get("workspace")
                    .and_then(|workspace| workspace.as_bool())
                    .unwrap_or(false);
                if workspace_target {
                    return !kept_names.contains(&normalize_name(name));
                }
                value
                    .get("path")
                    .and_then(|path| path.as_str())
                    .is_some_and(|path| !normalized_kept.contains(&normalize_dir(path)))
            })
            .map(|(name, _)| name.to_string())
            .collect();
        for name in removed {
            sources.remove(&name);
        }
    }

    Ok(document.to_string())
}

fn normalize_dir(dir: &str) -> String {
    dir.replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_string()
}

#[derive(Debug)]
struct UvPruneKnowledge {
    domain: crate::prune_knowledge::PruneDomainId,
    lockfile: Result<String, String>,
    root_manifest: String,
    package_directories: HashMap<String, String>,
    root_project_name: Option<String>,
    metadata: Option<UvWorkspaceMetadata>,
}

impl UvPruneKnowledge {
    fn discover(
        repo_root: &AbsoluteSystemPath,
        package_directories: HashMap<String, String>,
        root_project_name: Option<String>,
        lockfile: Result<String, String>,
        metadata: Option<UvWorkspaceMetadata>,
    ) -> Result<Self, Error> {
        let root_manifest = repo_root
            .join_component(PYPROJECT_TOML)
            .read_to_string()
            .map_err(|source| Error::ManifestRead {
                path: repo_root.join_component(PYPROJECT_TOML).to_string(),
                source,
            })?;
        Ok(Self {
            domain: PRUNE_DOMAIN.clone(),
            lockfile,
            root_manifest,
            package_directories,
            root_project_name,
            metadata,
        })
    }
}

impl PruneDomain for UvPruneKnowledge {
    fn id(&self) -> &crate::prune_knowledge::PruneDomainId {
        &self.domain
    }

    fn plan(
        &self,
        kept_packages: &[String],
        _options: &PruneOptions,
    ) -> Result<Option<PrunePlan>, crate::prune_knowledge::Error> {
        if kept_packages.is_empty() {
            return Ok(None);
        }
        let failed = |error: Error| crate::prune_knowledge::Error::Failed(Box::new(error));
        let lockfile = self
            .lockfile
            .as_ref()
            .map_err(|reason| failed(Error::ResolutionUnavailable(reason.clone())))?;
        let requested_packages: HashSet<&str> = kept_packages.iter().map(String::as_str).collect();
        let (kept_packages, members) = if let Some(metadata) = &self.metadata {
            let mut roots = kept_packages.to_vec();
            if let Some(root_project) = &self.root_project_name {
                roots.push(root_project.clone());
            }
            let member_ids = metadata
                .members
                .iter()
                .map(|member| (normalize_name(&member.name), member.id.as_str()))
                .collect::<HashMap<_, _>>();
            let mut reachable = HashSet::new();
            for root in &roots {
                let id = member_ids
                    .get(root)
                    .ok_or_else(|| failed(Error::UnknownMetadataNode(root.clone())))?;
                collect_metadata_nodes(metadata, id, &mut reachable).map_err(failed)?;
            }
            let packages = reachable
                .iter()
                .filter_map(|id| metadata.resolution.get(*id))
                .filter_map(|node| {
                    Some(turborepo_lockfiles::UvPackageKey {
                        name: node.name.clone()?,
                        version: node.version.clone(),
                    })
                })
                .collect::<HashSet<_>>();
            let members = metadata
                .members
                .iter()
                .filter(|member| reachable.contains(member.id.as_str()))
                .map(|member| normalize_name(&member.name))
                .collect::<HashSet<_>>();
            (packages, members)
        } else {
            let members = kept_packages
                .iter()
                .cloned()
                .chain(self.root_project_name.iter().cloned())
                .collect::<HashSet<_>>();
            let mut packages = turborepo_lockfiles::uv_package_keys(lockfile)
                .map_err(|error| failed(Error::Lockfile(error)))?;
            packages.retain(|package| {
                !self
                    .package_directories
                    .contains_key(&normalize_name(&package.name))
                    || members.contains(&normalize_name(&package.name))
            });
            (packages, members)
        };
        let pruned_lock = turborepo_lockfiles::uv_prune_lock(lockfile, &kept_packages, &members)
            .map_err(|error| failed(Error::Lockfile(error)))?;

        let mut kept_dirs = Vec::with_capacity(pruned_lock.members.len());
        let mut kept_names = HashSet::with_capacity(pruned_lock.members.len());
        let mut extra_packages = Vec::new();
        for member in &pruned_lock.members {
            if self.root_project_name.as_deref() == Some(member.as_str()) {
                kept_names.insert(member.clone());
                continue;
            }
            let Some(directory) = self.package_directories.get(member) else {
                tracing::warn!(
                    "uv.lock member {member} is not a discovered workspace package; skipping"
                );
                continue;
            };
            kept_dirs.push(directory.clone());
            kept_names.insert(member.clone());
            if !requested_packages.contains(member.as_str()) {
                extra_packages.push(member.clone());
            }
        }
        let pruned_manifest =
            prune_root_manifest(&self.root_manifest, &kept_dirs, &kept_names).map_err(failed)?;
        Ok(Some(PrunePlan {
            extra_packages,
            files: vec![
                PruneFile::text(UV_LOCK, pruned_lock.lockfile, PruneFileTarget::Project),
                PruneFile::text(PYPROJECT_TOML, pruned_manifest, PruneFileTarget::Project),
            ],
            copies: PRUNE_COPY_PATHS
                .into_iter()
                .map(|path| crate::prune_knowledge::PruneCopy::new(path, PruneFileTarget::Project))
                .collect(),
            patches: Vec::new(),
        }))
    }
}

/// Root files carried into a pruned uv workspace: uv's own configuration and
/// the tool configuration [`hash_input_globs`] treats as task inputs, so tasks
/// in the pruned output see the same configuration they were hashed with.
/// `pyproject.toml` is rewritten separately. `setup.py` and `setup.cfg` are
/// left out: they can configure a root setuptools package whose sources are
/// not carried over, which would break installing the pruned workspace.
const PRUNE_COPY_PATHS: [&str; 14] = [
    ".python-version",
    "uv.toml",
    "ruff.toml",
    ".ruff.toml",
    "mypy.ini",
    ".mypy.ini",
    "pyrightconfig.json",
    ".pytest.ini",
    ".pytest.toml",
    "pytest.ini",
    "pytest.toml",
    "tox.ini",
    "ty.toml",
    "conftest.py",
];

fn uv_change_observation(
    repo_root: &AbsoluteSystemPath,
    package_directories: &[String],
    probe_env: &ProbeEnv,
) -> ChangeObservation {
    let mut observation = ChangeObservation::new()
        .with_rediscovery_file_name(PYPROJECT_TOML)
        .with_resolution_file(UV_LOCK, RESOLUTION_DOMAIN.clone())
        .with_resolution_file(".python-version", RESOLUTION_DOMAIN.clone())
        .with_resolution_file("uv.toml", RESOLUTION_DOMAIN.clone())
        .with_ignore_prefix(".venv")
        .with_ignore_prefix("dist");
    for name in ["VIRTUAL_ENV", "UV_PROJECT_ENVIRONMENT"] {
        if let Some(path) = probe_env
            .var_os(name)
            .map(|path| {
                AbsoluteSystemPathBuf::from_unknown(repo_root, path.to_string_lossy().as_ref())
            })
            .and_then(|path| repo_root.anchor(&path).ok())
            .filter(|path| path.components().next().is_some())
        {
            observation = observation.with_ignore_prefix(path.to_unix().to_string());
        }
    }
    for directory in std::iter::once("").chain(package_directories.iter().map(String::as_str)) {
        for cache in [
            ".ruff_cache",
            ".pytest_cache",
            ".mypy_cache",
            ".pyright",
            ".ty",
            "__pycache__",
        ] {
            observation = observation.with_ignore_prefix(join_prefix(directory, cache));
        }
    }
    observation
}

// ---------------------------------------------------------------------------
// The contributor
// ---------------------------------------------------------------------------

/// The uv repository contributor. Registered during graph construction when
/// `futureFlags.experimentalPythonWorkspaces` is enabled.
pub(crate) struct UvContributor {
    repo_root: AbsoluteSystemPathBuf,
    probe_env: ProbeEnv,
}

impl UvContributor {
    pub(crate) fn new(repo_root: AbsoluteSystemPathBuf) -> Arc<Self> {
        Self::new_with_probe_env(repo_root, ProbeEnv::default())
    }

    pub(crate) fn new_with_probe_env(
        repo_root: AbsoluteSystemPathBuf,
        probe_env: ProbeEnv,
    ) -> Arc<Self> {
        Arc::new(Self {
            repo_root,
            probe_env,
        })
    }

    fn workspace_roots(&self) -> Vec<WorkspaceRoot> {
        self.repo_root
            .join_component(PYPROJECT_TOML)
            .exists()
            .then(|| WorkspaceRoot::new("uv", self.repo_root.clone()))
            .into_iter()
            .collect()
    }
}

/// The plain-data scope inventory behind lazy discovery: every workspace
/// member's name and manifest path, plus the workspace aggregate's name, or
/// `None` when the workspace has no members. Manifest parsing only — no `uv`,
/// Python, or `which` subprocess — and no facts beyond scope identity, which
/// full discovery owns.
type WorkspaceScopeInventory = (Vec<(String, AbsoluteSystemPathBuf)>, String);

fn package_scope_inventory(
    repo_root: &AbsoluteSystemPath,
) -> Result<Option<WorkspaceScopeInventory>, Error> {
    let workspace = discover_workspace_from_manifests(repo_root, false)?;
    if workspace.packages.is_empty() {
        return Ok(None);
    }
    // Mirrors full discovery: a workspace with members must be named so the
    // aggregate scope has an identity.
    let aggregate = workspace.name.ok_or(Error::MissingWorkspaceName)?;
    let members = workspace
        .packages
        .into_iter()
        .map(|package| (package.name, package.manifest_path))
        .collect();
    Ok(Some((members, aggregate)))
}

fn static_source_dependencies(
    source: &toml::Value,
    name: &str,
    base: &AbsoluteSystemPath,
    members: &HashMap<String, AbsoluteSystemPathBuf>,
    dependencies: &mut HashSet<String>,
) -> bool {
    if let Some(sources) = source.as_array() {
        let mut unresolved = false;
        for source in sources {
            unresolved |= static_source_dependencies(source, name, base, members, dependencies);
        }
        return unresolved;
    }
    if source.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
        if members.contains_key(name) {
            dependencies.insert(name.to_string());
            return false;
        }
        return true;
    }
    if let Some(path) = source.get("path").and_then(toml::Value::as_str) {
        let path = AbsoluteSystemPathBuf::from_unknown(base, path);
        if let Some((name, _)) = members
            .iter()
            .find(|(_, directory)| directory.as_std_path() == path.as_std_path())
        {
            dependencies.insert(name.clone());
            return false;
        }
        return true;
    }
    !["git", "url", "index"]
        .iter()
        .any(|key| source.get(key).is_some())
}

#[expect(
    clippy::unwrap_used,
    reason = "discovered pyproject.toml manifests have a parent directory"
)]
fn static_package_dependencies(
    repo_root: &AbsoluteSystemPath,
) -> Result<Vec<crate::static_dependencies::StaticPackageDependencies>, Error> {
    let workspace = discover_workspace_from_manifests(repo_root, false)?;
    if workspace.packages.is_empty() {
        return Ok(Vec::new());
    }
    let root_path = repo_root.join_component(PYPROJECT_TOML);
    let root = PyProjectManifest::load(&root_path)?
        .ok_or_else(|| Error::MissingMemberName(root_path.to_string()))?;
    let members = workspace
        .packages
        .iter()
        .map(|package| {
            (
                package.name.clone(),
                package.manifest_path.parent().unwrap().to_owned(),
            )
        })
        .collect::<HashMap<_, _>>();
    let invalidation_paths = vec![root_path.clone(), repo_root.join_component(UV_LOCK)];
    let mut result = Vec::new();
    for package in workspace.packages {
        let manifest = PyProjectManifest::load(&package.manifest_path)?
            .ok_or_else(|| Error::MissingMemberName(package.manifest_path.to_string()))?;
        let mut unresolved = false;
        let configs = crate::static_dependencies::ancestor_configuration_paths(
            repo_root,
            &package.manifest_path,
            &["uv.toml"],
        );
        let mut package_inputs = invalidation_paths.clone();
        package_inputs.extend(configs.iter().cloned());
        for path in [&root_path, &package.manifest_path].into_iter().chain(
            configs
                .iter()
                .filter(|path| path.exists() || path.as_std_path().is_symlink()),
        ) {
            if path.as_std_path().is_symlink() {
                unresolved = true;
                continue;
            }
            let contents = path
                .read_to_string()
                .map_err(|source| Error::ManifestRead {
                    path: path.to_string(),
                    source,
                })?;
            let document: toml::Value =
                toml::from_str(&contents).map_err(|source| Error::ManifestParse {
                    path: path.to_string(),
                    source: Box::new(source),
                })?;
            if path
                .as_std_path()
                .file_name()
                .and_then(|name| name.to_str())
                == Some("uv.toml")
            {
                unresolved |= [
                    "sources",
                    "workspace",
                    "override-dependencies",
                    "dependency-metadata",
                ]
                .iter()
                .any(|key| document.get(key).is_some());
            }
            unresolved |= document
                .get("project")
                .and_then(|project| project.get("dynamic"))
                .and_then(toml::Value::as_array)
                .is_some_and(|fields| {
                    fields.iter().any(|field| {
                        matches!(
                            field.as_str(),
                            Some("dependencies" | "optional-dependencies")
                        )
                    })
                });
            unresolved |= document
                .get("tool")
                .and_then(|tool| tool.get("uv"))
                .is_some_and(|uv| {
                    uv.get("override-dependencies").is_some()
                        || uv.get("dependency-metadata").is_some()
                });
            unresolved |= document
                .get("tool")
                .and_then(|tool| tool.get("maturin"))
                .and_then(|maturin| maturin.get("manifest-path"))
                .is_some();
        }
        let mut dependencies = HashSet::new();
        let declared = manifest
            .dependencies_with_kind()
            .map(|(dependency, _)| dependency)
            .chain(
                manifest
                    .build_system
                    .iter()
                    .flat_map(|system| system.requires.iter().map(String::as_str)),
            );
        for dependency in declared {
            let Some(name) = pep508_name(dependency).map(normalize_name) else {
                unresolved = true;
                continue;
            };
            let find_source = |manifest: &PyProjectManifest| {
                manifest.uv().and_then(|uv| {
                    uv.sources
                        .iter()
                        .find(|(key, _)| normalize_name(key) == name)
                        .map(|(_, source)| source.clone())
                })
            };
            let (source, base) = match find_source(&manifest) {
                Some(source) => (Some(source), package.manifest_path.parent().unwrap()),
                None => (find_source(&root), repo_root),
            };
            if let Some(source) = source {
                unresolved |=
                    static_source_dependencies(&source, &name, base, &members, &mut dependencies);
            } else if dependency.contains("file:") {
                unresolved = true;
            }
        }
        let mut dependencies = dependencies.into_iter().collect::<Vec<_>>();
        dependencies.sort();
        result.push(crate::static_dependencies::StaticPackageDependencies {
            package: package.name,
            dependencies,
            invalidation_paths: package_inputs,
            invalidation_file_names: vec![PYPROJECT_TOML.to_string()],
            unresolved,
        });
    }
    Ok(result)
}

/// uv's comparison of a changed `uv.lock` against the resolution this
/// generation was built from.
#[derive(Debug)]
pub struct UvResolutionDiff;

impl ResolutionDiff for UvResolutionDiff {
    fn domain(&self) -> &ExternalResolutionDomainId {
        &RESOLUTION_DOMAIN
    }

    fn resolution_file(&self) -> &str {
        UV_LOCK
    }

    /// Selects the packages whose closure contains a lockfile entry that
    /// changed between the two files. uv's closures come from
    /// `uv workspace metadata` for the current lockfile, so a removed entry
    /// cannot be attributed to the closure that used to hold it.
    fn changed_packages(
        &self,
        context: &ResolutionDiffContext<'_>,
        previous_contents: &[u8],
    ) -> Result<Vec<PackageResolutionChange>, ChangedPackagesError> {
        let previous = std::str::from_utf8(previous_contents)
            .map_err(|_| ChangedPackagesError::NonUtf8Lockfile)?;
        let current = context
            .root()
            .join_component(UV_LOCK)
            .read_to_string()
            .map_err(|source| crate::package_manager::Error::Io {
                operation: "changed_packages",
                source,
            })?;
        let changed_names = turborepo_lockfiles::uv_changed_packages(previous, &current)?;
        if changed_names.is_empty() {
            return Ok(Vec::new());
        }
        let domain = context
            .domain()
            .ok_or(ChangedPackagesError::ResolutionUnavailable)?;
        // A conservative domain resolved no closures, so it cannot attribute a
        // changed entry to any package.
        if !matches!(
            domain.data(),
            ExternalResolutionData::Resolved {
                completeness: ResolutionCompleteness::Complete,
                ..
            }
        ) {
            return Err(ChangedPackagesError::ResolutionUnavailable);
        }
        let ExternalResolutionData::Resolved { packages, .. } = domain.data() else {
            return Err(ChangedPackagesError::ResolutionUnavailable);
        };

        let mut changes = Vec::new();
        for resolution in packages {
            let added = resolution
                .identities()
                .iter()
                .filter(|identity| {
                    changed_names.contains(identity.display_name())
                        || changed_names.contains(identity.key())
                })
                .cloned()
                .collect::<Vec<_>>();
            if added.is_empty() {
                continue;
            }
            changes.push(PackageResolutionChange {
                package: resolution.package().to_string(),
                added,
                removed: Vec::new(),
            });
        }
        Ok(changes)
    }
}

impl RepositoryContributor for UvContributor {
    fn discover_static_dependencies(&self) -> toolchain::DiscoverStaticDependenciesFuture<'_> {
        Box::pin(async move {
            turborepo_rayon_compat::block_in_place(|| static_package_dependencies(&self.repo_root))
                .map(Some)
                .map_err(|error| toolchain::Error::Failed(Box::new(error)))
        })
    }

    fn id(&self) -> ToolchainId {
        ToolchainId::PYTHON
    }

    /// The cheap scope inventory for lazy discovery: every workspace member's
    /// name and manifest path, plus the workspace aggregate scope, without
    /// invoking `uv`, Python, `which`, or any other process. Scope identities
    /// match [`RepositoryContributor::discover_packages`] exactly; facts
    /// beyond identity — tasks, relationships, external resolution, hashing,
    /// and prune — stay with full discovery, which remains authoritative
    /// (including its manifest fallback when uv is unavailable).
    fn discover_package_scopes(&self) -> DiscoverPackageScopesFuture<'_> {
        Box::pin(async move {
            let inventory =
                turborepo_rayon_compat::block_in_place(|| package_scope_inventory(&self.repo_root))
                    .map_err(|error| toolchain::Error::Failed(Box::new(error)))?;
            let workspace_roots = self.workspace_roots();
            let Some((members, aggregate)) = inventory else {
                return Ok(DiscoveredPackageScopes::new(Vec::new(), workspace_roots));
            };
            let mut scopes = members
                .into_iter()
                .map(|(name, manifest_path)| DiscoveredPackageScope::new(Some(name), manifest_path))
                .collect::<Vec<_>>();
            scopes.push(
                DiscoveredPackageScope::new(
                    Some(aggregate),
                    self.repo_root.join_component(PYPROJECT_TOML),
                )
                .into_aggregate(),
            );
            Ok(DiscoveredPackageScopes::new(scopes, workspace_roots))
        })
    }

    fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
        Box::pin(async move {
            // Try uv's authoritative view first. Manifest discovery is a
            // fallback, not a prerequisite: differences between uv's workspace
            // semantics and our conservative parser must not reject a workspace
            // whose metadata resolved successfully.
            let exact = turborepo_rayon_compat::block_in_place(|| {
                let metadata = workspace_metadata(&self.repo_root, &self.probe_env)?;
                let workspace = discover_workspace_from_metadata(&self.repo_root, &metadata)?;
                let lockfile = read_lockfile(&self.repo_root)?;
                Ok::<_, Error>((metadata, workspace, lockfile))
            });
            let (metadata, workspace, lockfile, resolution_incomplete) = match exact {
                Ok((metadata, workspace, lockfile)) => {
                    (Some(metadata), workspace, Ok(lockfile), None)
                }
                Err(error) => {
                    let can_prune_without_metadata = matches!(&error, Error::MetadataSpawn(source) if source.kind() == io::ErrorKind::NotFound);
                    let message = error.to_string();
                    // Warn before manifest discovery so that, if the fallback
                    // fails too, the user still learns why exact discovery
                    // was skipped.
                    tracing::warn!(
                        "Unable to resolve uv.lock; using conservative Python task hashing. Run \
                         `uv lock` and commit uv.lock to restore dependency-aware caching: {}",
                        message
                    );
                    // The fallback fails closed on local path sources it
                    // cannot hash, exactly as exact discovery would.
                    let manifest_workspace = turborepo_rayon_compat::block_in_place(|| {
                        let workspace = discover_workspace_from_manifests(&self.repo_root, true)?;
                        reject_unsupported_local_sources(&self.repo_root, &workspace)?;
                        Ok::<_, Error>(workspace)
                    })
                    .map_err(|err| toolchain::Error::Failed(Box::new(err)))?;
                    let raw_lockfile = if can_prune_without_metadata {
                        read_lockfile(&self.repo_root).map_err(|error| error.to_string())
                    } else {
                        Err(message.clone())
                    };
                    (
                        None,
                        manifest_workspace,
                        raw_lockfile,
                        Some(crate::external_resolution::ResolutionIncompleteReason::new(
                            "uv-lockfile-unavailable",
                            message,
                        )),
                    )
                }
            };
            assemble_uv_contribution(
                &self.repo_root,
                workspace,
                metadata,
                lockfile,
                resolution_incomplete,
                self.workspace_roots(),
                &self.probe_env,
                || {
                    turborepo_rayon_compat::block_in_place(|| {
                        toolchain_identities(&self.repo_root, &self.probe_env)
                    })
                },
            )
        })
    }
}

/// Assemble Python packages, task contracts, and resolution/prune facts from
/// observed workspace data. Discovery and toolchain process execution stay in
/// `UvContributor`; tests can supply observations without invoking either.
#[expect(
    clippy::expect_used,
    reason = "PYPROJECT_TOML is a validated static path"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "internal assembly helper takes the observed workspace parts and probe environment"
)]
fn assemble_uv_contribution(
    repo_root: &AbsoluteSystemPath,
    workspace: DiscoveredWorkspace,
    metadata: Option<UvWorkspaceMetadata>,
    lockfile: Result<String, String>,
    resolution_incomplete: Option<crate::external_resolution::ResolutionIncompleteReason>,
    workspace_roots: Vec<WorkspaceRoot>,
    probe_env: &ProbeEnv,
    toolchain_identity: impl FnOnce() -> Result<UvToolchainIdentity, String>,
) -> Result<DiscoveredPackages, toolchain::Error> {
    let packages = workspace.packages;
    if packages.is_empty() {
        return Ok(DiscoveredPackages::new(Vec::new(), workspace_roots));
    }

    // Using Turborepo with Python requires naming the workspace: the
    // synthetic workspace package is a real package (task keys,
    // filters), and every package must have a name. Only enforced
    // when there are members to host — a memberless manifest doesn't
    // demand a name for nothing.
    let workspace_name = workspace
        .name
        .ok_or_else(|| toolchain::Error::Failed(Box::new(Error::MissingWorkspaceName)))?;

    let mut package_directories: HashMap<String, String> = packages
        .iter()
        .map(|package| {
            let directory = package.manifest_path.parent().ok_or_else(|| {
                Error::InvalidMemberManifestPath(package.manifest_path.to_string())
            })?;
            let directory = AnchoredSystemPathBuf::new(repo_root, directory)?;
            Ok((package.name.clone(), directory.to_unix().to_string()))
        })
        .collect::<Result<_, Error>>()
        .map_err(|error| toolchain::Error::Failed(Box::new(error)))?;
    if let Some(root_project) = &workspace.root_project_name {
        package_directories.insert(root_project.clone(), ".".to_string());
    }
    let mut workspace_directories: Vec<String> = packages
        .iter()
        .filter_map(|package| package_directories.get(&package.name).cloned())
        .collect();
    workspace_directories.sort();
    workspace_directories.dedup();
    let change_observation = uv_change_observation(repo_root, &workspace_directories, probe_env);
    let prune_domain = UvPruneKnowledge::discover(
        repo_root,
        package_directories.clone(),
        workspace.root_project_name.clone(),
        lockfile.clone(),
        metadata.clone(),
    )
    .map_err(|error| toolchain::Error::Failed(Box::new(error)))?;

    // Each package contributes its already-classified native
    // internal relationships directly. External dependencies (locked
    // registry/git/URL distributions) participate in each package
    // task's hash through the same external-dependency mechanism JS
    // packages use, scoped to the package's transitive closure — a
    // dependency bump only invalidates packages that actually depend
    // on it.
    let mut closure_members: Vec<String> = packages
        .iter()
        .map(|package| package.name.clone())
        .collect();
    if let Some(root_project) = &workspace.root_project_name {
        closure_members.push(root_project.clone());
    }
    let mut closures = metadata
        .as_ref()
        .map(|metadata| external_closures(metadata, &closure_members))
        .transpose()
        .map_err(|err| toolchain::Error::Failed(Box::new(err)))?
        .unwrap_or_default();
    let toolchain_identity = toolchain_identity();
    if let Err(reason) = &toolchain_identity {
        tracing::warn!(
            "uv task caching is disabled because Turborepo could not identify uv and its Python \
             interpreter: {reason}"
        );
    }
    let toolchain_identity = toolchain_identity.ok();
    let toolchain_identified = toolchain_identity.is_some();
    let toolchain_packages = toolchain_identity
        .as_ref()
        .map(|identity| identity.packages.as_slice())
        .unwrap_or_default();

    // The workspace-scoped closure covers every member plus the root
    // project's own dependencies (when the root is a package).
    let workspace_externals: HashSet<turborepo_lockfiles::Package> = closures
        .values()
        .flatten()
        .cloned()
        .chain(toolchain_packages.iter().cloned())
        .collect();

    let fallback_inputs =
        std::iter::once(
            AnchoredSystemPathBuf::try_from(PYPROJECT_TOML).expect("static path is valid"),
        )
        .chain(packages.iter().filter_map(|package| {
            AnchoredSystemPathBuf::new(repo_root, &package.manifest_path).ok()
        }))
        .collect::<Vec<_>>();
    let mut discovered = Vec::with_capacity(packages.len() + 1);
    let mut resolutions = Vec::with_capacity(packages.len() + 1);
    let mut package_names = Vec::with_capacity(packages.len());
    for package in packages {
        let kind = if package.buildable {
            UvPackageKind::Package
        } else {
            UvPackageKind::VirtualPackage
        };
        let package_directory = package_directories
            .get(&package.name)
            .map_or(".", String::as_str);
        let build_cacheable = toolchain_identity.as_ref().is_some_and(|identity| {
            package
                .bundled_uv_build_requirement
                .as_deref()
                .is_some_and(|requirement| {
                    bundled_uv_build_matches(requirement, &identity.uv_version)
                })
        });
        let native_tasks = python_tasks_for_package(
            PythonTaskContext {
                kind,
                package: &package.name,
                package_directory,
                workspace_directories: &[],
                toolchain_identified,
            },
            &package.quality_plan,
            package.pytest.as_ref(),
            PythonTaskOptions {
                emit_formatter_warning: !workspace.quality_plan.format_homogeneous,
                build_cacheable,
            },
        );
        let task_contract = UvTaskContract::new(kind, &package.name);
        let mut external_dependencies = closures.remove(&package.name).unwrap_or_default();
        if package.quality_plan.uses_root_tools() {
            // Root-owned tools execute against the root environment.
            external_dependencies.extend(workspace_externals.iter().cloned());
        }
        external_dependencies.extend(toolchain_packages.iter().cloned());
        resolutions.push(package_resolution(
            package.name.clone(),
            &external_dependencies,
        ));
        package_names.push(package.name.clone());
        discovered.push(
            DiscoveredPackage::package(Some(package.name), package.manifest_path)
                .with_native_relationships(package.relationships)
                .with_native_tasks(native_tasks)
                .with_task_contract(task_contract.into_scope_contract()),
        );
    }

    // The workspace aggregate, anchored at the root pyproject.toml
    // and named by the user via `[tool.turbo] name`. It depends on
    // every package so `--affected` and dependent-filters propagate
    // package changes to it.
    let workspace_native_tasks = python_tasks_for_package(
        PythonTaskContext {
            kind: UvPackageKind::Workspace,
            package: &workspace_name,
            package_directory: ".",
            workspace_directories: &workspace_directories,
            toolchain_identified,
        },
        &workspace.quality_plan,
        workspace.pytest.as_ref(),
        PythonTaskOptions {
            emit_formatter_warning: true,
            build_cacheable: false,
        },
    );
    let workspace_task_contract = UvTaskContract::workspace(&workspace_name, workspace_directories);
    package_names.sort();
    let workspace_relationships = package_names
        .into_iter()
        .map(|name| Relationship::internal(name, DependencyKind::Production))
        .collect();
    resolutions.push(package_resolution(
        workspace_name.clone(),
        &workspace_externals,
    ));
    discovered.push(
        DiscoveredPackage::aggregate(workspace_name, repo_root.join_component(PYPROJECT_TOML))
            .with_native_relationships(workspace_relationships)
            .with_native_tasks(workspace_native_tasks)
            .with_task_contract(workspace_task_contract.into_scope_contract()),
    );

    let members = resolutions
        .iter()
        .map(|resolution| resolution.package().to_string())
        .collect::<Vec<_>>();
    let resolution = ExternalResolutionDomain::new(
        RESOLUTION_DOMAIN.clone(),
        ToolchainId::PYTHON,
        AnchoredSystemPathBuf::default(),
        members,
        [AnchoredSystemPathBuf::try_from(UV_LOCK)
            .map_err(Error::from)
            .map_err(|error| toolchain::Error::Failed(Box::new(error)))?],
        ExternalResolutionData::Resolved {
            completeness: resolution_incomplete.map_or(
                ResolutionCompleteness::Complete,
                ResolutionCompleteness::Partial,
            ),
            packages: resolutions,
        },
    )
    .with_fallback_inputs(fallback_inputs);
    Ok(DiscoveredPackages::new(discovered, workspace_roots)
        .with_external_resolution(resolution)
        .with_change_observation(change_observation)
        .with_prune_domain(Arc::new(prune_domain)))
}

#[cfg(test)]
mod test {
    use std::ffi::OsString;

    use super::*;
    use crate::package_graph::{PackageName, PackageTaskContext, PackageTaskContextKind};

    #[test]
    fn only_the_managed_uv_inside_the_repository_is_trusted() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let bin = root.as_std_path().join(".turbo/tools/generation-1/bin");
        let host = std::path::Path::new(if cfg!(windows) {
            r"C:\bin\uv"
        } else {
            "/bin/uv"
        });
        assert!(trusted_uv(host, &root, None).is_ok());
        assert!(trusted_uv(&bin.join("uv"), &root, Some(&bin)).is_ok());
        // Repository content, including a lookalike generation, stays untrusted.
        for uv in [
            root.as_std_path().join("uv"),
            root.as_std_path().join(".turbo/tools/generation-2/bin/uv"),
            bin.join("nested/uv"),
        ] {
            assert!(trusted_uv(&uv, &root, Some(&bin)).is_err(), "{uv:?}");
        }
        assert!(trusted_uv(&bin.join("uv"), &root, None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn toolchain_identities_use_probe_env_without_global_state() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        let managed_bin = temp.path().join(".turbo/tools/gen-1/bin");
        let untrusted_bin = temp.path().join(".turbo/tools/gen-2/bin");
        std::fs::create_dir_all(&managed_bin).unwrap();
        std::fs::create_dir_all(&untrusted_bin).unwrap();

        let python_path = managed_bin.join("python3");
        std::fs::write(&python_path, "#!/bin/sh\necho \"Python 3.12.12\"\n").unwrap();
        std::fs::set_permissions(&python_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let uv_script = format!(
            "#!/bin/sh\ncase \"$1\" in\n--version) echo \"uv 0.13.0 ($UV_PYTHON)\" ;;\npython) \
             echo '{}' ;;\n*) exit 1 ;;\nesac\n",
            python_path.display()
        );
        for bin in [&managed_bin, &untrusted_bin] {
            let uv_path = bin.join("uv");
            std::fs::write(&uv_path, &uv_script).unwrap();
            std::fs::set_permissions(&uv_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let managed_path = std::env::join_paths([
            managed_bin.as_path(),
            std::path::Path::new("/usr/bin"),
            std::path::Path::new("/bin"),
        ])
        .unwrap()
        .into_string()
        .unwrap();
        let managed_env = ProbeEnv::from_managed_overrides([
            ("PATH".to_string(), managed_path),
            ("UV_PYTHON".to_string(), "cpython-3.12.12-test".to_string()),
        ]);
        let identity = toolchain_identities(&root, &managed_env).unwrap();
        assert_eq!(
            identity.packages[0].version,
            "uv 0.13.0 (cpython-3.12.12-test)"
        );
        assert!(
            identity.packages[1]
                .version
                .starts_with("Python 3.12.12\nhost:")
        );
        assert!(std::env::var_os("UV_PYTHON").is_none());

        // When PATH puts a non-managed in-repo bin second behind an empty
        // managed bin, trusted_bin does not match and the in-repo uv is rejected.
        let empty_managed = temp.path().join(".turbo/tools/gen-empty/bin");
        std::fs::create_dir_all(&empty_managed).unwrap();
        let untrusted_path = std::env::join_paths([
            empty_managed.as_path(),
            untrusted_bin.as_path(),
            std::path::Path::new("/usr/bin"),
            std::path::Path::new("/bin"),
        ])
        .unwrap()
        .into_string()
        .unwrap();
        let untrusted_env =
            ProbeEnv::from_managed_overrides([("PATH".to_string(), untrusted_path)]);
        let Err(err) = toolchain_identities(&root, &untrusted_env) else {
            panic!("untrusted in-repo uv should be rejected");
        };
        assert!(err.contains("inside the repository"), "{err}");
    }

    #[test]
    fn test_workspace_metadata_external_closures() {
        let metadata: UvWorkspaceMetadata = serde_json::from_value(serde_json::json!({
            "members": [{ "name": "app", "path": "/workspace/app", "id": "app" }],
            "resolution": {
                "app": {
                    "name": "app",
                    "version": "0.1.0",
                    "source": { "editable": "/workspace/app" },
                    "dependencies": [{ "id": "six" }]
                },
                "six": {
                    "name": "six",
                    "version": "1.17.0",
                    "source": { "registry": { "url": "https://pypi.org/simple" } },
                    "dependencies": [],
                    "sdist": { "hashes": { "sha256": "sdist" } },
                    "wheels": [{ "hashes": { "sha256": "wheel" } }]
                }
            }
        }))
        .unwrap();

        let closure = metadata_closure(&metadata, "app").unwrap();
        assert_eq!(closure.len(), 1);
        let package = closure.iter().next().unwrap();
        assert_eq!(package.key, "six");
        assert_eq!(
            package.version,
            "1.17.0 registry+url=https://pypi.org/simple sha256:sdist sha256:wheel"
        );
    }

    struct UvLockObservation {
        root: AbsoluteSystemPathBuf,
        metadata: UvWorkspaceMetadata,
        lockfile: String,
    }

    impl RepositoryContributor for UvLockObservation {
        fn id(&self) -> ToolchainId {
            ToolchainId::PYTHON
        }

        fn discover_packages(&self) -> toolchain::DiscoverPackagesFuture<'_> {
            Box::pin(async move {
                let workspace = discover_workspace_from_manifests(&self.root, false)
                    .map_err(|error| toolchain::Error::Failed(Box::new(error)))?;
                assemble_uv_contribution(
                    &self.root,
                    workspace,
                    Some(self.metadata.clone()),
                    Ok(self.lockfile.clone()),
                    None,
                    vec![WorkspaceRoot::new("uv", self.root.clone())],
                    &ProbeEnv::default(),
                    || Err("fixture has no native toolchain identity".to_string()),
                )
            })
        }

        fn discover_package_scopes(&self) -> toolchain::DiscoverPackageScopesFuture<'_> {
            Box::pin(async move {
                let observed = self.discover_packages().await?;
                Ok(toolchain::DiscoveredPackageScopes::from_full_observation(
                    observed.packages(),
                    observed.workspace_roots(),
                ))
            })
        }
    }

    #[tokio::test]
    async fn injected_uv_lock_observations_scope_dependency_fingerprints() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component(PYPROJECT_TOML)
            .create_with_contents(
                "[tool.turbo]\nname = 'acme'\n[tool.uv.workspace]\nmembers = ['packages/*']\n",
            )
            .unwrap();
        for (name, extra) in [
            (
                "py-app",
                "dependencies = ['py-lib', 'ruff>=0.12']\n[tool.uv.sources]\npy-lib = { workspace \
                 = true }\n",
            ),
            ("py-lib", ""),
        ] {
            let manifest = root.join_components(&["packages", name, PYPROJECT_TOML]);
            manifest.parent().unwrap().create_dir_all().unwrap();
            manifest
                .create_with_contents(format!(
                    "[project]\nname = '{name}'\nversion = '0.1.0'\n{extra}"
                ))
                .unwrap();
        }
        let metadata = |ruff_version: &str| -> UvWorkspaceMetadata {
            serde_json::from_value(serde_json::json!({
                "members": [
                    {"name":"py-app","path":"/workspace/packages/py-app","id":"app"},
                    {"name":"py-lib","path":"/workspace/packages/py-lib","id":"lib"}
                ],
                "resolution": {
                    "app": {
                        "name":"py-app", "version":"0.1.0",
                        "source":{"editable":"/workspace/packages/py-app"},
                        "dependencies":[{"id":"lib"},{"id":"ruff"}]
                    },
                    "lib": {
                        "name":"py-lib", "version":"0.1.0",
                        "source":{"editable":"/workspace/packages/py-lib"},
                        "dependencies":[]
                    },
                    "ruff": {
                        "name":"ruff", "version":ruff_version,
                        "source":{"registry":{"url":"https://pypi.org/simple"}},
                        "dependencies":[],
                        "wheels":[{"hashes":{"sha256":"ruff-wheel"}}]
                    }
                }
            }))
            .unwrap()
        };
        async fn graph_for(
            root: &AbsoluteSystemPathBuf,
            metadata: UvWorkspaceMetadata,
            lockfile: &str,
        ) -> crate::package_graph::PackageGraph {
            crate::package_graph::PackageGraph::builder_optional(root, None)
                .with_package_jsons(Some(HashMap::new()))
                .with_contributor(Arc::new(UvLockObservation {
                    root: root.clone(),
                    metadata,
                    lockfile: lockfile.to_string(),
                }))
                .with_resolution_diff(Arc::new(UvResolutionDiff))
                .build()
                .await
                .unwrap()
        }
        let initial_lock = concat!(
            "version = 1\n",
            "[[package]]\nname = 'py-app'\nversion = '0.1.0'\n",
            "[[package]]\nname = 'py-lib'\nversion = '0.1.0'\n",
            "[[package]]\nname = 'ruff'\nversion = '0.12.0'\n",
        );
        let comment_lock = format!("{initial_lock}\n# metadata only\n");
        let upgraded_lock = initial_lock.replace("version = '0.12.0'", "version = '0.12.1'");
        let before = graph_for(&root, metadata("0.12.0"), initial_lock).await;
        let comment_only = graph_for(&root, metadata("0.12.0"), &comment_lock).await;
        let upgraded = graph_for(&root, metadata("0.12.1"), &upgraded_lock).await;
        let fingerprint = |graph: &crate::package_graph::PackageGraph, name: &str| {
            graph.package_resolution_states()[name]
                .task_hash()
                .expect("resolved package fingerprint")
                .to_string()
        };
        for name in ["py-app", "py-lib", "acme"] {
            assert_eq!(
                fingerprint(&before, name),
                fingerprint(&comment_only, name),
                "metadata-only lockfile edits do not change {name}'s closure"
            );
        }
        assert_ne!(
            fingerprint(&before, "py-app"),
            fingerprint(&upgraded, "py-app")
        );
        assert_ne!(fingerprint(&before, "acme"), fingerprint(&upgraded, "acme"));
        assert_eq!(
            fingerprint(&before, "py-lib"),
            fingerprint(&upgraded, "py-lib")
        );
        assert_eq!(
            before
                .filtering_relationships()
                .transitive_dependencies(&PackageName::from("py-app"))
                .unwrap(),
            [PackageName::from("py-lib")],
            "an unaffected library remains a build prerequisite"
        );

        use crate::change_mapper::{
            ChangeMapper, ChangedResolutionFile, GlobalDepsPackageChangeMapper, LockfileContents,
            PackageChanges,
        };
        let lock_path = AnchoredSystemPathBuf::try_from(UV_LOCK).unwrap();
        let changed = HashSet::from([lock_path.clone()]);
        let classify = |graph: &crate::package_graph::PackageGraph, current: &str| {
            root.join_component(UV_LOCK)
                .create_with_contents(current)
                .unwrap();
            let detector =
                GlobalDepsPackageChangeMapper::new(graph, std::iter::empty::<&str>()).unwrap();
            let mapper = ChangeMapper::new(graph, Vec::new(), detector);
            mapper
                .changed_packages(
                    changed.clone(),
                    LockfileContents::Changed(vec![ChangedResolutionFile {
                        path: lock_path.clone(),
                        previous_contents: initial_lock.as_bytes().to_vec(),
                    }]),
                )
                .unwrap()
        };
        let PackageChanges::Some(comment_only_changes) = classify(&comment_only, &comment_lock)
        else {
            panic!("a lockfile comment must not cause global invalidation");
        };
        assert!(
            comment_only_changes
                .keys()
                .all(|package| package.name == PackageName::Root),
            "metadata-only lock edits must not affect members: {comment_only_changes:?}"
        );
        let PackageChanges::Some(upgrade_changes) = classify(&upgraded, &upgraded_lock) else {
            panic!("a single distribution update must not affect every package");
        };
        let changed_names = upgrade_changes
            .keys()
            .map(|package| package.name.clone())
            .collect::<HashSet<_>>();
        assert!(changed_names.contains(&PackageName::from("py-app")));
        assert!(changed_names.contains(&PackageName::from("acme")));
        assert!(!changed_names.contains(&PackageName::from("py-lib")));

        // The Python domain has no comparison for `.python-version`, so a
        // changed file selects every package the domain owns, including py-lib
        // whose closure did not move.
        let python_version = AnchoredSystemPathBuf::try_from(".python-version").unwrap();
        let detector =
            GlobalDepsPackageChangeMapper::new(&upgraded, std::iter::empty::<&str>()).unwrap();
        let mapper = ChangeMapper::new(&upgraded, Vec::new(), detector);
        let PackageChanges::Some(python_version_changes) = mapper
            .changed_packages(
                HashSet::from([python_version.clone()]),
                LockfileContents::Changed(vec![ChangedResolutionFile {
                    path: python_version,
                    previous_contents: b"3.12".to_vec(),
                }]),
            )
            .unwrap()
        else {
            panic!("an uncompared Python resolution file must stay scoped to its domain");
        };
        let selected: HashSet<&str> = python_version_changes
            .keys()
            .map(|package| package.name.as_str())
            .collect();
        assert_eq!(
            selected,
            HashSet::from(["//", "acme", "py-app", "py-lib"]),
            "an uncompared Python resolution file selects every Python package"
        );

        let unchanged = mapper
            .changed_packages(HashSet::new(), LockfileContents::Unchanged)
            .unwrap();
        let PackageChanges::Some(unchanged) = unchanged else {
            panic!("an unchanged range must stay scoped");
        };
        assert!(
            unchanged.is_empty(),
            "unchanged inputs select nothing: {unchanged:?}"
        );

        std::fs::remove_file(root.join_component(UV_LOCK)).unwrap();
        let fallback = assemble_uv_contribution(
            &root,
            discover_workspace_from_manifests(&root, false).unwrap(),
            None,
            Err("no lockfile".to_string()),
            Some(crate::external_resolution::ResolutionIncompleteReason::new(
                "uv-lockfile-unavailable",
                "no lockfile",
            )),
            vec![WorkspaceRoot::new("uv", root.clone())],
            &ProbeEnv::default(),
            || Err("no uv identity".to_string()),
        )
        .unwrap();
        let (_, _, domains, _, _) = fallback.into_parts();
        let domain = &domains[0];
        assert!(matches!(
            domain.data(),
            ExternalResolutionData::Resolved {
                completeness: ResolutionCompleteness::Partial(reason), ..
            } if reason.code() == "uv-lockfile-unavailable"
        ));
        let fallback_inputs = domain
            .fallback_inputs()
            .iter()
            .map(|path| path.to_unix().to_string())
            .collect::<HashSet<_>>();
        for path in [
            "pyproject.toml",
            "packages/py-app/pyproject.toml",
            "packages/py-lib/pyproject.toml",
        ] {
            assert!(fallback_inputs.contains(path), "missing {path}");
        }
    }

    #[tokio::test]
    async fn conservative_uv_resolution_makes_a_lockfile_change_undetermined() {
        use crate::{
            change_mapper::{
                ChangeMapper, ChangedResolutionFile, GlobalDepsPackageChangeMapper,
                LockfileContents, PackageChanges,
            },
            external_resolution::ResolutionIncompleteReason,
            toolchain::{DiscoverPackageScopesFuture, DiscoverPackagesFuture},
        };

        struct ConservativeUv {
            root: AbsoluteSystemPathBuf,
            lockfile: String,
        }

        impl RepositoryContributor for ConservativeUv {
            fn id(&self) -> ToolchainId {
                ToolchainId::PYTHON
            }

            fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
                Box::pin(async move {
                    let workspace = discover_workspace_from_manifests(&self.root, false)
                        .map_err(|error| toolchain::Error::Failed(Box::new(error)))?;
                    assemble_uv_contribution(
                        &self.root,
                        workspace,
                        None,
                        Ok(self.lockfile.clone()),
                        Some(ResolutionIncompleteReason::new(
                            "uv-lockfile-unavailable",
                            "uv metadata is unavailable",
                        )),
                        vec![WorkspaceRoot::new("uv", self.root.clone())],
                        &ProbeEnv::default(),
                        || Err("fixture has no native toolchain identity".to_string()),
                    )
                })
            }

            fn discover_package_scopes(&self) -> DiscoverPackageScopesFuture<'_> {
                Box::pin(async move {
                    Ok(DiscoveredPackageScopes::from_full_observation(
                        &[],
                        &[WorkspaceRoot::new("uv", self.root.clone())],
                    ))
                })
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component(PYPROJECT_TOML)
            .create_with_contents(
                "[tool.turbo]\nname = 'acme'\n[tool.uv.workspace]\nmembers = ['packages/*']\n",
            )
            .unwrap();
        for name in ["py-app", "py-lib"] {
            let manifest = root.join_components(&["packages", name, PYPROJECT_TOML]);
            manifest.parent().unwrap().create_dir_all().unwrap();
            manifest
                .create_with_contents(format!("[project]\nname = '{name}'\nversion = '0.1.0'\n"))
                .unwrap();
        }
        let previous = concat!(
            "version = 1\n",
            "[[package]]\nname = 'py-app'\nversion = '0.1.0'\n",
            "[[package]]\nname = 'ruff'\nversion = '0.11.0'\n",
        );
        let current = previous.replace("0.11.0", "0.12.0");
        root.join_component(UV_LOCK)
            .create_with_contents(&current)
            .unwrap();

        let graph = crate::package_graph::PackageGraph::builder_optional(&root, None)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(ConservativeUv {
                root: root.clone(),
                lockfile: current.clone(),
            }))
            .with_resolution_diff(Arc::new(UvResolutionDiff))
            .build()
            .await
            .unwrap();
        let detector =
            GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>()).unwrap();
        let mapper = ChangeMapper::new(&graph, Vec::new(), detector);
        let lock_path = AnchoredSystemPathBuf::try_from(UV_LOCK).unwrap();
        let changes = mapper
            .changed_packages(
                HashSet::from([lock_path.clone()]),
                LockfileContents::Changed(vec![ChangedResolutionFile {
                    path: lock_path,
                    previous_contents: previous.as_bytes().to_vec(),
                }]),
            )
            .unwrap();

        assert!(
            matches!(
                changes,
                PackageChanges::All(
                    crate::change_mapper::AllPackageChangeReason::LockfileChangeDetectionFailed
                )
            ),
            "a lockfile change no closure can explain must be undetermined, not empty: {changes:?}"
        );

        let comment_only_previous = format!("# leading comment\n{current}");
        let lock_path = AnchoredSystemPathBuf::try_from(UV_LOCK).unwrap();
        let PackageChanges::Some(comment_only_changes) = mapper
            .changed_packages(
                HashSet::from([lock_path.clone()]),
                LockfileContents::Changed(vec![ChangedResolutionFile {
                    path: lock_path,
                    previous_contents: comment_only_previous.into_bytes(),
                }]),
            )
            .unwrap()
        else {
            panic!("a comment-only lockfile diff must not cause global invalidation");
        };
        assert!(
            comment_only_changes
                .keys()
                .all(|package| package.name == PackageName::Root),
            "a comment-only lockfile diff needs no closures and must not affect members: \
             {comment_only_changes:?}"
        );
    }

    #[test]
    fn test_workspace_metadata_unknown_node_errors() {
        let metadata = UvWorkspaceMetadata {
            members: Vec::new(),
            resolution: HashMap::new(),
        };
        assert!(matches!(
            metadata_closure(&metadata, "missing"),
            Err(Error::UnknownMetadataNode(node)) if node == "missing"
        ));
    }

    #[test]
    fn test_workspace_metadata_rejects_non_workspace_local_dependency() {
        let metadata: UvWorkspaceMetadata = serde_json::from_value(serde_json::json!({
            "members": [{ "name": "app", "path": "/workspace/app", "id": "app" }],
            "resolution": {
                "app": {
                    "name": "app",
                    "kind": "package",
                    "source": { "editable": "/workspace/app" },
                    "dependencies": [{ "id": "shared" }]
                },
                "shared": {
                    "name": "shared",
                    "kind": "package",
                    "source": { "directory": "/shared" },
                    "dependencies": []
                }
            }
        }))
        .unwrap();
        assert!(matches!(
            metadata_closure(&metadata, "app"),
            Err(Error::UnsupportedLocalMetadataNode(node)) if node == "shared"
        ));
    }

    fn resolved_args(
        task: &crate::native_tasks::NativeTask,
        pass_through: &[&str],
    ) -> Vec<OsString> {
        let repo_root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let context = PackageTaskContext::new_for_test(
            PackageName::from("app"),
            &repo_root,
            turbopath::AnchoredSystemPath::new("packages/app").unwrap(),
            PackageTaskContextKind::Package,
            None,
        );
        let binary = std::path::Path::new(if cfg!(windows) {
            r"C:\bin\uv.exe"
        } else {
            "/bin/uv"
        });
        let pass_through = pass_through
            .iter()
            .map(|argument| (*argument).to_string())
            .collect::<Vec<_>>();

        crate::native_tasks::resolve_task_command(
            &context,
            task,
            None,
            None,
            Some(binary),
            Some(&pass_through),
            None,
        )
        .unwrap()
        .unwrap()
        .args
    }

    #[test]
    fn test_normalize_name() {
        assert_eq!(normalize_name("Django"), "django");
        assert_eq!(normalize_name("My_Package"), "my-package");
        assert_eq!(normalize_name("a.b--c__d"), "a-b-c-d");
        assert_eq!(normalize_name("already-normal"), "already-normal");
        assert_eq!(normalize_name(""), "");
    }

    #[test]
    fn test_dist_name() {
        assert_eq!(dist_name("py-app"), "py_app");
        assert_eq!(dist_name("single"), "single");
    }

    #[test]
    fn test_pep508_name() {
        assert_eq!(pep508_name("requests"), Some("requests"));
        assert_eq!(pep508_name("requests>=2.31"), Some("requests"));
        assert_eq!(pep508_name("requests[socks]>=2.31"), Some("requests"));
        assert_eq!(
            pep508_name("typing-extensions ; python_version < '3.12'"),
            Some("typing-extensions")
        );
        assert_eq!(pep508_name("My_Package (>=1.0)"), Some("My_Package"));
        assert_eq!(
            pep508_name("pkg @ https://example.com/pkg.whl"),
            Some("pkg")
        );
        assert_eq!(pep508_name(""), None);
        assert_eq!(pep508_name(">=1.0"), None);
    }

    #[test]
    fn test_tool_declaration_sources() {
        let manifest: PyProjectManifest = toml::from_str(
            r#"
[project]
dependencies = ["ruff>=0.12"]

[dependency-groups]
types = ["mypy"]

[tool.uv]
dev-dependencies = ["black"]
"#,
        )
        .unwrap();

        let declarations = manifest.tool_declarations(DeclarationOwner::Root);
        assert_eq!(
            declarations.0[&PythonTool::Ruff],
            ToolDeclaration {
                owner: DeclarationOwner::Root,
                group: None,
            }
        );
        assert_eq!(
            declarations.0[&PythonTool::Mypy]
                .group
                .as_ref()
                .unwrap()
                .name,
            "types"
        );
        let legacy = declarations.0[&PythonTool::Black].group.as_ref().unwrap();
        assert_eq!(legacy.name, "dev");
        assert!(legacy.is_default);
    }

    #[test]
    fn test_tool_declaration_recursive_includes_use_declaring_group() {
        let manifest: PyProjectManifest = toml::from_str(
            r#"
[dependency-groups]
dev = [{ include-group = "quality" }]
quality = [{ include-group = "typing" }, "ruff"]
typing = ["mypy", { include-group = "missing" }]
"#,
        )
        .unwrap();

        let declarations = manifest.tool_declarations(DeclarationOwner::Member);
        for tool in [PythonTool::Ruff, PythonTool::Mypy] {
            let declaration = &declarations.0[&tool];
            assert_eq!(declaration.owner, DeclarationOwner::Member);
            assert_eq!(declaration.group.as_ref().unwrap().name, "dev");
            assert!(declaration.group.as_ref().unwrap().is_default);
        }
    }

    #[test]
    fn test_tool_declaration_include_cycles_terminate() {
        let manifest: PyProjectManifest = toml::from_str(
            r#"
[dependency-groups]
dev = [{ include-group = "quality" }]
quality = ["black", { include-group = "dev" }]
self-cycle = ["pyright", { include-group = "self-cycle" }]
"#,
        )
        .unwrap();

        let declarations = manifest.tool_declarations(DeclarationOwner::Member);
        let black = declarations.0[&PythonTool::Black].group.as_ref().unwrap();
        assert_eq!(black.name, "dev");
        assert!(black.is_default);
        assert_eq!(
            declarations.0[&PythonTool::Pyright]
                .group
                .as_ref()
                .unwrap()
                .name,
            "self-cycle"
        );
    }

    /// Each group includes the next one twice, so the cheapest manifest that
    /// reaches `ruff` has 2^40 paths to it. Resolved per group, the walk
    /// costs the manifest; resolved per path, this test never returns.
    #[test]
    fn test_tool_declaration_include_dag_resolves_each_group_once() {
        let depth = 40;
        let mut text = String::from("[dependency-groups]\n");
        for level in 0..depth {
            let included = level + 1;
            text.push_str(&format!(
                "g{level} = [{{ include-group = \"g{included}\" }}, {{ include-group = \
                 \"g{included}\" }}]\n"
            ));
        }
        text.push_str(&format!("g{depth} = [\"ruff\"]\n"));

        let manifest: PyProjectManifest = toml::from_str(&text).unwrap();
        let declarations = manifest.tool_declarations(DeclarationOwner::Member);

        assert_eq!(
            declarations.0.keys().copied().collect::<Vec<_>>(),
            [PythonTool::Ruff]
        );
        assert_eq!(
            declarations.0[&PythonTool::Ruff]
                .group
                .as_ref()
                .unwrap()
                .name,
            "g0"
        );
    }

    #[test]
    fn test_tool_declaration_names_are_normalized() {
        let manifest: PyProjectManifest = toml::from_str(
            r#"
[project]
dependencies = [
  "RuFf[format]>=0.12",
  "BLACK @ https://example.com/black.whl",
  "MyPy (>=1.0)",
  "TY",
  "PyRight",
  "PyTest",
  "not-a-tool",
]
"#,
        )
        .unwrap();

        let declarations = manifest.tool_declarations(DeclarationOwner::Member);
        assert_eq!(
            declarations.0.keys().copied().collect::<Vec<_>>(),
            [
                PythonTool::Ruff,
                PythonTool::Black,
                PythonTool::Mypy,
                PythonTool::Ty,
                PythonTool::Pyright,
                PythonTool::Pytest,
            ]
        );
    }

    #[test]
    fn test_optional_only_tool_declarations_are_excluded() {
        let manifest: PyProjectManifest = toml::from_str(
            r#"
[project.optional-dependencies]
quality = ["ruff", "black", "mypy", "pytest"]
"#,
        )
        .unwrap();

        assert!(
            manifest
                .tool_declarations(DeclarationOwner::Member)
                .0
                .is_empty()
        );
    }

    #[test]
    fn test_marker_qualified_tool_declarations_are_excluded() {
        let manifest: PyProjectManifest = toml::from_str(
            r#"
[project]
dependencies = ["ruff; python_version >= '3.12'", "pytest; python_version >= '3.12'"]

[dependency-groups]
types = ["mypy ; platform_system == 'Linux'"]

[tool.uv]
dev-dependencies = ["black; implementation_name == 'cpython'"]
"#,
        )
        .unwrap();

        assert!(
            manifest
                .tool_declarations(DeclarationOwner::Member)
                .0
                .is_empty()
        );
    }

    #[test]
    fn test_legacy_dev_declaration_respects_default_groups() {
        let default_manifest: PyProjectManifest =
            toml::from_str("[tool.uv]\ndev-dependencies = ['ruff']\n").unwrap();
        let disabled_manifest: PyProjectManifest =
            toml::from_str("[tool.uv]\ndev-dependencies = ['ruff']\ndefault-groups = []\n")
                .unwrap();

        let declaration = |manifest: &PyProjectManifest| {
            manifest
                .tool_declarations(DeclarationOwner::Member)
                .0
                .remove(&PythonTool::Ruff)
                .unwrap()
        };
        assert!(declaration(&default_manifest).group.unwrap().is_default);
        assert!(!declaration(&disabled_manifest).group.unwrap().is_default);
    }

    #[test]
    fn test_configured_default_groups() {
        let listed: PyProjectManifest = toml::from_str(
            r#"
[dependency-groups]
quality = ["ruff"]
types = ["mypy"]

[tool.uv]
default-groups = ["quality"]
"#,
        )
        .unwrap();
        let declarations = listed.tool_declarations(DeclarationOwner::Member);
        assert!(
            declarations.0[&PythonTool::Ruff]
                .group
                .as_ref()
                .unwrap()
                .is_default
        );
        assert!(
            !declarations.0[&PythonTool::Mypy]
                .group
                .as_ref()
                .unwrap()
                .is_default
        );

        let all: PyProjectManifest = toml::from_str(
            "[dependency-groups]\nquality = ['ruff']\n[tool.uv]\ndev-dependencies = \
             ['black']\ndefault-groups = 'all'\n",
        )
        .unwrap();
        assert!(
            all.tool_declarations(DeclarationOwner::Member)
                .0
                .values()
                .all(|declaration| declaration.group.as_ref().unwrap().is_default)
        );
    }

    #[test]
    fn test_quality_plan_root_defaults_and_member_role_overrides() {
        let root: PyProjectManifest = toml::from_str(
            r#"
[project]
dependencies = ["ruff", "mypy", "ty"]
"#,
        )
        .unwrap();
        let member: PyProjectManifest = toml::from_str(
            r#"
[project]
dependencies = ["black"]

[dependency-groups]
types = ["pyright"]
"#,
        )
        .unwrap();
        let root = root.tool_declarations(DeclarationOwner::Root);
        let member = member.tool_declarations(DeclarationOwner::Member);
        let plan = QualityPlan::effective(&root, &member);

        assert_eq!(
            plan.lint.keys().copied().collect::<Vec<_>>(),
            [PythonTool::Ruff]
        );
        assert_eq!(
            plan.format.keys().copied().collect::<Vec<_>>(),
            [PythonTool::Black]
        );
        assert_eq!(
            plan.check.keys().copied().collect::<Vec<_>>(),
            [PythonTool::Pyright]
        );
        assert_eq!(plan.lint[&PythonTool::Ruff].owner, ExecutionOwner::Root);
        assert_eq!(
            plan.format[&PythonTool::Black].owner,
            ExecutionOwner::Member
        );
        assert_eq!(
            plan.check[&PythonTool::Pyright]
                .group
                .as_ref()
                .map(|group| group.name.as_str()),
            Some("types")
        );
        assert!(plan.uses_root_tools());

        let inherited = QualityPlan::effective(&root, &ToolDeclarations::default());
        assert_eq!(
            inherited.format.keys().copied().collect::<Vec<_>>(),
            [PythonTool::Ruff]
        );
        assert_eq!(
            inherited.check.keys().copied().collect::<Vec<_>>(),
            [PythonTool::Mypy, PythonTool::Ty]
        );
        assert!(
            inherited
                .check
                .values()
                .all(|execution| execution.owner == ExecutionOwner::Root)
        );
    }

    #[test]
    fn test_homogeneous_and_heterogeneous_quality_plans() {
        let declarations = |contents: &str| {
            toml::from_str::<PyProjectManifest>(contents)
                .unwrap()
                .tool_declarations(DeclarationOwner::Member)
        };
        let ruff = declarations("[project]\ndependencies=['ruff']\n");
        let black = declarations("[project]\ndependencies=['black']\n");
        let quality_group = declarations("[dependency-groups]\nquality=['ruff']\n");
        let other_group = declarations("[dependency-groups]\nother=['ruff']\n");
        let effective = |member: &ToolDeclarations| {
            QualityPlan::effective(&ToolDeclarations::default(), member)
        };

        let member_owned = QualityPlan::homogeneous(&[effective(&ruff), effective(&ruff)]);
        assert!(member_owned.lint_homogeneous);
        assert!(member_owned.format_homogeneous);
        assert_eq!(
            member_owned.lint[&PythonTool::Ruff].owner,
            ExecutionOwner::AllMembers
        );

        let grouped =
            QualityPlan::homogeneous(&[effective(&quality_group), effective(&quality_group)]);
        assert_eq!(
            grouped.lint[&PythonTool::Ruff]
                .group
                .as_ref()
                .map(|group| group.name.as_str()),
            Some("quality")
        );
        let incompatible_groups =
            QualityPlan::homogeneous(&[effective(&quality_group), effective(&other_group)]);
        assert!(!incompatible_groups.lint_homogeneous);

        let different_tools = QualityPlan::homogeneous(&[effective(&ruff), effective(&black)]);
        assert!(!different_tools.lint_homogeneous);
        assert!(!different_tools.format_homogeneous);
        assert!(different_tools.check_homogeneous);

        let root_manifest: PyProjectManifest =
            toml::from_str("[project]\ndependencies=['ruff']\n").unwrap();
        let root = root_manifest.tool_declarations(DeclarationOwner::Root);
        let root_owned = QualityPlan::effective(&root, &ToolDeclarations::default());
        let root_workspace = QualityPlan::homogeneous(&[root_owned.clone(), root_owned.clone()]);
        assert_eq!(
            root_workspace.lint[&PythonTool::Ruff].owner,
            ExecutionOwner::Root
        );
        assert!(root_workspace.uses_root_tools());

        let mixed_owners = QualityPlan::homogeneous(&[root_owned, effective(&ruff)]);
        assert!(!mixed_owners.lint_homogeneous);
        assert!(!mixed_owners.format_homogeneous);
    }

    fn write_workspace(root: &AbsoluteSystemPath) {
        root.join_component(PYPROJECT_TOML)
            .create_with_contents(
                r#"
[project]
name = "root-project"
version = "0.1.0"
dependencies = ["py-app", "mypy"]

[tool.turbo]
name = "acme"

[tool.uv.workspace]
members = ["packages/*"]
exclude = ["packages/skipped"]

[tool.uv.sources]
py-app = { workspace = true }
"#,
            )
            .unwrap();
        for (dir, contents) in [
            (
                "py-app",
                r#"
[project]
name = "py-app"
version = "0.1.0"
dependencies = ["py-lib", "click>=8.1", "ruff"]

[dependency-groups]
dev = ["pytest>=8", "py-lib"]

[tool.uv.sources]
py-lib = { workspace = true }
"#,
            ),
            (
                "py-lib",
                r#"
[project]
name = "Py_Lib"
version = "0.1.0"
dependencies = ["six>=1.16"]
"#,
            ),
            (
                "skipped",
                r#"
[project]
name = "skipped"
version = "0.1.0"
"#,
            ),
        ] {
            let package_dir = root.join_components(&["packages", dir]);
            package_dir.create_dir_all().unwrap();
            package_dir
                .join_component(PYPROJECT_TOML)
                .create_with_contents(contents)
                .unwrap();
        }
    }

    /// Supplies manifest observations to the production assembly boundary,
    /// without asking uv or Python for metadata or toolchain identity.
    struct ObservedUvContributor {
        root: AbsoluteSystemPathBuf,
    }

    impl RepositoryContributor for ObservedUvContributor {
        fn id(&self) -> ToolchainId {
            ToolchainId::PYTHON
        }

        fn discover_packages(&self) -> toolchain::DiscoverPackagesFuture<'_> {
            Box::pin(async move {
                let workspace = discover_workspace_from_manifests(&self.root, false)
                    .map_err(|error| toolchain::Error::Failed(Box::new(error)))?;
                assemble_uv_contribution(
                    &self.root,
                    workspace,
                    None,
                    Err("fixture has no lockfile".to_string()),
                    Some(crate::external_resolution::ResolutionIncompleteReason::new(
                        "uv-fixture",
                        "no lockfile",
                    )),
                    vec![WorkspaceRoot::new("uv", self.root.clone())],
                    &ProbeEnv::default(),
                    || Err("fixture omits native toolchain identity".to_string()),
                )
            })
        }

        fn discover_package_scopes(&self) -> toolchain::DiscoverPackageScopesFuture<'_> {
            Box::pin(async move {
                let observed = self.discover_packages().await?;
                Ok(toolchain::DiscoveredPackageScopes::from_full_observation(
                    observed.packages(),
                    observed.workspace_roots(),
                ))
            })
        }
    }

    #[tokio::test]
    async fn observed_uv_workspace_builds_native_graph_and_quality_plan_without_uv() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        write_workspace(&root);
        for (manifest, extra) in [
            (
                root.join_component(PYPROJECT_TOML),
                "\n[dependency-groups]\ndev = ['pytest', 'ruff']\n",
            ),
            (
                root.join_components(&["packages", "py-app", PYPROJECT_TOML]),
                "\n[build-system]\nrequires = ['uv_build>=0.12']\nbuild-backend = 'uv_build'\n",
            ),
            (
                root.join_components(&["packages", "py-lib", PYPROJECT_TOML]),
                "\n[dependency-groups]\ndev = ['black', 'mypy']\n",
            ),
        ] {
            let contents = manifest.read_to_string().unwrap();
            manifest
                .create_with_contents(format!("{contents}{extra}"))
                .unwrap();
        }
        let contributor = Arc::new(ObservedUvContributor { root: root.clone() });
        let observed = contributor.discover_packages().await.unwrap();
        let names = observed
            .packages()
            .iter()
            .map(|package| package.name().unwrap())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(
            names,
            ["py-app", "py-lib", "acme"]
                .into_iter()
                .collect::<std::collections::HashSet<_>>()
        );

        let graph = crate::package_graph::PackageGraph::builder_optional(&root, None)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(contributor)
            .build()
            .await
            .unwrap();
        assert!(!graph.has_root_javascript_scope());
        let task = |name: &str, task: &str| {
            let context = graph
                .package_task_context(&PackageName::from(name))
                .unwrap_or_else(|| panic!("missing {name} scope"));
            context
                .native_tasks()
                .get(task)
                .map(|task| task.display().map(str::to_string))
        };
        assert_eq!(
            task("py-app", "build"),
            Some(Some("uv build --package=py-app".to_string()))
        );
        assert_eq!(task("py-lib", "build"), Some(None));
        assert_eq!(task("acme", "build"), Some(None));
        let aggregate = graph
            .package_task_context(&PackageName::from("acme"))
            .unwrap();
        assert!(
            !aggregate
                .native_tasks()
                .get("build")
                .unwrap()
                .participates()
        );
        assert_eq!(
            task("acme", "test"),
            Some(Some(
                "uv run --active --frozen --all-packages pytest".to_string()
            ))
        );
        assert!(task("py-app", "test").is_some());
        assert!(task("py-lib", "test").is_none());
        assert!(task("acme", "check:mypy").is_some());
        assert!(task("py-app", "lint:ruff").is_some());
        assert!(task("py-app", "format:ruff").is_some());
        assert_eq!(
            task("py-lib", "format:black"),
            Some(Some(
                "uv run --active --frozen --package py-lib black packages/py-lib".to_string()
            ))
        );
        assert!(task("py-lib", "check:mypy").is_some());
        assert_eq!(task("acme", "lint:ruff"), Some(None));
        assert_eq!(
            task("py-app", "lint:ruff"),
            Some(Some(
                "uv run --active --frozen --package py-app ruff check packages/py-app".to_string()
            ))
        );
        assert!(
            !aggregate
                .native_tasks()
                .get("format")
                .unwrap()
                .participates()
        );
        assert_eq!(
            graph
                .filtering_relationships()
                .transitive_dependencies(&PackageName::from("acme"))
                .unwrap(),
            [PackageName::from("py-app"), PackageName::from("py-lib")]
        );
    }

    #[test]
    fn test_manifest_fallback_discovers_internal_relationships() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        write_workspace(&root);
        let workspace = discover_workspace_from_manifests(&root, true).unwrap();
        assert_eq!(
            workspace
                .packages
                .iter()
                .map(|package| package.name.as_str())
                .collect::<Vec<_>>(),
            ["py-app", "py-lib"]
        );
        let py_app = &workspace.packages[0];
        assert_eq!(py_app.relationships.len(), 2);
        assert!(
            py_app
                .relationships
                .iter()
                .all(|relationship| relationship.declaration_name() == "py-lib"
                    && relationship.orders_tasks())
        );
    }

    #[test_case::test_case("services/group", &["api", "web"] ; "excluded parent keeps children")]
    #[test_case::test_case("./services/group", &["api", "web"] ; "dot slash prefix")]
    #[test_case::test_case("services/group/", &["api", "web"] ; "trailing slash")]
    #[test_case::test_case("services/g*", &["web"] ; "star matches nested member")]
    #[test_case::test_case("services/*", &[] ; "star crosses separators")]
    fn test_manifest_discovery_matches_uv_exclusions(exclude: &str, expected: &[&str]) {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        root.join_component(PYPROJECT_TOML)
            .create_with_contents(format!(
                "[tool.turbo]\nname = \"acme\"\n\n[tool.uv.workspace]\nmembers = [\"services/*\", \
                 \"services/group/*\"]\nexclude = [\"{exclude}\"]\n"
            ))
            .unwrap();
        for (dir, name) in [
            (&["services", "web"][..], "web"),
            (&["services", "group", "api"], "api"),
        ] {
            let package_dir = root.join_components(dir);
            package_dir.create_dir_all().unwrap();
            package_dir
                .join_component(PYPROJECT_TOML)
                .create_with_contents(format!(
                    "[project]\nname = \"{name}\"\nversion = \"0.1.0\"\n"
                ))
                .unwrap();
        }
        let workspace = discover_workspace_from_manifests(&root, false).unwrap();
        assert_eq!(
            workspace
                .packages
                .iter()
                .map(|package| package.name.as_str())
                .collect::<Vec<_>>(),
            expected
        );
    }

    /// Writes a two-member workspace (`core`, `util`) with no uv.lock, where
    /// `core` depends on `helper` through the given member and root
    /// `[tool.uv.sources]` tables.
    fn manifest_fallback_sources(member_sources: &str, root_sources: &str) -> Result<(), Error> {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        root.join_component(PYPROJECT_TOML)
            .create_with_contents(format!(
                "[tool.turbo]\nname = \"acme\"\n\n[tool.uv.workspace]\nmembers = \
                 [\"packages/*\"]\n\n[tool.uv.sources]\n{root_sources}\n"
            ))
            .unwrap();
        for (dir, contents) in [
            (
                "core",
                format!(
                    "[project]\nname = \"core\"\nversion = \"0.1.0\"\ndependencies = \
                     [\"helper>=1\"]\n\n[tool.uv.sources]\n{member_sources}\n"
                ),
            ),
            (
                "util",
                "[project]\nname = \"util\"\nversion = \"0.1.0\"\n".to_string(),
            ),
        ] {
            let manifest = root.join_components(&["packages", dir, PYPROJECT_TOML]);
            manifest.ensure_dir().unwrap();
            manifest.create_with_contents(contents).unwrap();
        }
        let vendored = root.join_components(&["vendor", "helper", PYPROJECT_TOML]);
        vendored.ensure_dir().unwrap();
        vendored
            .create_with_contents("[project]\nname = \"helper\"\nversion = \"0.1.0\"\n")
            .unwrap();
        let workspace = discover_workspace_from_manifests(&root, true).unwrap();
        reject_unsupported_local_sources(&root, &workspace)
    }

    #[test]
    fn test_manifest_fallback_rejects_non_member_path_sources() {
        for (member_sources, root_sources, declared_in) in [
            (
                "helper = { path = \"../../vendor/helper\", editable = true }",
                "",
                "packages/core",
            ),
            ("", "helper = { path = \"vendor/helper\" }", ""),
            (
                "helper = [{ path = \"../../vendor/helper\", marker = \"sys_platform == 'linux'\" \
                 }, { index = \"pypi\" }]",
                "",
                "packages/core",
            ),
        ] {
            let result = manifest_fallback_sources(member_sources, root_sources);
            let Err(Error::UnsupportedLocalPathSource {
                manifest,
                dependency,
                ..
            }) = result
            else {
                panic!(
                    "expected a local path source error for {member_sources}{root_sources}, got \
                     {result:?}"
                );
            };
            assert_eq!(dependency, "helper");
            let manifest = std::path::PathBuf::from(manifest);
            assert!(
                manifest.parent().unwrap().ends_with(declared_in),
                "{manifest:?} must declare the source"
            );
        }
    }

    #[test]
    fn test_manifest_fallback_rejects_local_file_direct_references() {
        for (requirement, rejected) in [
            ("helper @ file:///opt/vendor/helper", true),
            (
                "helper[cli] @ file:///opt/vendor/helper ; python_version >= '3.11'",
                true,
            ),
            ("helper @ FILE:///opt/vendor/helper", true),
            ("helper @ git+https://example.com/helper@v1", false),
            ("helper>=1", false),
        ] {
            let tempdir = tempfile::tempdir().unwrap();
            let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
            root.join_component(PYPROJECT_TOML)
                .create_with_contents(
                    "[tool.turbo]\nname = \"acme\"\n\n[tool.uv.workspace]\nmembers = \
                     [\"packages/*\"]\n",
                )
                .unwrap();
            let manifest = root.join_components(&["packages", "core", PYPROJECT_TOML]);
            manifest.ensure_dir().unwrap();
            manifest
                .create_with_contents(format!(
                    "[project]\nname = \"core\"\nversion = \"0.1.0\"\ndependencies = \
                     [\"{requirement}\"]\n"
                ))
                .unwrap();
            let workspace = discover_workspace_from_manifests(&root, true).unwrap();
            let result = reject_unsupported_local_sources(&root, &workspace);
            assert_eq!(
                matches!(result, Err(Error::UnsupportedLocalPathSource { .. })),
                rejected,
                "{requirement}: {result:?}"
            );
        }
    }

    #[test]
    fn test_manifest_fallback_source_overrides_local_file_reference() {
        for (member_sources, root_sources, rejected) in [
            ("util = { workspace = true }", "", false),
            ("", "util = { workspace = true }", false),
            (
                "util = { workspace = true }",
                "util = { path = \"vendor/util\" }",
                false,
            ),
            (
                "util = { index = \"pypi\" }",
                "util = { path = \"vendor/util\" }",
                false,
            ),
            (
                "util = { git = \"https://example.com/util.git\" }",
                "",
                false,
            ),
            (
                "",
                "util = { url = \"https://example.com/util-1.0.tar.gz\" }",
                false,
            ),
            (
                "util = { path = \"../../vendor/util\" }",
                "util = { workspace = true }",
                true,
            ),
            ("", "util = { path = \"vendor/util\" }", true),
        ] {
            let tempdir = tempfile::tempdir().unwrap();
            let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
            root.join_component(PYPROJECT_TOML)
                .create_with_contents(format!(
                    "[tool.turbo]\nname = \"acme\"\n\n[tool.uv.workspace]\nmembers = \
                     [\"packages/*\"]\n\n[tool.uv.sources]\n{root_sources}\n"
                ))
                .unwrap();
            for (name, dependencies) in [
                (
                    "core",
                    format!(
                        "dependencies = [\"util @ file:///nonexistent/vendor/util\"]\n\n\
                         [tool.uv.sources]\n{member_sources}\n"
                    ),
                ),
                ("util", String::new()),
            ] {
                let manifest = root.join_components(&["packages", name, PYPROJECT_TOML]);
                manifest.ensure_dir().unwrap();
                manifest
                    .create_with_contents(format!(
                        "[project]\nname = \"{name}\"\nversion = \"0.1.0\"\n{dependencies}"
                    ))
                    .unwrap();
            }
            let workspace = discover_workspace_from_manifests(&root, true).unwrap();
            let result = reject_unsupported_local_sources(&root, &workspace);
            if rejected {
                let Err(Error::UnsupportedLocalPathSource { path, .. }) = result else {
                    panic!("expected a local path source error, got {result:?}");
                };
                assert!(path.ends_with("vendor/util"), "{path}");
                assert!(!path.starts_with("file:"), "{path}");
            } else {
                assert!(result.is_ok(), "{member_sources}{root_sources}: {result:?}");
            }
            if member_sources.contains("workspace = true")
                || (member_sources.is_empty() && root_sources.contains("workspace = true"))
            {
                let core = &workspace.packages[0];
                assert_eq!(core.name, "core");
                assert!(
                    core.relationships.iter().any(|relationship| {
                        relationship.declaration_name() == "util" && relationship.orders_tasks()
                    }),
                    "workspace override must retain the internal dependency edge"
                );
            }
        }
    }

    #[test]
    fn test_manifest_fallback_allows_member_and_non_local_sources() {
        for (member_sources, root_sources) in [
            ("helper = { path = \"../util\" }", ""),
            ("", "helper = { path = \"packages/util\", editable = true }"),
            ("helper = { workspace = true }", ""),
            ("helper = { git = \"https://example.com/helper.git\" }", ""),
            (
                "helper = { url = \"https://example.com/helper-1.0.tar.gz\" }",
                "",
            ),
            (
                "helper = { index = \"pypi\" }",
                "helper = { path = \"vendor/helper\" }",
            ),
            ("", "other = { path = \"vendor/helper\" }"),
        ] {
            let result = manifest_fallback_sources(member_sources, root_sources);
            assert!(
                result.is_ok(),
                "{member_sources}{root_sources} must be accepted: {result:?}"
            );
        }
    }

    #[test]
    fn test_package_scope_inventory_reports_members_and_aggregate() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        write_workspace(&root);

        // Manifest parsing only: no uv, Python, or which subprocess is needed.
        let (members, aggregate) = package_scope_inventory(&root)
            .expect("the inventory must not require uv or python")
            .expect("a workspace with members has an aggregate scope");
        let names = members
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["py-app", "py-lib"]);
        assert_eq!(aggregate, "acme");
        for (name, manifest_path) in &members {
            assert_eq!(
                manifest_path,
                &root
                    .join_components(&["packages", name.as_str()])
                    .join_component(PYPROJECT_TOML)
            );
        }
    }

    #[test]
    fn test_package_scope_inventory_without_workspace_is_empty() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        root.join_component(PYPROJECT_TOML)
            .create_with_contents(
                r#"
[project]
name = "solo"
version = "0.1.0"
"#,
            )
            .unwrap();

        assert!(package_scope_inventory(&root).unwrap().is_none());
    }

    #[test]
    fn test_package_scope_inventory_requires_workspace_name() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        root.join_component(PYPROJECT_TOML)
            .create_with_contents(
                r#"
[project]
name = "root-project"
version = "0.1.0"

[tool.uv.workspace]
members = ["packages/*"]
"#,
            )
            .unwrap();
        let package_dir = root.join_components(&["packages", "lib"]);
        package_dir.create_dir_all().unwrap();
        package_dir
            .join_component(PYPROJECT_TOML)
            .create_with_contents(
                r#"
[project]
name = "lib"
version = "0.1.0"
"#,
            )
            .unwrap();

        // Members without a [tool.turbo] name leave the aggregate scope
        // unnamed; the inventory fails exactly like full discovery.
        assert!(matches!(
            package_scope_inventory(&root),
            Err(Error::MissingWorkspaceName)
        ));
    }

    #[test]
    fn test_discover_workspace() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        write_workspace(&root);
        let locked = Command::new("uv")
            .args(["lock", "--offline"])
            .current_dir(root.as_std_path())
            .status()
            .is_ok_and(|status| status.success());
        if !locked {
            return;
        }

        let workspace = discover_workspace(&root).unwrap();
        assert_eq!(workspace.name.as_deref(), Some("acme"));
        assert_eq!(workspace.root_project_name.as_deref(), Some("root-project"));
        let names: Vec<&str> = workspace
            .packages
            .iter()
            .map(|package| package.name.as_str())
            .collect();
        // Members are normalized (Py_Lib -> py-lib) and excluded globs are
        // subtracted.
        assert_eq!(names, ["py-app", "py-lib"]);

        let py_app = &workspace.packages[0];
        assert_eq!(
            py_app.quality_plan.lint[&PythonTool::Ruff].owner,
            ExecutionOwner::Member
        );
        assert_eq!(
            py_app.pytest.as_ref().unwrap().owner,
            ExecutionOwner::Member
        );
        assert!(workspace.packages[1].pytest.is_none());
        assert!(workspace.pytest.is_none());
        assert!(!workspace.quality_plan.lint_homogeneous);
        assert!(!workspace.quality_plan.format_homogeneous);
        assert!(workspace.quality_plan.check_homogeneous);
        assert_eq!(
            workspace.quality_plan.check[&PythonTool::Mypy].owner,
            ExecutionOwner::Root
        );
        assert!(workspace.packages.iter().all(|package| {
            package.quality_plan.check[&PythonTool::Mypy].owner == ExecutionOwner::Root
        }));
        // py-lib is declared as both a production dependency and a
        // dependency-group entry; both facts are kept (like Cargo), and both
        // target the same internal package.
        assert_eq!(py_app.relationships.len(), 2);
        assert!(
            py_app
                .relationships
                .iter()
                .all(|relationship| relationship.declaration_name() == "py-lib"
                    && relationship.orders_tasks())
        );
        assert!(workspace.packages[1].relationships.is_empty());
    }

    #[test]
    fn test_discover_workspace_without_pyproject_is_empty() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let workspace = discover_workspace(&root).unwrap();
        assert!(workspace.packages.is_empty());
        assert!(workspace.name.is_none());
    }

    #[test]
    fn test_buildable_member_detection() {
        let virtual_project: PyProjectManifest =
            toml::from_str("[project]\nname = \"app\"\n").unwrap();
        assert!(!virtual_project.is_buildable());

        let standard_project: PyProjectManifest = toml::from_str(
            "[project]\nname = \"app\"\n[build-system]\nrequires = [\"hatchling\"]\n",
        )
        .unwrap();
        assert!(standard_project.is_buildable());

        let legacy_project: PyProjectManifest =
            toml::from_str("[project]\nname = \"app\"\n[tool.uv]\npackage = true\n").unwrap();
        assert!(legacy_project.is_buildable());

        let explicit_build: PyProjectManifest = toml::from_str(
            "[project]\nname = \"app\"\n[build-system]\nrequires = \
             [\"hatchling\"]\n[tool.uv]\npackage = false\n",
        )
        .unwrap();
        assert!(explicit_build.is_buildable());

        let bundled: PyProjectManifest = toml::from_str(
            "[project]\nname = \"app\"\n[build-system]\nrequires = \
             [\"uv_build>=0.12,<0.13\"]\nbuild-backend = \"uv_build\"\n",
        )
        .unwrap();
        assert_eq!(
            bundled.bundled_uv_build_requirement(),
            Some("uv_build>=0.12,<0.13")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_host_compatibility_identity_contains_only_platform() {
        assert_eq!(
            host_compatibility_identity(),
            Some(format!(
                "{}-{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            ))
        );
    }

    #[test]
    fn test_bundled_uv_build_version_compatibility() {
        let version = node_semver::Version::parse("0.12.1").unwrap();
        assert!(bundled_uv_build_matches("uv_build>=0.12,<0.13", &version));
        assert!(bundled_uv_build_matches("uv-build==0.12.1", &version));
        assert!(!bundled_uv_build_matches("uv-build==0.12", &version));
        assert!(bundled_uv_build_matches(
            "uv-build==0.12",
            &node_semver::Version::parse("0.12.0").unwrap()
        ));
        assert!(!bundled_uv_build_matches("uv_build>=0.13", &version));
        assert!(!bundled_uv_build_matches("uv_build~=0.12", &version));
        assert!(!bundled_uv_build_matches("hatchling>=1", &version));
    }

    #[test]
    fn test_location_and_python_selection_environment_is_projected_not_hashed() {
        for variable in PROJECTED_ONLY_ENV_VARS {
            assert!(!HASHED_ENV_VARS.contains(variable));
        }
        for variable in [
            "APPDATA",
            "HOME",
            "XDG_CONFIG_HOME",
            "UV_MANAGED_PYTHON",
            "UV_NO_MANAGED_PYTHON",
            "UV_PYTHON",
            "UV_PYTHON_DOWNLOADS",
            "UV_PYTHON_PREFERENCE",
        ] {
            assert!(PROJECTED_ONLY_ENV_VARS.contains(&variable));
        }
        for variable in UV_DOWNLOAD_POLICY_ENV_VARS {
            assert!(!HASHED_ENV_VARS.contains(variable));
            assert!(PROJECTED_ONLY_ENV_VARS.contains(variable));
        }
    }

    #[test]
    fn python_selector_and_virtual_environment_have_distinct_hash_contracts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let package = PackageTaskContext::new_for_test(
            PackageName::from("py-app"),
            &root,
            turbopath::AnchoredSystemPath::new("packages/py-app").unwrap(),
            PackageTaskContextKind::Package,
            None,
        );
        let contract = UvTaskContract::new(UvPackageKind::Package, "py-app");
        assert!(PROJECTED_ONLY_ENV_VARS.contains(&"UV_PYTHON"));
        assert!(!HASHED_ENV_VARS.contains(&"UV_PYTHON"));
        for (key, relative) in [
            ("VIRTUAL_ENV", "envs/first"),
            ("VIRTUAL_ENV", "envs/second"),
            ("UV_PROJECT_ENVIRONMENT", "envs/project"),
        ] {
            let path = root.join_components(&relative.split('/').collect::<Vec<_>>());
            path.create_dir_all().unwrap();
            let environment = toolchain::TaskIOEnvironment::new(HashMap::from([
                (key.to_string(), path.to_string()),
                ("UV_PYTHON".to_string(), "python3.13".to_string()),
                ("UV_NO_CONFIG".to_string(), "true".to_string()),
            ]));
            let io = contract
                .derived_task_io(
                    &package,
                    "build",
                    "../..",
                    &[],
                    true,
                    &toolchain::TaskIOContext {
                        task_args: None,
                        environment: &environment,
                    },
                )
                .unwrap();
            assert!(
                io.env.contains(&key.to_string()),
                "{key} must affect the hash"
            );
            assert!(!io.env.contains(&"UV_PYTHON".to_string()));
            let relative = format!("../../{relative}");
            assert!(
                io.input_globs.contains(&format!("!{relative}/**")),
                "derived globs: {:?}",
                io.input_globs
            );
            assert!(io.forbidden_output_prefixes.contains(&relative));
        }
    }

    #[test]
    fn test_uv_path_environment_disables_automatic_inputs() {
        let environment = toolchain::TaskIOEnvironment::new(HashMap::from([(
            "UV_CONFIG_FILE".to_string(),
            "/outside/uv.toml".to_string(),
        )]));
        assert_eq!(
            untracked_uv_configuration_reason(UvTaskClass::Quality, &environment).as_deref(),
            Some("UV_CONFIG_FILE points to inputs Turborepo cannot hash")
        );
        assert_eq!(
            untracked_uv_configuration_reason(
                UvTaskClass::Quality,
                &toolchain::TaskIOEnvironment::default()
            ),
            None
        );

        let no_sync = toolchain::TaskIOEnvironment::new(HashMap::from([(
            "UV_NO_SYNC".to_string(),
            "true".to_string(),
        )]));
        assert_eq!(
            untracked_uv_configuration_reason(UvTaskClass::Quality, &no_sync).as_deref(),
            Some("UV_NO_SYNC can use an environment Turborepo cannot hash")
        );
    }

    #[test]
    fn test_no_config_does_not_hide_other_path_inputs() {
        let environment = toolchain::TaskIOEnvironment::new(HashMap::from([
            ("UV_NO_CONFIG".to_string(), "true".to_string()),
            (
                "UV_BUILD_CONSTRAINT".to_string(),
                "/outside/constraints.txt".to_string(),
            ),
        ]));
        assert!(untracked_uv_configuration_reason(UvTaskClass::Quality, &environment).is_some());
    }

    #[test]
    fn test_user_uv_config_is_classified_by_task_effect() {
        let tempdir = tempfile::tempdir().unwrap();
        let config_dir = tempdir.path().join("uv");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("uv.toml");
        std::fs::write(
            &config_path,
            "exclude-newer = \"2026-01-01T00:00:00Z\"\noffline = true\nlink-mode = \"copy\"\n",
        )
        .unwrap();
        let environment = toolchain::TaskIOEnvironment::new(HashMap::from([(
            "XDG_CONFIG_HOME".to_string(),
            tempdir.path().to_string_lossy().to_string(),
        )]));
        assert_eq!(
            untracked_uv_configuration_reason(UvTaskClass::Quality, &environment),
            None
        );
        assert_eq!(
            untracked_uv_configuration_reason(UvTaskClass::Test, &environment),
            None
        );
        assert!(untracked_uv_configuration_reason(UvTaskClass::Build, &environment).is_some());

        let index_environment = toolchain::TaskIOEnvironment::new(HashMap::from([(
            "UV_INDEX_URL".to_string(),
            "https://user:secret@example.com/simple".to_string(),
        )]));
        assert_eq!(
            untracked_uv_configuration_reason(UvTaskClass::Quality, &index_environment),
            None
        );
        assert!(
            untracked_uv_configuration_reason(UvTaskClass::Build, &index_environment).is_some()
        );

        std::fs::write(&config_path, "constraint-dependencies = [\"foo==1\"]\n").unwrap();
        assert!(untracked_uv_configuration_reason(UvTaskClass::Quality, &environment).is_some());
    }

    #[test]
    fn test_missing_workspace_table_discovers_nothing() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        root.join_component(PYPROJECT_TOML)
            .create_with_contents("[project]\nname = \"solo\"\nversion = \"0.1.0\"\n")
            .unwrap();
        let workspace = discover_workspace(&root).unwrap();
        assert!(workspace.packages.is_empty());
    }

    #[test]
    fn test_invalid_workspace_name_errors() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        root.join_component(PYPROJECT_TOML)
            .create_with_contents(
                "[tool.turbo]\nname = \"not a name\"\n\n[tool.uv.workspace]\nmembers = []\n",
            )
            .unwrap();
        let error = discover_workspace(&root).unwrap_err();
        assert!(matches!(error, Error::InvalidWorkspaceName { .. }));
    }

    #[test]
    fn test_quality_task_fallbacks_preserve_build() {
        let tasks = python_tasks_for_package(
            PythonTaskContext {
                kind: UvPackageKind::Package,
                package: "py-app",
                package_directory: "packages/py-app",
                workspace_directories: &[],
                toolchain_identified: true,
            },
            &QualityPlan::effective(&ToolDeclarations::default(), &ToolDeclarations::default()),
            None,
            PythonTaskOptions {
                emit_formatter_warning: true,
                build_cacheable: false,
            },
        );
        let display = |name| {
            tasks
                .iter()
                .find(|task| task.name() == name)
                .and_then(|task| task.display())
        };
        assert_eq!(display("build"), Some("uv build --package=py-app"));
        assert_eq!(display("format"), Some("uv format -- packages/py-app"));
        assert_eq!(display("check"), Some("uv check --frozen --package=py-app"));
        let workspace_tasks = native_tasks_for_package(
            UvPackageKind::Workspace,
            "acme",
            ".",
            &["packages/py-app".to_string()],
            true,
            false,
        );
        assert_eq!(
            workspace_tasks
                .iter()
                .find(|task| task.name() == "check")
                .and_then(|task| task.display()),
            Some("uv check --frozen --all-packages")
        );
        let build = tasks.iter().find(|task| task.name() == "build").unwrap();
        assert_eq!(build.contract().defaults().cache, Some(false));
        let format = tasks.iter().find(|task| task.name() == "format").unwrap();
        assert_eq!(format.contract().defaults().cache, Some(false));
        assert_eq!(
            build.contract().entrypoint(),
            Some(crate::native_tasks::TaskEntrypoint::Candidate)
        );
        assert!(build.contract().derives_io());

        let lint = tasks.iter().find(|task| task.name() == "lint").unwrap();
        assert!(!lint.participates());
        assert_eq!(
            lint.contract().entrypoint(),
            Some(crate::native_tasks::TaskEntrypoint::Excluded)
        );
        assert!(!tasks.iter().any(|task| task.name() == "test"));
    }

    #[test]
    fn test_exact_root_and_member_pytest_commands() {
        let root: PyProjectManifest =
            toml::from_str("[project]\ndependencies=['pytest']\n").unwrap();
        let root_execution = root
            .tool_declarations(DeclarationOwner::Root)
            .execution(PythonTool::Pytest)
            .unwrap();
        let root_tasks = python_tasks_for_package(
            PythonTaskContext {
                kind: UvPackageKind::Workspace,
                package: "acme",
                package_directory: ".",
                workspace_directories: &["packages/app".to_string()],
                toolchain_identified: true,
            },
            &QualityPlan::default(),
            Some(&root_execution),
            PythonTaskOptions {
                emit_formatter_warning: true,
                build_cacheable: false,
            },
        );
        let root_test = root_tasks
            .iter()
            .find(|task| task.name() == "test")
            .unwrap();
        assert_eq!(
            root_test.display(),
            Some("uv run --active --frozen --all-packages pytest")
        );
        assert_eq!(
            root_test.contract().entrypoint(),
            Some(crate::native_tasks::TaskEntrypoint::Candidate)
        );

        let member: PyProjectManifest =
            toml::from_str("[dependency-groups]\ntests=['pytest']\n[tool.uv]\ndefault-groups=[]\n")
                .unwrap();
        let member_execution = member
            .tool_declarations(DeclarationOwner::Member)
            .execution(PythonTool::Pytest)
            .unwrap();
        let member_tasks = python_tasks_for_package(
            PythonTaskContext {
                kind: UvPackageKind::VirtualPackage,
                package: "app",
                package_directory: "packages/app",
                workspace_directories: &[],
                toolchain_identified: true,
            },
            &QualityPlan::default(),
            Some(&member_execution),
            PythonTaskOptions {
                emit_formatter_warning: true,
                build_cacheable: false,
            },
        );
        let member_test = member_tasks
            .iter()
            .find(|task| task.name() == "test")
            .unwrap();
        assert_eq!(
            member_test.display(),
            Some(
                "uv run --active --frozen --package app --no-default-groups --group tests pytest \
                 packages/app"
            )
        );
        assert_eq!(
            member_test.contract().entrypoint(),
            Some(crate::native_tasks::TaskEntrypoint::Candidate)
        );
        assert!(member_test.command().unwrap().serial_group.is_none());
        assert_eq!(
            resolved_args(member_test, &["-k", "smoke"]),
            [
                "run",
                "--active",
                "--frozen",
                "--package",
                "app",
                "--no-default-groups",
                "--group",
                "tests",
                "pytest",
                "-k",
                "smoke",
                "packages/app",
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn test_exact_root_and_member_quality_commands() {
        let root: PyProjectManifest = toml::from_str(
            "[dependency-groups]\nquality=['ruff']\n[tool.uv]\ndefault-groups=['quality']\n",
        )
        .unwrap();
        let member: PyProjectManifest =
            toml::from_str("[dependency-groups]\ntypes=['pyright']\n").unwrap();
        let plan = QualityPlan::effective(
            &root.tool_declarations(DeclarationOwner::Root),
            &member.tool_declarations(DeclarationOwner::Member),
        );
        let tasks = python_tasks_for_package(
            PythonTaskContext {
                kind: UvPackageKind::VirtualPackage,
                package: "app",
                package_directory: "packages/app",
                workspace_directories: &[],
                toolchain_identified: true,
            },
            &plan,
            None,
            PythonTaskOptions {
                emit_formatter_warning: true,
                build_cacheable: false,
            },
        );
        let task = |name| tasks.iter().find(|task| task.name() == name).unwrap();
        assert_eq!(
            task("lint:ruff").display(),
            Some("uv run --active --frozen ruff check packages/app")
        );
        assert_eq!(
            task("check:pyright").display(),
            Some(
                "uv run --active --frozen --package app --no-default-groups --group types pyright \
                 packages/app"
            )
        );
        let arguments = &task("check:pyright").command().unwrap().arguments;
        assert_eq!(
            arguments.pass_through_placement,
            crate::native_tasks::PassThroughPlacement::BeforeSuffix
        );
        assert_eq!(arguments.suffix, ["packages/app"]);
        assert_eq!(
            resolved_args(task("lint:ruff"), &["--fix"]),
            [
                "run",
                "--active",
                "--frozen",
                "ruff",
                "check",
                "--fix",
                "packages/app",
            ]
            .map(OsString::from)
        );
        assert_eq!(
            resolved_args(task("check:pyright"), &["--warnings"]),
            [
                "run",
                "--active",
                "--frozen",
                "--package",
                "app",
                "--no-default-groups",
                "--group",
                "types",
                "pyright",
                "--warnings",
                "packages/app",
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn test_workspace_all_members_command() {
        let manifest: PyProjectManifest =
            toml::from_str("[project]\ndependencies=['ruff']\n").unwrap();
        let declarations = manifest.tool_declarations(DeclarationOwner::Member);
        let member = QualityPlan::effective(&ToolDeclarations::default(), &declarations);
        let plan = QualityPlan::homogeneous(&[member.clone(), member]);
        let tasks = python_tasks_for_package(
            PythonTaskContext {
                kind: UvPackageKind::Workspace,
                package: "acme",
                package_directory: ".",
                workspace_directories: &["packages/one".to_string(), "packages/two".to_string()],
                toolchain_identified: true,
            },
            &plan,
            None,
            PythonTaskOptions {
                emit_formatter_warning: true,
                build_cacheable: false,
            },
        );
        let lint = tasks
            .iter()
            .find(|task| task.name() == "lint:ruff")
            .unwrap();
        assert_eq!(
            lint.display(),
            Some("uv run --active --frozen --all-packages ruff check packages/one packages/two")
        );
        assert_eq!(
            resolved_args(lint, &["--fix", "--unsafe-fixes"]),
            [
                "run",
                "--active",
                "--frozen",
                "--all-packages",
                "ruff",
                "check",
                "--fix",
                "--unsafe-fixes",
                "packages/one",
                "packages/two",
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn test_quality_aggregates_fan_out_and_ruff_formats_canonically() {
        let manifest: PyProjectManifest =
            toml::from_str("[project]\ndependencies=['ruff', 'black', 'mypy', 'ty', 'pyright']\n")
                .unwrap();
        let declarations = manifest.tool_declarations(DeclarationOwner::Member);
        let plan = QualityPlan::effective(&ToolDeclarations::default(), &declarations);
        let tasks = python_tasks_for_package(
            PythonTaskContext {
                kind: UvPackageKind::VirtualPackage,
                package: "app",
                package_directory: "app",
                workspace_directories: &[],
                toolchain_identified: true,
            },
            &plan,
            None,
            PythonTaskOptions {
                emit_formatter_warning: true,
                build_cacheable: false,
            },
        );
        let task = |name| tasks.iter().find(|task| task.name() == name).unwrap();
        assert_eq!(
            task("format:ruff").display(),
            Some("uv run --active --frozen --package app ruff format app")
        );
        assert_eq!(
            task("format:black").display(),
            Some("uv run --active --frozen --package app black app")
        );
        assert_eq!(
            task("format").display(),
            task("format:ruff").display(),
            "the unqualified formatter must prefer Ruff while retaining Black's qualified task"
        );
        assert_eq!(
            task("check:mypy").display(),
            Some("uv run --active --frozen --package app mypy app")
        );
        assert_eq!(
            task("check:ty").display(),
            Some("uv run --active --frozen --package app ty check app")
        );
        assert_eq!(
            task("check:pyright").display(),
            Some("uv run --active --frozen --package app pyright app")
        );
        assert!(matches!(
            task("lint").execution(),
            crate::native_tasks::NativeTaskExecution::Aggregate(children)
                if children.as_ref() == ["lint:ruff"]
        ));
        let check = task("check");
        assert!(matches!(
            check.execution(),
            crate::native_tasks::NativeTaskExecution::Aggregate(children)
                if children.as_ref() == ["check:mypy", "check:ty", "check:pyright"]
        ));
        assert!(check.command().is_none());
        assert_eq!(check.contract().defaults().cache, None);
        assert_eq!(
            check.contract().entrypoint(),
            Some(crate::native_tasks::TaskEntrypoint::Candidate)
        );
        assert!(!check.contract().derives_io());

        let mypy = task("check:mypy");
        assert_eq!(mypy.command().unwrap().serial_group.as_deref(), Some("uv"));
        assert_eq!(mypy.contract().defaults().cache, Some(true));
        assert_eq!(
            mypy.contract().entrypoint(),
            Some(crate::native_tasks::TaskEntrypoint::Candidate)
        );
        assert!(mypy.contract().derives_io());
    }

    #[test]
    fn test_uv_commands_stay_uncached_without_toolchain_identity() {
        let tasks = native_tasks_for_package(
            UvPackageKind::Package,
            "py-app",
            "packages/py-app",
            &[],
            false,
            false,
        );

        for task in tasks.iter().filter(|task| task.command().is_some()) {
            assert_eq!(
                task.contract().defaults().cache,
                Some(false),
                "{} must fail closed",
                task.name()
            );
        }
    }

    #[test]
    fn test_uv_check_is_cacheable_with_toolchain_identity() {
        let tasks = native_tasks_for_package(
            UvPackageKind::Package,
            "py-app",
            "packages/py-app",
            &[],
            true,
            false,
        );
        let check = tasks.iter().find(|task| task.name() == "check").unwrap();
        assert_eq!(check.display(), Some("uv check --frozen --package=py-app"));
        assert_eq!(check.contract().defaults().cache, Some(true));
    }

    #[test]
    fn test_derived_outputs_for_build() {
        let contract = UvTaskContract::new(UvPackageKind::Package, "py-app");
        assert_eq!(contract.dist_name, "py_app");
        assert_eq!(
            hash_input_globs("../.."),
            [
                "pyproject.toml",
                "uv.toml",
                ".python-version",
                "ruff.toml",
                ".ruff.toml",
                "mypy.ini",
                ".mypy.ini",
                "pyrightconfig.json",
                ".pytest.ini",
                ".pytest.toml",
                "pytest.ini",
                "pytest.toml",
                "setup.py",
                "setup.cfg",
                "tox.ini",
                "ty.toml",
                "conftest.py",
            ]
            .map(|path| format!("../../{path}"))
            .into_iter()
            .chain(
                [
                    "pyproject.toml",
                    "ruff.toml",
                    ".ruff.toml",
                    ".pytest.ini",
                    ".pytest.toml",
                    "pytest.ini",
                    "pytest.toml",
                    "setup.cfg",
                    "tox.ini",
                    "conftest.py",
                ]
                .map(|path| format!("../{path}"))
            )
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_hash_input_globs_cover_directories_between_package_and_root() {
        let root_only = hash_input_globs("");
        assert_eq!(root_only, CONFIG_FILES.map(str::to_string));
        assert_eq!(
            hash_input_globs(".."),
            CONFIG_FILES.map(|path| format!("../{path}"))
        );

        let depth_two = hash_input_globs("../..");
        assert!(depth_two.contains(&"../ruff.toml".to_string()));
        assert!(depth_two.contains(&"../conftest.py".to_string()));
        assert!(depth_two.contains(&"../pyproject.toml".to_string()));
        assert!(depth_two.contains(&"../pytest.ini".to_string()));
        for root_only in [
            "uv.toml",
            ".python-version",
            "mypy.ini",
            ".mypy.ini",
            "pyrightconfig.json",
            "ty.toml",
            "setup.py",
        ] {
            assert!(!depth_two.contains(&format!("../{root_only}")));
        }
        assert!(!depth_two.iter().any(|glob| glob.starts_with("../../../")));

        let depth_three = hash_input_globs("../../..");
        assert_eq!(
            depth_three[..CONFIG_FILES.len()],
            CONFIG_FILES.map(|path| format!("../../../{path}"))
        );
        let intermediate: Vec<_> = depth_three[CONFIG_FILES.len()..].to_vec();
        assert_eq!(intermediate.len(), 2 * INTERMEDIATE_CONFIG_FILES.len());
        assert_eq!(intermediate[0], "../pyproject.toml");
        assert!(intermediate.contains(&"../conftest.py".to_string()));
        assert!(intermediate.contains(&"../../ruff.toml".to_string()));
        assert!(intermediate.contains(&"../../conftest.py".to_string()));

        assert_eq!(intermediate_prefixes("../../"), [".."]);
        assert_eq!(
            intermediate_prefixes("packages/group/app"),
            ["packages", "packages/group"]
        );
    }

    #[test]
    fn test_check_inputs_include_dependency_sources_and_exclude_python_caches() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let package_directory = turbopath::AnchoredSystemPath::new("packages/app").unwrap();
        let dependency_directory = turbopath::AnchoredSystemPath::new("packages/lib").unwrap();
        let package = PackageTaskContext::new_for_test(
            PackageName::from("app"),
            &root,
            package_directory,
            PackageTaskContextKind::Package,
            None,
        );
        let dependency = PackageTaskContext::new_for_test_with_native_tasks(
            PackageName::from("lib"),
            &root,
            dependency_directory,
            PackageTaskContextKind::Package,
            None,
            None,
            Some(UvTaskContract::new(UvPackageKind::Package, "lib").into_scope_contract()),
        );
        let environment = toolchain::TaskIOEnvironment::default();
        let context = toolchain::TaskIOContext {
            task_args: None,
            environment: &environment,
        };
        let io = UvTaskContract::new(UvPackageKind::VirtualPackage, "app")
            .derived_task_io(
                &package,
                "check:mypy",
                "../..",
                &[dependency],
                true,
                &context,
            )
            .unwrap();

        assert!(
            io.input_globs
                .contains(&"../../packages/lib/**".to_string())
        );
        assert!(
            io.input_globs
                .contains(&"!../../packages/lib/**/.mypy_cache/**".to_string())
        );
        assert!(
            io.input_globs
                .contains(&"!../../packages/lib/**/node_modules/**".to_string())
        );
        assert!(io.input_globs.contains(&"!**/__pycache__/**".to_string()));
        assert!(io.input_globs.contains(&"!**/.pytest_cache/**".to_string()));
        assert!(io.input_globs.contains(&"!**/.ruff_cache/**".to_string()));

        let args = vec!["--fix".to_string()];
        let context = toolchain::TaskIOContext {
            task_args: Some(&args),
            environment: &environment,
        };
        let io = UvTaskContract::new(UvPackageKind::VirtualPackage, "app")
            .derived_task_io(&package, "check", "../..", &[], true, &context)
            .unwrap();
        assert_eq!(io.input_safety, toolchain::DerivedInputSafety::Untracked);
    }

    #[test]
    fn uv_derived_io_fails_closed_on_unknown_dependency_source_inputs() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let package = PackageTaskContext::new_for_test(
            PackageName::from("app"),
            &root,
            turbopath::AnchoredSystemPath::new("apps/app").unwrap(),
            PackageTaskContextKind::Package,
            None,
        );
        let unknown_dependency = PackageTaskContext::new_for_test_with_native_tasks(
            PackageName::from("unclassified"),
            &root,
            turbopath::AnchoredSystemPath::new("packages/unclassified").unwrap(),
            PackageTaskContextKind::Package,
            None,
            None,
            Some(ScopeTaskContract::empty()),
        );
        let excluded_dependency = PackageTaskContext::new_for_test_with_native_tasks(
            PackageName::from("js-lib"),
            &root,
            turbopath::AnchoredSystemPath::new("packages/js-lib").unwrap(),
            PackageTaskContextKind::Package,
            None,
            None,
            Some(ScopeTaskContract::javascript()),
        );
        let environment = toolchain::TaskIOEnvironment::default();
        let context = toolchain::TaskIOContext {
            task_args: None,
            environment: &environment,
        };

        let unknown_io = UvTaskContract::new(UvPackageKind::VirtualPackage, "app")
            .derived_task_io(
                &package,
                "test",
                "../..",
                &[unknown_dependency],
                true,
                &context,
            )
            .unwrap();
        assert_eq!(
            unknown_io.input_safety,
            toolchain::DerivedInputSafety::Untracked
        );
        assert!(unknown_io.cache_reason.is_some());
        assert!(
            !unknown_io
                .input_globs
                .iter()
                .any(|glob| glob.contains("unclassified"))
        );

        let excluded_io = UvTaskContract::new(UvPackageKind::VirtualPackage, "app")
            .derived_task_io(
                &package,
                "test",
                "../..",
                &[excluded_dependency],
                true,
                &context,
            )
            .unwrap();
        assert_eq!(
            excluded_io.input_safety,
            toolchain::DerivedInputSafety::Tracked
        );
        assert!(
            !excluded_io
                .input_globs
                .iter()
                .any(|glob| glob.contains("js-lib"))
        );
    }

    #[test]
    fn member_inputs_include_config_between_package_and_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let package_directory = turbopath::AnchoredSystemPath::new("packages/core").unwrap();
        let package = PackageTaskContext::new_for_test(
            PackageName::from("core"),
            &root,
            package_directory,
            PackageTaskContextKind::Package,
            None,
        );
        let environment = toolchain::TaskIOEnvironment::default();
        let context = toolchain::TaskIOContext {
            task_args: None,
            environment: &environment,
        };
        let write = |name: &str, contents: &str| {
            let file = root.join_components(&name.split('/').collect::<Vec<_>>());
            file.parent().unwrap().create_dir_all().unwrap();
            file.create_with_contents(contents).unwrap();
        };
        for path in ["pyproject.toml", "packages/core/pyproject.toml"] {
            write(path, "before\n");
        }
        let package_root = root.resolve(package_directory);
        for task in ["lint:ruff", "test", "check:mypy"] {
            let io = UvTaskContract::new(UvPackageKind::Package, "core")
                .derived_task_io(&package, task, "../..", &[], true, &context)
                .unwrap();
            let snapshot = || {
                let mut includes = Vec::<globwalk::ValidatedGlob>::new();
                let mut excludes = Vec::new();
                for glob in &io.input_globs {
                    if let Some(exclude) = glob.strip_prefix('!') {
                        excludes.push(exclude.parse().unwrap());
                    } else {
                        includes.push(glob.parse().unwrap());
                    }
                }
                globwalk::globwalk(
                    &package_root,
                    &includes,
                    &excludes,
                    globwalk::WalkType::Files,
                )
                .unwrap()
                .into_iter()
                .map(|path| {
                    let bytes = std::fs::read(path.as_std_path()).unwrap();
                    (
                        turbopath::AnchoredSystemPathBuf::new(&root, &path)
                            .unwrap()
                            .to_unix()
                            .to_string(),
                        bytes,
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
            };
            let baseline = snapshot();
            assert!(baseline.contains_key("pyproject.toml"));
            for path in INTERMEDIATE_CONFIG_FILES.map(|file| format!("packages/{file}")) {
                let path = path.as_str();
                write(path, "changed\n");
                assert_ne!(snapshot(), baseline, "{path} is a {task} input");
                std::fs::remove_file(
                    root.join_components(&path.split('/').collect::<Vec<_>>())
                        .as_std_path(),
                )
                .unwrap();
                assert_eq!(snapshot(), baseline);
            }
            // uv tasks run from the repository root, so working-directory
            // configuration between the root and the package never applies.
            for path in ["packages/.python-version", "packages/mypy.ini"] {
                write(path, "ignored\n");
                assert_eq!(snapshot(), baseline, "{path} is not a {task} input");
                std::fs::remove_file(
                    root.join_components(&path.split('/').collect::<Vec<_>>())
                        .as_std_path(),
                )
                .unwrap();
            }
            write("packages/other/ruff.toml", "sibling\n");
            assert_eq!(snapshot(), baseline, "sibling config is not a {task} input");
            std::fs::remove_file(
                root.join_components(&["packages", "other", "ruff.toml"])
                    .as_std_path(),
            )
            .unwrap();
        }
    }

    #[test]
    fn workspace_quality_inputs_follow_members_and_ignore_nested_caches() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let aggregate = PackageTaskContext::new_for_test(
            PackageName::from("acme"),
            &root,
            turbopath::AnchoredSystemPath::new("").unwrap(),
            PackageTaskContextKind::Aggregate,
            None,
        );
        let contract = UvTaskContract::workspace(
            "acme",
            vec!["packages/py-app".to_string(), "packages/py-lib".to_string()],
        );
        let environment = toolchain::TaskIOEnvironment::default();
        let io = contract
            .derived_task_io(
                &aggregate,
                "lint:ruff",
                "",
                &[],
                true,
                &toolchain::TaskIOContext {
                    task_args: None,
                    environment: &environment,
                },
            )
            .unwrap();
        assert_eq!(io.package_default_inputs, Some(false));
        let write = |name: &str, contents: &str| {
            let file = root.join_components(&name.split('/').collect::<Vec<_>>());
            file.parent().unwrap().create_dir_all().unwrap();
            file.create_with_contents(contents).unwrap();
        };
        for path in [
            "pyproject.toml",
            "packages/py-app/pyproject.toml",
            "packages/py-lib/pyproject.toml",
            "packages/py-app/src/py_app/__init__.py",
        ] {
            write(path, "before\n");
        }
        let snapshot = || {
            let mut includes = Vec::<globwalk::ValidatedGlob>::new();
            let mut excludes = Vec::new();
            for glob in &io.input_globs {
                if let Some(exclude) = glob.strip_prefix('!') {
                    excludes.push(exclude.parse().unwrap());
                } else {
                    includes.push(glob.parse().unwrap());
                }
            }
            globwalk::globwalk(&root, &includes, &excludes, globwalk::WalkType::Files)
                .unwrap()
                .into_iter()
                .map(|path| {
                    let bytes = std::fs::read(path.as_std_path()).unwrap();
                    (
                        turbopath::AnchoredSystemPathBuf::new(&root, &path)
                            .unwrap()
                            .to_unix()
                            .to_string(),
                        bytes,
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let baseline = snapshot();
        for path in [
            "pyproject.toml",
            "packages/py-app/pyproject.toml",
            "packages/py-lib/pyproject.toml",
            "packages/py-app/src/py_app/__init__.py",
        ] {
            assert!(baseline.contains_key(path), "missing {path}");
        }
        for path in [
            "packages/py-app/src/py_app/.pytest_cache/nested/cache-file",
            "packages/py-app/src/py_app/.ruff_cache/nested/cache-file",
            "packages/py-lib/.venv/cache-file",
            "unrelated.txt",
        ] {
            write(path, "cache or sibling\n");
            assert_eq!(snapshot(), baseline, "{path} is not a quality input");
        }
        for path in [
            "packages/py-app/src/py_app/__init__.py",
            "packages/py-lib/src/py_lib/__init__.py",
            "ruff.toml",
            "packages/ruff.toml",
            "packages/conftest.py",
        ] {
            write(path, "changed\n");
            assert_ne!(snapshot(), baseline, "{path} is a quality input");
            if let Some(previous) = baseline.get(path) {
                write(path, std::str::from_utf8(previous).unwrap());
            } else {
                std::fs::remove_file(
                    root.join_components(&path.split('/').collect::<Vec<_>>())
                        .as_std_path(),
                )
                .unwrap();
            }
            assert_eq!(snapshot(), baseline);
        }
    }

    #[test]
    fn test_pytest_inputs_follow_collection_scope() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let package = PackageTaskContext::new_for_test(
            PackageName::from("app"),
            &root,
            turbopath::AnchoredSystemPath::new("packages/app").unwrap(),
            PackageTaskContextKind::Package,
            None,
        );
        let dependency = PackageTaskContext::new_for_test_with_native_tasks(
            PackageName::from("lib"),
            &root,
            turbopath::AnchoredSystemPath::new("packages/lib").unwrap(),
            PackageTaskContextKind::Package,
            None,
            None,
            Some(UvTaskContract::new(UvPackageKind::Package, "lib").into_scope_contract()),
        );
        let environment = toolchain::TaskIOEnvironment::default();
        let context = toolchain::TaskIOContext {
            task_args: None,
            environment: &environment,
        };
        let member_io = UvTaskContract::new(UvPackageKind::VirtualPackage, "app")
            .derived_task_io(&package, "test", "../..", &[dependency], true, &context)
            .unwrap();
        assert_eq!(member_io.package_default_inputs, Some(true));
        assert!(
            member_io
                .input_globs
                .contains(&"../../packages/lib/**".to_string())
        );

        let workspace_io = UvTaskContract::workspace(
            "acme",
            vec!["packages/app".to_string(), "packages/lib".to_string()],
        )
        .derived_task_io(&package, "test", "", &[], true, &context)
        .unwrap();
        assert_eq!(workspace_io.package_default_inputs, Some(true));
        assert!(
            !workspace_io
                .input_globs
                .contains(&"packages/app/**".to_string())
        );

        let workspace_lint = UvTaskContract::workspace(
            "acme",
            vec!["packages/app".to_string(), "packages/lib".to_string()],
        )
        .derived_task_io(&package, "lint:ruff", "", &[], true, &context)
        .unwrap();
        assert_eq!(workspace_lint.package_default_inputs, Some(false));
        assert!(
            workspace_lint
                .input_globs
                .contains(&"packages/app/**".to_string())
        );
        assert!(
            workspace_lint
                .input_globs
                .contains(&"packages/lib/**".to_string())
        );
        assert!(
            workspace_lint
                .input_globs
                .contains(&"!packages/lib/**/node_modules/**".to_string())
        );
    }

    #[test]
    fn test_python_watch_ignores_root_and_member_caches() {
        let root = AbsoluteSystemPathBuf::cwd().unwrap();
        let observation =
            uv_change_observation(&root, &["packages/app".to_string()], &ProbeEnv::default());
        let expected = ChangeObservation::new()
            .with_rediscovery_file_name(PYPROJECT_TOML)
            .with_resolution_file(UV_LOCK, RESOLUTION_DOMAIN.clone())
            .with_resolution_file(".python-version", RESOLUTION_DOMAIN.clone())
            .with_resolution_file("uv.toml", RESOLUTION_DOMAIN.clone())
            .with_ignore_prefix(".venv")
            .with_ignore_prefix("dist");
        let expected = ["", "packages/app"]
            .into_iter()
            .fold(expected, |observation, dir| {
                [
                    ".ruff_cache",
                    ".pytest_cache",
                    ".mypy_cache",
                    ".pyright",
                    ".ty",
                    "__pycache__",
                ]
                .into_iter()
                .fold(observation, |observation, cache| {
                    observation.with_ignore_prefix(join_prefix(dir, cache))
                })
            });

        assert_eq!(observation, expected);
    }

    #[test]
    fn test_prune_root_manifest() {
        let manifest = r#"
[project]
name = "root-project"
version = "0.1.0"
dependencies = ["py-app"]

[tool.turbo]
name = "acme"

[tool.uv.workspace]
members = ["packages/*"]
exclude = ["packages/skipped"]

[tool.uv.sources]
py-app = { workspace = true }
gone = { workspace = true }
local = { path = "packages/gone-dir" }
"#;
        let kept_names: HashSet<String> = ["py-app".to_string(), "root-project".to_string()].into();
        let pruned =
            prune_root_manifest(manifest, &["packages/py-app".to_string()], &kept_names).unwrap();
        assert!(pruned.contains(r#"members = ["packages/py-app"]"#));
        assert!(!pruned.contains("exclude"));
        assert!(pruned.contains("py-app = { workspace = true }"));
        assert!(!pruned.contains("gone"));
        assert!(!pruned.contains("local"));
        assert!(pruned.contains("name = \"root-project\""));
        assert!(pruned.contains("name = \"acme\""));
    }

    #[test]
    fn test_prune_root_manifest_requires_workspace() {
        let error =
            prune_root_manifest("[project]\nname = \"x\"\n", &[], &HashSet::new()).unwrap_err();
        assert!(matches!(error, Error::NotAWorkspace));
    }

    #[test]
    fn test_non_workspace_member_source_override_is_not_internal() {
        // A member override that points at a registry must win over a root
        // `workspace = true`; otherwise `lib` would be misread as an internal
        // edge and ordered/dependent on.
        let member: PyProjectManifest = toml::from_str(
            r#"
[project]
name = "app"
version = "0.1.0"
dependencies = ["lib"]

[tool.uv.sources]
lib = { index = "pypi" }
"#,
        )
        .unwrap();
        let root: PyProjectManifest = toml::from_str(
            r#"
[project]
name = "root-project"
version = "0.1.0"

[tool.uv.workspace]
members = ["packages/*"]

[tool.uv.sources]
lib = { workspace = true }
"#,
        )
        .unwrap();
        assert_eq!(member.source_override("lib"), Some(false));
        assert_eq!(root.source_override("lib"), Some(true));
        assert_eq!(member.source_override("absent"), None);

        // The declared member override must not fall through to the root.
        assert!(
            !member
                .source_override("lib")
                .or_else(|| root.source_override("lib"))
                .unwrap_or(false)
        );
        // Without a member override the root workspace setting still applies.
        assert!(
            member
                .source_override("lib-root")
                .or_else(|| root.source_override("lib"))
                .unwrap_or(false)
        );
    }
}
