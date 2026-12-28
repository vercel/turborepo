use super::*;

// ---------------------------------------------------------------------------
// pyproject.toml parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub(super) struct PyProjectManifest {
    project: Option<ProjectTable>,
    #[serde(rename = "build-system")]
    pub(super) build_system: Option<BuildSystemTable>,
    #[serde(default, rename = "dependency-groups")]
    dependency_groups: BTreeMap<String, toml::Value>,
    tool: Option<ToolTable>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct BuildSystemTable {
    #[serde(default)]
    pub(super) requires: Vec<String>,
    #[serde(rename = "build-backend")]
    build_backend: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ProjectTable {
    name: Option<String>,
    #[serde(default)]
    dependencies: Vec<String>,
    #[serde(default, rename = "optional-dependencies")]
    optional_dependencies: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ToolTable {
    uv: Option<UvToolTable>,
    turbo: Option<TurboToolTable>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct UvToolTable {
    workspace: Option<UvWorkspaceTable>,
    #[serde(default)]
    pub(super) sources: BTreeMap<String, toml::Value>,
    #[serde(default, rename = "dev-dependencies")]
    dev_dependencies: Vec<String>,
    #[serde(default, rename = "default-groups")]
    default_groups: Option<toml::Value>,
    package: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct UvWorkspaceTable {
    #[serde(default)]
    pub(super) members: Vec<String>,
    #[serde(default)]
    pub(super) exclude: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct TurboToolTable {
    name: Option<toml::Value>,
}

/// The distribution name a `pyproject.toml` declares, from `[project].name`
/// or else `[tool.poetry].name`.
pub fn manifest_project_name(contents: &str) -> Option<String> {
    let document: toml::Value = toml::from_str(contents).ok()?;
    document
        .get("project")
        .and_then(|project| project.get("name"))
        .and_then(toml::Value::as_str)
        .or_else(|| {
            document
                .get("tool")
                .and_then(|tool| tool.get("poetry"))
                .and_then(|poetry| poetry.get("name"))
                .and_then(toml::Value::as_str)
        })
        .map(str::to_owned)
}

/// Recognize a uv workspace using the native root-manifest parser only.
/// Member expansion, workspace naming, and toolchain discovery stay lazy.
pub fn is_workspace_root(dir: &AbsoluteSystemPath) -> Result<bool, Error> {
    Ok(
        PyProjectManifest::load(&dir.join_component(PYPROJECT_TOML))?
            .is_some_and(|manifest| manifest.has_workspace()),
    )
}

impl PyProjectManifest {
    pub(super) fn load(path: &AbsoluteSystemPath) -> Result<Option<Self>, Error> {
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

    pub(super) fn has_workspace(&self) -> bool {
        self.tool
            .as_ref()
            .and_then(|tool| tool.uv.as_ref())
            .and_then(|uv| uv.workspace.as_ref())
            .is_some()
    }

    pub(super) fn uv(&self) -> Option<&UvToolTable> {
        self.tool.as_ref()?.uv.as_ref()
    }

    pub(super) fn project_name(&self) -> Option<&str> {
        self.project.as_ref()?.name.as_deref()
    }

    pub(super) fn workspace(&self) -> Option<&UvWorkspaceTable> {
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
    pub(super) fn source_override(&self, package: &str) -> Option<bool> {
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
    pub(super) fn source(&self, package: &str) -> Option<&toml::Value> {
        self.uv()?
            .sources
            .iter()
            .find_map(|(name, source)| (normalize_name(name) == package).then_some(source))
    }

    pub(super) fn is_buildable(&self) -> bool {
        self.build_system.is_some() || self.uv().and_then(|uv| uv.package) == Some(true)
    }

    pub(super) fn bundled_uv_build_requirement(&self) -> Option<&str> {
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
    pub(super) fn dependencies_with_kind(&self) -> impl Iterator<Item = (&str, DependencyKind)> {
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

    pub(super) fn tool_declarations(&self, owner: DeclarationOwner) -> ToolDeclarations {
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
    pub(super) fn dependency_group_tools(&self) -> HashMap<&str, HashSet<PythonTool>> {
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

    pub(super) fn default_dependency_groups(&self) -> HashSet<String> {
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
pub(super) enum PythonTool {
    Ruff,
    Black,
    Mypy,
    Ty,
    Pyright,
    Pytest,
}

impl PythonTool {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Ruff => "ruff",
            Self::Black => "black",
            Self::Mypy => "mypy",
            Self::Ty => "ty",
            Self::Pyright => "pyright",
            Self::Pytest => "pytest",
        }
    }

    pub(super) fn from_dependency(dependency: &str) -> Option<Self> {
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

    pub(super) fn supports_role(self, role: ToolRole) -> bool {
        match self {
            Self::Ruff => matches!(role, ToolRole::Lint | ToolRole::Format),
            Self::Black => role == ToolRole::Format,
            Self::Mypy | Self::Ty | Self::Pyright => role == ToolRole::Check,
            Self::Pytest => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolRole {
    Lint,
    Format,
    Check,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DeclarationOwner {
    Root,
    Member,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct DependencyGroup {
    pub(super) name: String,
    pub(super) is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ToolDeclaration {
    pub(super) owner: DeclarationOwner,
    pub(super) group: Option<DependencyGroup>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ToolDeclarations(pub(super) BTreeMap<PythonTool, ToolDeclaration>);

impl ToolDeclarations {
    pub(super) fn insert(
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

    pub(super) fn for_role(&self, role: ToolRole) -> Self {
        Self(
            self.0
                .iter()
                .filter(|(tool, _)| tool.supports_role(role))
                .map(|(tool, declaration)| (*tool, declaration.clone()))
                .collect(),
        )
    }

    pub(super) fn execution(&self, tool: PythonTool) -> Option<ToolExecution> {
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
pub(super) enum ExecutionOwner {
    Root,
    Member,
    AllMembers,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ToolExecution {
    pub(super) owner: ExecutionOwner,
    pub(super) group: Option<DependencyGroup>,
}

impl ToolExecution {
    pub(super) fn activation_group(&self) -> Option<&str> {
        self.group
            .as_ref()
            .filter(|group| !group.is_default)
            .map(|group| group.name.as_str())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct QualityPlan {
    pub(super) lint: BTreeMap<PythonTool, ToolExecution>,
    pub(super) format: BTreeMap<PythonTool, ToolExecution>,
    pub(super) check: BTreeMap<PythonTool, ToolExecution>,
    pub(super) lint_homogeneous: bool,
    pub(super) format_homogeneous: bool,
    pub(super) check_homogeneous: bool,
}

impl QualityPlan {
    pub(super) fn effective(root: &ToolDeclarations, member: &ToolDeclarations) -> Self {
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

    pub(super) fn homogeneous(plans: &[Self]) -> Self {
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
    pub(super) fn uses_root_tools(&self) -> bool {
        self.lint
            .values()
            .chain(self.format.values())
            .chain(self.check.values())
            .any(|execution| execution.owner == ExecutionOwner::Root)
    }
}

/// Extract and validate the user-declared workspace name from the
/// `[tool.turbo]` table.
pub(super) fn workspace_name(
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
