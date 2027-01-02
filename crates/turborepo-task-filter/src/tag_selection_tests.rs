use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    future::Future,
    sync::OnceLock,
};

use proptest::{
    prelude::*,
    test_runner::{Config as ProptestConfig, FileFailurePersistence, contextualize_config},
};
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
use turborepo_repository::{
    change_mapper::{LockfileContents, PackageInclusionReason},
    discovery::{DiscoveryResponse, WorkspaceData},
    package_graph::{PackageGraph, PackageName},
    package_json::PackageJson,
    package_manager::JsPackageManager,
};
use turborepo_scope::{
    ChangedFilesDetector, GitChangeDetector, GitRange, ResolutionError, Selection, TargetSelector,
    resolve_packages_with_change_detector,
};
use turborepo_spanned::Spanned;
use turborepo_task_id::{TaskId, TaskName};
use turborepo_types::{
    ScopeOpts, TaskCommandOverride, TaskDefinition, TaskInputChanges, TaskInputs,
};

use crate::{
    Building, TaskFilterConstraints, TaskGraph, TaskSelectorContext,
    affected_task_ids_with_managed_setup, filter_engine_to_tasks_with_context,
    resolve_affected_tasks,
};

const DEFAULT_CASES: u32 = 64;
const EXTENDED_CASES: u32 = 512;

const TAG_VOCAB: [&str; 6] = ["ci", "shared", "local", "root-only", "ci...", "missing"];
const TASK_NAMES: [&str; 6] = ["build", "test", "lint", "sidecar", "prepare", "watcher"];

fn proptest_config(cases: u32) -> ProptestConfig {
    contextualize_config(ProptestConfig {
        cases,
        source_file: Some(file!()),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    })
}

fn block_on<F: Future>(future: F) -> F::Output {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    let runtime = RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    });
    runtime.block_on(future)
}

fn test_repo_root() -> &'static AbsoluteSystemPath {
    static ROOT: OnceLock<(tempfile::TempDir, AbsoluteSystemPathBuf)> = OnceLock::new();
    &ROOT
        .get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let path = AbsoluteSystemPathBuf::try_from(dir.path()).unwrap();
            for index in 0..3 {
                path.join_components(&["packages", &format!("p{index}")])
                    .create_dir_all()
                    .unwrap();
            }
            (dir, path)
        })
        .1
}

fn quote_json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                write!(out, "\\u{:04x}", c as u32).unwrap();
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn format_tag_token(label: &str) -> String {
    let plain = !label.is_empty()
        && label
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'));
    if plain {
        format!("tag:{label}")
    } else {
        format!("tag:{}", quote_json_string(label))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelectionMode {
    LegacyPackageWithTags,
    FilterUsingTasks,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum PkgNode {
    Root,
    Workspace(usize),
}

impl PkgNode {
    fn package_name(self) -> PackageName {
        match self {
            Self::Root => PackageName::Root,
            Self::Workspace(index) => PackageName::from(format!("p{index}")),
        }
    }

    fn dir_pattern(self) -> String {
        match self {
            Self::Root => ".".to_string(),
            Self::Workspace(index) => format!("packages/p{index}"),
        }
    }
}

#[derive(Clone, Debug)]
struct TaskSpec {
    pkg: PkgNode,
    name: &'static str,
    tags: Vec<String>,
    scoped_src_inputs: bool,
    has_command: bool,
}

impl TaskSpec {
    fn task_id(&self) -> TaskId<'static> {
        match self.pkg {
            PkgNode::Root => TaskId::new("//", self.name).into_owned(),
            PkgNode::Workspace(index) => TaskId::new(&format!("p{index}"), self.name).into_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ChangedFile {
    Src(usize),
    NonInput(usize),
    GlobalTurboJson,
    CustomGlobalDep,
    ManagedSetupLock,
}

impl ChangedFile {
    fn path(self) -> AnchoredSystemPathBuf {
        let raw = match self {
            Self::Src(index) => format!("packages/p{index}/src/index.ts"),
            Self::NonInput(index) => format!("packages/p{index}/README.md"),
            Self::GlobalTurboJson => "turbo.json".to_string(),
            Self::CustomGlobalDep => "shared/global.txt".to_string(),
            Self::ManagedSetupLock => "turbo.lock".to_string(),
        };
        AnchoredSystemPathBuf::try_from(raw.as_str()).unwrap()
    }
}

#[derive(Clone, Debug)]
enum Direction {
    None,
    Deps { exclude_self: bool },
    Dependents { exclude_self: bool },
    Both { exclude_self: bool },
}

#[derive(Clone, Debug)]
enum SelectorSpec {
    Tag {
        label: String,
        dir: Option<PkgNode>,
        git_range: bool,
        match_dependencies: bool,
        direction: Direction,
        exclude: bool,
    },
    Package {
        target: PkgTarget,
        direction: Direction,
        exclude: bool,
    },
}

#[derive(Clone, Copy, Debug)]
enum PkgTarget {
    Exact(usize),
    PrefixGlob,
    Root,
}

impl SelectorSpec {
    fn is_tag(&self) -> bool {
        matches!(self, Self::Tag { .. })
    }

    fn is_exclude(&self) -> bool {
        match self {
            Self::Tag { exclude, .. } | Self::Package { exclude, .. } => *exclude,
        }
    }

    fn pattern(&self) -> String {
        match self {
            Self::Tag {
                label,
                dir,
                git_range,
                match_dependencies,
                direction,
                exclude,
            } => {
                let mut core = format_tag_token(label);
                if let Some(pkg) = dir {
                    core.push('{');
                    core.push_str(&pkg.dir_pattern());
                    core.push('}');
                }
                let body = if *match_dependencies {
                    format!("{core}...[main]")
                } else {
                    if *git_range {
                        core.push_str("[main]");
                    }
                    apply_direction(&core, direction)
                };
                if *exclude { format!("!{body}") } else { body }
            }
            Self::Package {
                target,
                direction,
                exclude,
            } => {
                let core = match target {
                    PkgTarget::Exact(index) => format!("p{index}"),
                    PkgTarget::PrefixGlob => "p*".to_string(),
                    PkgTarget::Root => "//".to_string(),
                };
                let body = apply_direction(&core, direction);
                if *exclude { format!("!{body}") } else { body }
            }
        }
    }
}

fn apply_direction(core: &str, direction: &Direction) -> String {
    match direction {
        Direction::None => core.to_string(),
        Direction::Deps {
            exclude_self: false,
        } => format!("{core}..."),
        Direction::Deps { exclude_self: true } => format!("{core}^..."),
        Direction::Dependents {
            exclude_self: false,
        } => format!("...{core}"),
        Direction::Dependents { exclude_self: true } => format!("...^{core}"),
        Direction::Both {
            exclude_self: false,
        } => format!("...{core}..."),
        Direction::Both { exclude_self: true } => format!("...^{core}..."),
    }
}

#[derive(Clone, Debug)]
struct TagWorld {
    pkg_count: usize,
    pkg_edges: Vec<(usize, usize)>,
    root_tags: BTreeSet<String>,
    pkg_tags: Vec<BTreeSet<String>>,
    tasks: Vec<TaskSpec>,
    dep_edges: Vec<(usize, usize)>,
    with_edges: Vec<(usize, usize)>,
    changed_files: Vec<ChangedFile>,
    custom_global_dep: bool,
    managed_setup: bool,
    selectors: Vec<SelectorSpec>,
    affected: bool,
    always_include: Vec<usize>,
}

impl TagWorld {
    fn global_deps(&self) -> Vec<String> {
        if self.custom_global_dep {
            vec!["shared/**".to_string()]
        } else {
            Vec::new()
        }
    }

    fn changed_paths(&self) -> HashSet<AnchoredSystemPathBuf> {
        self.changed_files.iter().map(|file| file.path()).collect()
    }

    fn package_has_tag(&self, package: &PackageName, label: &str) -> bool {
        match package {
            PackageName::Root => self.root_tags.contains(label),
            PackageName::Other(name) => name
                .strip_prefix('p')
                .and_then(|rest| rest.parse::<usize>().ok())
                .and_then(|index| self.pkg_tags.get(index))
                .is_some_and(|tags| tags.contains(label)),
        }
    }

    fn task_has_tag(&self, task_idx: usize, label: &str) -> bool {
        let task = &self.tasks[task_idx];
        let pkg_tagged = match task.pkg {
            PkgNode::Root => self.root_tags.contains(label),
            PkgNode::Workspace(index) => self.pkg_tags[index].contains(label),
        };
        pkg_tagged || task.tags.iter().any(|tag| tag == label)
    }

    fn is_global_change(&self) -> bool {
        self.changed_files.iter().any(|file| match file {
            ChangedFile::GlobalTurboJson => true,
            ChangedFile::CustomGlobalDep => self.custom_global_dep,
            ChangedFile::ManagedSetupLock => self.managed_setup,
            ChangedFile::Src(_) | ChangedFile::NonInput(_) => false,
        })
    }

    fn directly_affected_tasks(&self) -> BTreeSet<usize> {
        if self.is_global_change() {
            return (0..self.tasks.len()).collect();
        }
        let mut affected = BTreeSet::new();
        for (idx, task) in self.tasks.iter().enumerate() {
            let hit = match task.pkg {
                PkgNode::Root => !task.scoped_src_inputs && !self.changed_files.is_empty(),
                PkgNode::Workspace(pkg_idx) => self.changed_files.iter().any(|file| match file {
                    ChangedFile::Src(changed_pkg) => *changed_pkg == pkg_idx,
                    ChangedFile::NonInput(changed_pkg) => {
                        *changed_pkg == pkg_idx && !task.scoped_src_inputs
                    }
                    ChangedFile::GlobalTurboJson
                    | ChangedFile::CustomGlobalDep
                    | ChangedFile::ManagedSetupLock => false,
                }),
            };
            if hit {
                affected.insert(idx);
            }
        }
        affected
    }

    fn directly_changed_packages(&self) -> BTreeSet<PkgNode> {
        if self.is_global_change() {
            let mut all = BTreeSet::from([PkgNode::Root]);
            for idx in 0..self.pkg_count {
                all.insert(PkgNode::Workspace(idx));
            }
            return all;
        }
        let mut changed = BTreeSet::new();
        for file in &self.changed_files {
            match file {
                ChangedFile::Src(pkg) | ChangedFile::NonInput(pkg) => {
                    changed.insert(PkgNode::Workspace(*pkg));
                }
                ChangedFile::GlobalTurboJson
                | ChangedFile::CustomGlobalDep
                | ChangedFile::ManagedSetupLock => {}
            }
        }
        changed
    }

    fn pkg_dep_closure(&self, seeds: &BTreeSet<PkgNode>) -> BTreeSet<PkgNode> {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<_> = seeds.iter().copied().collect();
        while let Some(node) = stack.pop() {
            if !seen.insert(node) {
                continue;
            }
            if let PkgNode::Workspace(dep_idx) = node {
                for &(dependent, dependency) in &self.pkg_edges {
                    if dependent == dep_idx {
                        stack.push(PkgNode::Workspace(dependency));
                    }
                }
            }
        }
        seen
    }

    fn pkg_dependents_closure(&self, seeds: &BTreeSet<PkgNode>) -> BTreeSet<PkgNode> {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<_> = seeds.iter().copied().collect();
        while let Some(node) = stack.pop() {
            if !seen.insert(node) {
                continue;
            }
            if let PkgNode::Workspace(dep_idx) = node {
                for &(dependent, dependency) in &self.pkg_edges {
                    if dependency == dep_idx {
                        stack.push(PkgNode::Workspace(dependent));
                    }
                }
            }
        }
        seen
    }

    fn task_dep_closure(&self, seeds: &BTreeSet<usize>) -> BTreeSet<usize> {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<_> = seeds.iter().copied().collect();
        while let Some(node) = stack.pop() {
            if !seen.insert(node) {
                continue;
            }
            for &(dependent, dependency) in &self.dep_edges {
                if dependent == node {
                    stack.push(dependency);
                }
            }
        }
        seen
    }

    fn task_dependents_closure(&self, seeds: &BTreeSet<usize>) -> BTreeSet<usize> {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<_> = seeds.iter().copied().collect();
        while let Some(node) = stack.pop() {
            if !seen.insert(node) {
                continue;
            }
            for &(dependent, dependency) in &self.dep_edges {
                if dependency == node {
                    stack.push(dependent);
                }
            }
        }
        seen
    }

    fn execution_closure(&self, seeds: &BTreeSet<usize>) -> BTreeSet<usize> {
        let mut set = seeds.clone();
        loop {
            let before = set.len();
            let deps = self.task_dep_closure(&set);
            set.extend(deps);
            let snapshot: Vec<_> = set.iter().copied().collect();
            for task in snapshot {
                for &(source, sibling) in &self.with_edges {
                    if source == task {
                        set.insert(sibling);
                    }
                }
            }
            if set.len() == before {
                return set;
            }
        }
    }

    fn tasks_in_packages(&self, packages: &BTreeSet<PkgNode>) -> BTreeSet<usize> {
        self.tasks
            .iter()
            .enumerate()
            .filter_map(|(idx, task)| packages.contains(&task.pkg).then_some(idx))
            .collect()
    }

    fn eval_package_selector_on_pkg_graph(
        &self,
        target: PkgTarget,
        direction: &Direction,
    ) -> BTreeSet<PkgNode> {
        let base: BTreeSet<PkgNode> = match target {
            PkgTarget::Exact(index) => BTreeSet::from([PkgNode::Workspace(index)]),
            PkgTarget::Root => BTreeSet::from([PkgNode::Root]),
            PkgTarget::PrefixGlob => (0..self.pkg_count).map(PkgNode::Workspace).collect(),
        };
        if matches!(direction, Direction::None) {
            return base;
        }
        let mut result = BTreeSet::new();
        for &node in &base {
            let single = BTreeSet::from([node]);
            match direction {
                Direction::None => {}
                Direction::Deps { exclude_self } => {
                    let mut deps = self.pkg_dep_closure(&single);
                    deps.remove(&node);
                    result.extend(deps);
                    if !exclude_self {
                        result.insert(node);
                    }
                }
                Direction::Dependents { exclude_self } => {
                    let mut dependents = self.pkg_dependents_closure(&single);
                    dependents.remove(&node);
                    result.extend(dependents);
                    if !exclude_self {
                        result.insert(node);
                    }
                }
                Direction::Both { exclude_self } => {
                    let mut deps = self.pkg_dep_closure(&single);
                    deps.remove(&node);
                    let mut dependents = self.pkg_dependents_closure(&single);
                    dependents.remove(&node);
                    let deps_of_dependents = self.pkg_dep_closure(&dependents);
                    result.extend(deps);
                    result.extend(dependents);
                    result.extend(deps_of_dependents);
                    if !exclude_self {
                        result.insert(node);
                    }
                }
            }
        }
        result
    }

    fn eval_selector(&self, mode: SelectionMode, selector: &SelectorSpec) -> BTreeSet<usize> {
        match selector {
            SelectorSpec::Package {
                target, direction, ..
            } if mode == SelectionMode::LegacyPackageWithTags => {
                let pkgs = self.eval_package_selector_on_pkg_graph(*target, direction);
                self.tasks_in_packages(&pkgs)
            }
            SelectorSpec::Package {
                target, direction, ..
            } => {
                let base_pkgs: BTreeSet<PkgNode> = match target {
                    PkgTarget::Exact(index) => BTreeSet::from([PkgNode::Workspace(*index)]),
                    PkgTarget::Root => BTreeSet::from([PkgNode::Root]),
                    PkgTarget::PrefixGlob => (0..self.pkg_count).map(PkgNode::Workspace).collect(),
                };
                let base = self.tasks_in_packages(&base_pkgs);
                self.apply_task_direction(&base, direction)
            }
            SelectorSpec::Tag {
                label,
                dir,
                git_range,
                match_dependencies,
                direction,
                ..
            } => {
                let tag_matches: BTreeSet<usize> = (0..self.tasks.len())
                    .filter(|&idx| {
                        dir.is_none_or(|pkg| self.tasks[idx].pkg == pkg)
                            && self.task_has_tag(idx, label)
                    })
                    .collect();

                if *match_dependencies {
                    let candidates = self.task_dep_closure(&tag_matches);
                    let affected = self.directly_affected_tasks();
                    return candidates.intersection(&affected).copied().collect();
                }

                let base = if *git_range {
                    let affected = self.directly_affected_tasks();
                    tag_matches.intersection(&affected).copied().collect()
                } else {
                    tag_matches
                };
                self.apply_task_direction(&base, direction)
            }
        }
    }

    fn apply_task_direction(
        &self,
        base: &BTreeSet<usize>,
        direction: &Direction,
    ) -> BTreeSet<usize> {
        let mut result = BTreeSet::new();
        let (deps, dependents, exclude_self) = match direction {
            Direction::None => (false, false, false),
            Direction::Deps { exclude_self } => (true, false, *exclude_self),
            Direction::Dependents { exclude_self } => (false, true, *exclude_self),
            Direction::Both { exclude_self } => (true, true, *exclude_self),
        };
        if deps {
            result.extend(self.task_dep_closure(base));
        }
        if dependents {
            result.extend(self.task_dependents_closure(base));
        }
        if deps || dependents {
            if exclude_self {
                for node in base {
                    result.remove(node);
                }
            } else {
                result.extend(base);
            }
        } else {
            result.extend(base);
        }
        result
    }

    fn expected_affected_set(&self, mode: SelectionMode) -> BTreeSet<usize> {
        match mode {
            SelectionMode::LegacyPackageWithTags => {
                let changed = self.directly_changed_packages();
                let affected_pkgs = self.pkg_dependents_closure(&changed);
                self.tasks_in_packages(&affected_pkgs)
            }
            SelectionMode::FilterUsingTasks => {
                let direct = self.directly_affected_tasks();
                self.task_dependents_closure(&direct)
            }
        }
    }

    fn expected_selected_tasks(&self, mode: SelectionMode) -> BTreeSet<TaskId<'static>> {
        let include: Vec<_> = self.selectors.iter().filter(|s| !s.is_exclude()).collect();
        let exclude: Vec<_> = self.selectors.iter().filter(|s| s.is_exclude()).collect();

        let mut selected: BTreeSet<usize> = if include.is_empty() {
            (0..self.tasks.len()).collect()
        } else {
            let mut union = BTreeSet::new();
            for selector in include {
                union.extend(self.eval_selector(mode, selector));
            }
            union
        };

        if self.affected {
            let affected = self.expected_affected_set(mode);
            selected.retain(|idx| affected.contains(idx));
        }

        for selector in exclude {
            let excluded = self.eval_selector(mode, selector);
            selected.retain(|idx| !excluded.contains(idx));
        }

        for &idx in &self.always_include {
            selected.insert(idx);
        }

        if selected.is_empty() {
            return BTreeSet::new();
        }

        let closed = self.execution_closure(&selected);
        closed
            .into_iter()
            .map(|idx| self.tasks[idx].task_id())
            .collect()
    }

    async fn build_pkg_graph(&self, root: &AbsoluteSystemPath) -> PackageGraph {
        let mut workspaces = Vec::with_capacity(self.pkg_count);
        let mut manifests = HashMap::new();
        for index in 0..self.pkg_count {
            let name = format!("p{index}");
            let path = root.join_components(&["packages", &name, "package.json"]);
            workspaces.push(WorkspaceData::new(path.clone(), None).unwrap());
            let mut dependencies = BTreeMap::new();
            for &(dependent, dependency) in &self.pkg_edges {
                if dependent == index {
                    dependencies.insert(format!("p{dependency}"), "*".to_string());
                }
            }
            manifests.insert(
                path,
                PackageJson {
                    name: Some(Spanned::new(name)),
                    dependencies: (!dependencies.is_empty()).then_some(dependencies),
                    ..Default::default()
                },
            );
        }
        let response = DiscoveryResponse {
            workspaces,
            package_manager: JsPackageManager::npm(),
        };
        turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_package_discovery(move || {
                let response = response.clone();
                async move { Ok(response) }
            })
            .with_package_json_loader(move |path: &AbsoluteSystemPath| {
                manifests.get(path).cloned().ok_or_else(|| {
                    turborepo_repository::package_json::Error::Io {
                        operation: "manifest_loader",
                        source: std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            format!("missing test manifest at {path}"),
                        ),
                    }
                })
            })
            .without_external_dependencies()
            .build()
            .await
            .unwrap()
    }

    fn build_engine(&self) -> TaskGraph {
        let mut engine: TaskGraph<Building> = TaskGraph::new();
        let ids: Vec<_> = self.tasks.iter().map(TaskSpec::task_id).collect();
        for (idx, task) in self.tasks.iter().enumerate() {
            let mut siblings = Vec::new();
            for &(source, sibling) in &self.with_edges {
                if source == idx {
                    let target_id = &ids[sibling];
                    let raw = if self.tasks[sibling].pkg == task.pkg {
                        self.tasks[sibling].name.to_string()
                    } else {
                        target_id.to_string()
                    };
                    siblings.push(Spanned::new(TaskName::from(raw)));
                }
            }
            let inputs = if task.scoped_src_inputs {
                TaskInputs {
                    globs: vec!["src/**".to_string()],
                    default: false,
                    ..Default::default()
                }
            } else {
                TaskInputs::default()
            };
            let def = TaskDefinition {
                tags: task.tags.clone(),
                inputs,
                with: (!siblings.is_empty()).then_some(siblings),
                command: task
                    .has_command
                    .then(|| TaskCommandOverride::Argv(vec!["run".to_string()])),
                ..Default::default()
            };
            engine.get_index(&ids[idx]);
            engine.add_definition(ids[idx].clone(), def);
        }
        for &(dependent, dependency) in &self.dep_edges {
            let from = engine.get_index(&ids[dependent]);
            let to = engine.get_index(&ids[dependency]);
            engine.task_graph_mut().add_edge(from, to, ());
        }
        engine.seal()
    }
}

struct FixedTaskScm {
    files: HashSet<AnchoredSystemPathBuf>,
}

impl ChangedFilesDetector for FixedTaskScm {
    fn changed_files(
        &self,
        _turbo_root: &AbsoluteSystemPath,
        _range: &GitRange,
    ) -> Result<
        Result<HashSet<AnchoredSystemPathBuf>, turborepo_scm::git::InvalidRange>,
        turborepo_scm::Error,
    > {
        Ok(Ok(self.files.clone()))
    }

    fn task_input_changes(
        &self,
        _turbo_root: &AbsoluteSystemPath,
        _range: &GitRange,
    ) -> Result<Result<TaskInputChanges, turborepo_scm::git::InvalidRange>, turborepo_scm::Error>
    {
        Ok(Ok(TaskInputChanges::from_tracked(self.files.clone())))
    }
}

struct FixedPackageDetector {
    changed: BTreeSet<PackageName>,
}

impl GitChangeDetector for FixedPackageDetector {
    fn changed_packages(
        &self,
        _range: &GitRange,
    ) -> Result<HashMap<PackageName, PackageInclusionReason>, ResolutionError> {
        Ok(self
            .changed
            .iter()
            .cloned()
            .map(|name| {
                (
                    name,
                    PackageInclusionReason::IncludedByFilter {
                        filters: Vec::new(),
                    },
                )
            })
            .collect())
    }
}

struct StrictEntrypoints<'a> {
    candidates: &'a HashSet<TaskId<'static>>,
    orchestration: &'a HashMap<String, HashSet<TaskId<'static>>>,
}

fn run_world_in_mode(
    world: &TagWorld,
    pkg_graph: &PackageGraph,
    root: &AbsoluteSystemPath,
    mode: SelectionMode,
    strict_entrypoints: Option<StrictEntrypoints<'_>>,
) -> BTreeSet<TaskId<'static>> {
    let engine = world.build_engine();
    let selectors: Vec<TargetSelector> = world
        .selectors
        .iter()
        .map(|spec| {
            let pattern = spec.pattern();
            pattern
                .parse()
                .unwrap_or_else(|err| panic!("invalid generated selector {pattern:?}: {err}"))
        })
        .collect();
    let global_deps = world.global_deps();
    let scm = FixedTaskScm {
        files: world.changed_paths(),
    };
    let changed_packages: BTreeSet<PackageName> = world
        .directly_changed_packages()
        .into_iter()
        .map(PkgNode::package_name)
        .collect();

    let mut package_selections = HashMap::new();
    if mode == SelectionMode::LegacyPackageWithTags {
        for selector in selectors.iter().filter(|selector| selector.tag.is_none()) {
            let mut package_selector = selector.clone();
            package_selector.exclude = false;
            let scope_opts = ScopeOpts::default();
            let selection = Selection::from_scope_opts(&scope_opts, [package_selector])
                .without_affected_range();
            let detector = FixedPackageDetector {
                changed: changed_packages.clone(),
            };
            let (packages, _) =
                resolve_packages_with_change_detector(&selection, root, pkg_graph, detector)
                    .unwrap();
            package_selections.insert(selector.raw.clone(), packages.into_keys().collect());
        }
    }

    let affected_constraint = if world.affected {
        match mode {
            SelectionMode::FilterUsingTasks => {
                let range = (Some("main".to_string()), Some("HEAD".to_string()));
                Some(
                    resolve_affected_tasks(
                        &engine,
                        &range,
                        pkg_graph,
                        &scm,
                        root,
                        &global_deps,
                        world.managed_setup,
                    )
                    .unwrap(),
                )
            }
            SelectionMode::LegacyPackageWithTags => {
                let scope_opts = ScopeOpts {
                    affected_range: Some((Some("main".to_string()), Some("HEAD".to_string()))),
                    ..Default::default()
                };
                let selection =
                    Selection::from_scope_opts(&scope_opts, Vec::new()).without_package_inference();
                let detector = FixedPackageDetector {
                    changed: changed_packages,
                };
                let (packages, _) =
                    resolve_packages_with_change_detector(&selection, root, pkg_graph, detector)
                        .unwrap();
                Some(engine.task_ids_for_packages(&packages.into_keys().collect()))
            }
        }
    } else {
        None
    };

    let always_include: HashSet<TaskId<'static>> = world
        .always_include
        .iter()
        .map(|&idx| world.tasks[idx].task_id())
        .collect();
    let excluded_entrypoints = HashSet::new();
    let package_has_tag =
        |package: &PackageName, label: &str| world.package_has_tag(package, label);

    let filtered = filter_engine_to_tasks_with_context(
        engine,
        &selectors,
        TaskFilterConstraints {
            affected: affected_constraint.as_ref(),
            always_include: &always_include,
            entrypoints: strict_entrypoints.as_ref().map(|strict| strict.candidates),
            excluded_entrypoints: &excluded_entrypoints,
            orchestration_entrypoints: strict_entrypoints
                .as_ref()
                .map(|strict| strict.orchestration),
        },
        pkg_graph,
        &scm,
        root,
        &TaskSelectorContext {
            managed_setup: world.managed_setup,
            global_deps: &global_deps,
            package_has_tag: &package_has_tag,
            package_selections: &package_selections,
        },
    )
    .unwrap();

    filtered.task_ids().cloned().collect()
}

fn check_world(world: &TagWorld) -> Result<(), TestCaseError> {
    let root = test_repo_root();
    let pkg_graph = block_on(world.build_pkg_graph(root));
    let engine = world.build_engine();
    let global_deps = world.global_deps();

    let direct_actual: BTreeSet<TaskId<'static>> = affected_task_ids_with_managed_setup(
        &engine,
        &pkg_graph,
        &TaskInputChanges::from_tracked(world.changed_paths()),
        &global_deps,
        world.managed_setup,
        || LockfileContents::Unchanged,
    )
    .into_iter()
    .collect();
    let direct_expected: BTreeSet<TaskId<'static>> = world
        .directly_affected_tasks()
        .into_iter()
        .map(|idx| world.tasks[idx].task_id())
        .collect();
    prop_assert_eq!(
        direct_actual,
        direct_expected,
        "task_change_detector directly affected mismatch"
    );

    let scm = FixedTaskScm {
        files: world.changed_paths(),
    };
    let affected_actual: BTreeSet<TaskId<'static>> = resolve_affected_tasks(
        &engine,
        &(Some("main".to_string()), Some("HEAD".to_string())),
        &pkg_graph,
        &scm,
        root,
        &global_deps,
        world.managed_setup,
    )
    .unwrap()
    .into_iter()
    .collect();
    let affected_expected: BTreeSet<TaskId<'static>> = world
        .expected_affected_set(SelectionMode::FilterUsingTasks)
        .into_iter()
        .map(|idx| world.tasks[idx].task_id())
        .collect();
    prop_assert_eq!(
        affected_actual,
        affected_expected,
        "resolve_affected_tasks mismatch"
    );

    let mode1_actual = run_world_in_mode(
        world,
        &pkg_graph,
        root,
        SelectionMode::LegacyPackageWithTags,
        None,
    );
    let mode1_expected = world.expected_selected_tasks(SelectionMode::LegacyPackageWithTags);
    prop_assert_eq!(
        &mode1_actual,
        &mode1_expected,
        "LegacyPackageWithTags (filterUsingTasks=false) mismatch"
    );

    let mode2_actual = run_world_in_mode(
        world,
        &pkg_graph,
        root,
        SelectionMode::FilterUsingTasks,
        None,
    );
    let mode2_expected = world.expected_selected_tasks(SelectionMode::FilterUsingTasks);
    prop_assert_eq!(
        &mode2_actual,
        &mode2_expected,
        "FilterUsingTasks (filterUsingTasks=true) mismatch"
    );

    if world.selectors.iter().all(SelectorSpec::is_tag) && !world.affected {
        prop_assert_eq!(
            &mode1_actual,
            &mode2_actual,
            "pure tag filters without --affected must match across both modes"
        );
    }

    for (mode, actual) in [
        (SelectionMode::LegacyPackageWithTags, &mode1_actual),
        (SelectionMode::FilterUsingTasks, &mode2_actual),
    ] {
        for &(dependent, dependency) in &world.dep_edges {
            let dep_id = world.tasks[dependent].task_id();
            let target_id = world.tasks[dependency].task_id();
            if actual.contains(&dep_id) {
                prop_assert!(
                    actual.contains(&target_id),
                    "mode {:?} dropped required dependency {} of {}",
                    mode,
                    target_id,
                    dep_id
                );
            }
        }
        for &(source, sibling) in &world.with_edges {
            let source_id = world.tasks[source].task_id();
            let sibling_id = world.tasks[sibling].task_id();
            if actual.contains(&source_id) {
                prop_assert!(
                    actual.contains(&sibling_id),
                    "mode {:?} dropped required `with` sibling {} of {}",
                    mode,
                    sibling_id,
                    source_id
                );
            }
        }
    }

    let root_only_probe = TagWorld {
        root_tags: {
            let mut tags = world.root_tags.clone();
            tags.insert("root-probe".to_string());
            tags
        },
        selectors: vec![SelectorSpec::Tag {
            label: "root-probe".to_string(),
            dir: None,
            git_range: false,
            match_dependencies: false,
            direction: Direction::None,
            exclude: false,
        }],
        affected: false,
        always_include: Vec::new(),
        ..world.clone()
    };
    for mode in [
        SelectionMode::LegacyPackageWithTags,
        SelectionMode::FilterUsingTasks,
    ] {
        let selected = run_world_in_mode(&root_only_probe, &pkg_graph, root, mode, None);
        let root_tasks: BTreeSet<usize> = world
            .tasks
            .iter()
            .enumerate()
            .filter_map(|(idx, task)| (task.pkg == PkgNode::Root).then_some(idx))
            .collect();
        let expected_from_root: BTreeSet<TaskId<'static>> = if root_tasks.is_empty() {
            BTreeSet::new()
        } else {
            world
                .execution_closure(&root_tasks)
                .into_iter()
                .map(|idx| world.tasks[idx].task_id())
                .collect()
        };
        prop_assert_eq!(
            selected,
            expected_from_root,
            "root tag leaked onto workspace tasks in mode {:?}",
            mode
        );
    }

    Ok(())
}

fn tag_strategy() -> impl Strategy<Value = String> {
    prop::sample::select(&TAG_VOCAB[..]).prop_map(ToString::to_string)
}

fn tag_set_strategy() -> impl Strategy<Value = BTreeSet<String>> {
    prop::collection::btree_set(
        prop::sample::select(&TAG_VOCAB[..5]).prop_map(ToString::to_string),
        0..=2,
    )
}

fn direction_strategy() -> impl Strategy<Value = Direction> {
    prop_oneof![
        4 => Just(Direction::None),
        2 => any::<bool>().prop_map(|exclude_self| Direction::Deps { exclude_self }),
        2 => any::<bool>().prop_map(|exclude_self| Direction::Dependents { exclude_self }),
        1 => any::<bool>().prop_map(|exclude_self| Direction::Both { exclude_self }),
    ]
}

fn tag_selector_strategy(pkg_count: usize) -> impl Strategy<Value = SelectorSpec> {
    let dir_strat = prop_oneof![
        4 => Just(None),
        1 => Just(Some(PkgNode::Root)),
        2 => (0..pkg_count).prop_map(|idx| Some(PkgNode::Workspace(idx))),
    ];
    (
        tag_strategy(),
        dir_strat,
        any::<bool>(),
        any::<bool>(),
        direction_strategy(),
        any::<bool>(),
    )
        .prop_map(
            |(label, dir, git_range, match_deps_flag, direction, exclude)| {
                let match_dependencies = git_range && match_deps_flag;
                let direction = if match_dependencies {
                    Direction::None
                } else {
                    direction
                };
                SelectorSpec::Tag {
                    label,
                    dir,
                    git_range,
                    match_dependencies,
                    direction,
                    exclude,
                }
            },
        )
}

fn pkg_selector_strategy(pkg_count: usize) -> impl Strategy<Value = SelectorSpec> {
    let target_strat = prop_oneof![
        3 => (0..pkg_count).prop_map(PkgTarget::Exact),
        1 => Just(PkgTarget::PrefixGlob),
        1 => Just(PkgTarget::Root),
    ];
    (target_strat, direction_strategy(), any::<bool>()).prop_map(|(target, direction, exclude)| {
        SelectorSpec::Package {
            target,
            direction,
            exclude,
        }
    })
}

fn world_strategy() -> impl Strategy<Value = TagWorld> {
    (2usize..=3).prop_flat_map(|pkg_count| {
        let mut possible_pkg_edges = Vec::new();
        for dependent in 0..pkg_count {
            for dependency in (dependent + 1)..pkg_count {
                possible_pkg_edges.push((dependent, dependency));
            }
        }
        let pkg_edges_strat = prop::collection::vec(any::<bool>(), possible_pkg_edges.len())
            .prop_map(move |mask| {
                possible_pkg_edges
                    .iter()
                    .zip(mask)
                    .filter_map(|(&edge, keep)| keep.then_some(edge))
                    .collect::<Vec<_>>()
            });

        let task_slot_strat = prop::collection::vec(
            (
                prop_oneof![
                    1 => Just(PkgNode::Root),
                    3 => (0..pkg_count).prop_map(PkgNode::Workspace),
                ],
                0..TASK_NAMES.len(),
                prop::collection::vec(
                    prop::sample::select(&TAG_VOCAB[..5]).prop_map(ToString::to_string),
                    0..=3,
                ),
                any::<bool>(),
                any::<bool>(),
            ),
            3..=6,
        )
        .prop_map(|raw| {
            let mut seen = BTreeSet::new();
            let mut tasks = Vec::new();
            for (pkg, name_idx, tags, scoped_src_inputs, has_command) in raw {
                let name = TASK_NAMES[name_idx];
                if seen.insert((pkg, name)) {
                    tasks.push(TaskSpec {
                        pkg,
                        name,
                        tags,
                        scoped_src_inputs,
                        has_command,
                    });
                }
            }
            if tasks.is_empty() {
                tasks.push(TaskSpec {
                    pkg: PkgNode::Workspace(0),
                    name: "build",
                    tags: vec!["ci".to_string()],
                    scoped_src_inputs: false,
                    has_command: true,
                });
            }
            tasks
        });

        (
            Just(pkg_count),
            pkg_edges_strat,
            tag_set_strategy(),
            prop::collection::vec(tag_set_strategy(), pkg_count),
            task_slot_strat,
        )
            .prop_flat_map(|(pkg_count, pkg_edges, root_tags, pkg_tags, tasks)| {
                let task_count = tasks.len();
                let mut possible_dep_edges = Vec::new();
                for dependent in 0..task_count {
                    for dependency in (dependent + 1)..task_count {
                        possible_dep_edges.push((dependent, dependency));
                    }
                }
                let dep_edges_strat =
                    prop::collection::vec(any::<bool>(), possible_dep_edges.len()).prop_map(
                        move |mask| {
                            possible_dep_edges
                                .iter()
                                .zip(mask)
                                .filter_map(|(&edge, keep)| keep.then_some(edge))
                                .collect::<Vec<_>>()
                        },
                    );

                let with_edges_strat = if task_count >= 2 {
                    prop::collection::vec((0..task_count, 0..task_count), 0..=3)
                        .prop_map(|pairs| {
                            let mut set = BTreeSet::new();
                            for (src, dst) in pairs {
                                if src != dst {
                                    set.insert((src, dst));
                                }
                            }
                            set.into_iter().collect::<Vec<_>>()
                        })
                        .boxed()
                } else {
                    Just(Vec::new()).boxed()
                };

                let changed_file_strat = prop::collection::btree_set(
                    prop_oneof![
                        3 => (0..pkg_count).prop_map(ChangedFile::Src),
                        3 => (0..pkg_count).prop_map(ChangedFile::NonInput),
                        1 => Just(ChangedFile::GlobalTurboJson),
                        1 => Just(ChangedFile::CustomGlobalDep),
                        1 => Just(ChangedFile::ManagedSetupLock),
                    ],
                    0..=3,
                )
                .prop_map(|set| set.into_iter().collect::<Vec<_>>());

                let selectors_strat = (
                    prop::collection::vec(tag_selector_strategy(pkg_count), 1..=3),
                    prop::collection::vec(pkg_selector_strategy(pkg_count), 0..=2),
                )
                    .prop_map(|(mut tag_sels, pkg_sels)| {
                        tag_sels.extend(pkg_sels);
                        tag_sels
                    });

                let always_include_strat = prop::collection::btree_set(0..task_count, 0..=1)
                    .prop_map(|set| set.into_iter().collect::<Vec<_>>());

                (
                    dep_edges_strat,
                    with_edges_strat,
                    changed_file_strat,
                    any::<bool>(),
                    any::<bool>(),
                    selectors_strat,
                    any::<bool>(),
                    always_include_strat,
                )
                    .prop_map(
                        move |(
                            dep_edges,
                            with_edges,
                            changed_files,
                            custom_global_dep,
                            managed_setup,
                            selectors,
                            affected,
                            always_include,
                        )| TagWorld {
                            pkg_count,
                            pkg_edges: pkg_edges.clone(),
                            root_tags: root_tags.clone(),
                            pkg_tags: pkg_tags.clone(),
                            tasks: tasks.clone(),
                            dep_edges,
                            with_edges,
                            changed_files,
                            custom_global_dep,
                            managed_setup,
                            selectors,
                            affected,
                            always_include,
                        },
                    )
            })
    })
}

#[test]
fn proptest_tag_and_task_filter_combinations_match_oracle_in_both_modes() {
    proptest!(proptest_config(DEFAULT_CASES), |(world in world_strategy())| {
        check_world(&world)?;
    });
}

#[test]
#[ignore = "extended tag selection exploration; run with --ignored"]
fn extended_tag_and_task_filter_combinations_match_oracle_in_both_modes() {
    proptest!(proptest_config(EXTENDED_CASES), |(world in world_strategy())| {
        check_world(&world)?;
    });
}

#[test]
fn quoted_and_special_tag_labels_exhaustive_table_in_both_modes() {
    let labels = [
        "",
        "ci.",
        "ci...",
        "ci[main]{dir}",
        "...^![]{}",
        "quote\"slash\\",
        "line\n\t\0",
        "é🚀",
    ];
    let root = test_repo_root();
    let base_world = TagWorld {
        pkg_count: 3,
        pkg_edges: vec![(0, 2)],
        root_tags: BTreeSet::new(),
        pkg_tags: vec![
            labels.iter().map(|label| (*label).to_string()).collect(),
            BTreeSet::new(),
            BTreeSet::new(),
        ],
        tasks: vec![
            TaskSpec {
                pkg: PkgNode::Workspace(0),
                name: "build",
                tags: Vec::new(),
                scoped_src_inputs: false,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(0),
                name: "test",
                tags: Vec::new(),
                scoped_src_inputs: false,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(1),
                name: "build",
                tags: labels.iter().map(|label| (*label).to_string()).collect(),
                scoped_src_inputs: false,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(1),
                name: "test",
                tags: Vec::new(),
                scoped_src_inputs: false,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(2),
                name: "build",
                tags: Vec::new(),
                scoped_src_inputs: false,
                has_command: true,
            },
        ],
        dep_edges: vec![(0, 4), (1, 0), (3, 2)],
        with_edges: Vec::new(),
        changed_files: Vec::new(),
        custom_global_dep: false,
        managed_setup: false,
        selectors: Vec::new(),
        affected: false,
        always_include: Vec::new(),
    };
    let pkg_graph = block_on(base_world.build_pkg_graph(root));

    let expected_positive: BTreeSet<_> = [
        TaskId::new("p0", "build"),
        TaskId::new("p0", "test"),
        TaskId::new("p1", "build"),
        TaskId::new("p2", "build"),
    ]
    .into_iter()
    .collect();
    let expected_dependents: BTreeSet<_> = [
        TaskId::new("p0", "build"),
        TaskId::new("p0", "test"),
        TaskId::new("p1", "build"),
        TaskId::new("p1", "test"),
        TaskId::new("p2", "build"),
    ]
    .into_iter()
    .collect();
    let expected_deps_only: BTreeSet<_> = [TaskId::new("p2", "build")].into_iter().collect();

    for mode in [
        SelectionMode::LegacyPackageWithTags,
        SelectionMode::FilterUsingTasks,
    ] {
        for label in labels {
            let positive = TagWorld {
                selectors: vec![SelectorSpec::Tag {
                    label: label.to_string(),
                    dir: None,
                    git_range: false,
                    match_dependencies: false,
                    direction: Direction::None,
                    exclude: false,
                }],
                ..base_world.clone()
            };
            assert_eq!(
                run_world_in_mode(&positive, &pkg_graph, root, mode, None),
                expected_positive,
                "label={label:?}, mode={mode:?}"
            );

            let canceled = TagWorld {
                selectors: vec![
                    SelectorSpec::Tag {
                        label: label.to_string(),
                        dir: None,
                        git_range: false,
                        match_dependencies: false,
                        direction: Direction::None,
                        exclude: false,
                    },
                    SelectorSpec::Tag {
                        label: label.to_string(),
                        dir: None,
                        git_range: false,
                        match_dependencies: false,
                        direction: Direction::None,
                        exclude: true,
                    },
                ],
                ..base_world.clone()
            };
            assert!(
                run_world_in_mode(&canceled, &pkg_graph, root, mode, None).is_empty(),
                "exclude label={label:?}, mode={mode:?}"
            );

            let dir_scoped = TagWorld {
                selectors: vec![SelectorSpec::Tag {
                    label: label.to_string(),
                    dir: Some(PkgNode::Workspace(1)),
                    git_range: false,
                    match_dependencies: false,
                    direction: Direction::None,
                    exclude: false,
                }],
                ..base_world.clone()
            };
            assert_eq!(
                run_world_in_mode(&dir_scoped, &pkg_graph, root, mode, None),
                BTreeSet::from([TaskId::new("p1", "build")]),
                "dir scoped label={label:?}, mode={mode:?}"
            );

            let deps_only = TagWorld {
                selectors: vec![SelectorSpec::Tag {
                    label: label.to_string(),
                    dir: None,
                    git_range: false,
                    match_dependencies: false,
                    direction: Direction::Deps { exclude_self: true },
                    exclude: false,
                }],
                ..base_world.clone()
            };
            assert_eq!(
                run_world_in_mode(&deps_only, &pkg_graph, root, mode, None),
                expected_deps_only,
                "deps only label={label:?}, mode={mode:?}"
            );

            let dependents = TagWorld {
                selectors: vec![SelectorSpec::Tag {
                    label: label.to_string(),
                    dir: None,
                    git_range: false,
                    match_dependencies: false,
                    direction: Direction::Dependents {
                        exclude_self: false,
                    },
                    exclude: false,
                }],
                ..base_world.clone()
            };
            assert_eq!(
                run_world_in_mode(&dependents, &pkg_graph, root, mode, None),
                expected_dependents,
                "dependents label={label:?}, mode={mode:?}"
            );
        }

        let literal_escape_miss = TagWorld {
            selectors: vec![SelectorSpec::Tag {
                label: "line\\n\\t\\u0000".to_string(),
                dir: None,
                git_range: false,
                match_dependencies: false,
                direction: Direction::None,
                exclude: false,
            }],
            ..base_world.clone()
        };
        assert!(run_world_in_mode(&literal_escape_miss, &pkg_graph, root, mode, None).is_empty());
    }
}

#[test]
fn composed_task_tags_root_isolation_and_marker_rejection_in_both_modes() {
    let root = test_repo_root();
    let base_world = TagWorld {
        pkg_count: 3,
        pkg_edges: Vec::new(),
        root_tags: BTreeSet::from(["root-only".to_string()]),
        pkg_tags: vec![BTreeSet::new(), BTreeSet::new(), BTreeSet::new()],
        tasks: vec![
            TaskSpec {
                pkg: PkgNode::Root,
                name: "lint",
                tags: Vec::new(),
                scoped_src_inputs: false,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(0),
                name: "build",
                tags: vec![
                    "root".to_string(),
                    "shared".to_string(),
                    "local".to_string(),
                    "repeat".to_string(),
                    "repeat".to_string(),
                ],
                scoped_src_inputs: false,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(1),
                name: "build",
                tags: vec![
                    "root".to_string(),
                    "shared".to_string(),
                    "repeat".to_string(),
                ],
                scoped_src_inputs: false,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(2),
                name: "build",
                tags: vec!["root".to_string(), "repeat".to_string()],
                scoped_src_inputs: false,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(1),
                name: "test",
                tags: vec!["check".to_string()],
                scoped_src_inputs: false,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(2),
                name: "test",
                tags: vec!["check".to_string()],
                scoped_src_inputs: false,
                has_command: true,
            },
        ],
        dep_edges: Vec::new(),
        with_edges: Vec::new(),
        changed_files: Vec::new(),
        custom_global_dep: false,
        managed_setup: false,
        selectors: Vec::new(),
        affected: false,
        always_include: Vec::new(),
    };
    let pkg_graph = block_on(base_world.build_pkg_graph(root));

    let table: &[(&str, &[(&str, &str)])] = &[
        ("root-only", &[("//", "lint")]),
        ("root", &[("p0", "build"), ("p1", "build"), ("p2", "build")]),
        ("shared", &[("p0", "build"), ("p1", "build")]),
        ("local", &[("p0", "build")]),
        (
            "repeat",
            &[("p0", "build"), ("p1", "build"), ("p2", "build")],
        ),
        ("check", &[("p1", "test"), ("p2", "test")]),
        ("$TURBO_EXTENDS$", &[]),
        ("sh*", &[]),
    ];

    for mode in [
        SelectionMode::LegacyPackageWithTags,
        SelectionMode::FilterUsingTasks,
    ] {
        for &(label, expected) in table {
            let world = TagWorld {
                selectors: vec![SelectorSpec::Tag {
                    label: label.to_string(),
                    dir: None,
                    git_range: false,
                    match_dependencies: false,
                    direction: Direction::None,
                    exclude: false,
                }],
                ..base_world.clone()
            };
            let expected_ids: BTreeSet<_> = expected
                .iter()
                .map(|&(pkg, task)| TaskId::new(pkg, task).into_owned())
                .collect();
            assert_eq!(
                run_world_in_mode(&world, &pkg_graph, root, mode, None),
                expected_ids,
                "label={label:?}, mode={mode:?}"
            );
        }
    }
}

#[test]
fn tag_selection_preserves_dependencies_with_siblings_and_strict_entrypoints_in_both_modes() {
    let root = test_repo_root();
    let world = TagWorld {
        pkg_count: 2,
        pkg_edges: vec![(0, 1)],
        root_tags: BTreeSet::new(),
        pkg_tags: vec![BTreeSet::new(), BTreeSet::new()],
        tasks: vec![
            TaskSpec {
                pkg: PkgNode::Workspace(0),
                name: "test",
                tags: vec!["ci".to_string()],
                scoped_src_inputs: false,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(0),
                name: "build",
                tags: vec!["drop".to_string()],
                scoped_src_inputs: false,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(0),
                name: "sidecar",
                tags: vec!["drop".to_string()],
                scoped_src_inputs: false,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(1),
                name: "prepare",
                tags: vec!["drop".to_string()],
                scoped_src_inputs: false,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(1),
                name: "watcher",
                tags: vec!["drop".to_string()],
                scoped_src_inputs: false,
                has_command: true,
            },
        ],
        dep_edges: vec![(0, 1), (2, 3)],
        with_edges: vec![(1, 2), (3, 4)],
        changed_files: Vec::new(),
        custom_global_dep: false,
        managed_setup: false,
        selectors: vec![
            SelectorSpec::Tag {
                label: "ci".to_string(),
                dir: None,
                git_range: false,
                match_dependencies: false,
                direction: Direction::None,
                exclude: false,
            },
            SelectorSpec::Tag {
                label: "drop".to_string(),
                dir: None,
                git_range: false,
                match_dependencies: false,
                direction: Direction::None,
                exclude: true,
            },
        ],
        affected: false,
        always_include: Vec::new(),
    };
    let pkg_graph = block_on(world.build_pkg_graph(root));
    let expected: BTreeSet<_> = [
        TaskId::new("p0", "test"),
        TaskId::new("p0", "build"),
        TaskId::new("p0", "sidecar"),
        TaskId::new("p1", "prepare"),
        TaskId::new("p1", "watcher"),
    ]
    .into_iter()
    .collect();

    let strict_candidates = HashSet::from([TaskId::new("p0", "test")]);
    let strict_orchestration = HashMap::new();

    for mode in [
        SelectionMode::LegacyPackageWithTags,
        SelectionMode::FilterUsingTasks,
    ] {
        assert_eq!(
            run_world_in_mode(&world, &pkg_graph, root, mode, None),
            expected,
            "non-strict mode={mode:?}"
        );
        assert_eq!(
            run_world_in_mode(
                &world,
                &pkg_graph,
                root,
                mode,
                Some(StrictEntrypoints {
                    candidates: &strict_candidates,
                    orchestration: &strict_orchestration,
                }),
            ),
            expected,
            "strict mode={mode:?}"
        );
    }
}

#[test]
fn tag_exclusion_keeps_required_dependencies_and_qualified_always_include_tasks() {
    let root = test_repo_root();
    let base_world = TagWorld {
        pkg_count: 2,
        pkg_edges: vec![(0, 1)],
        root_tags: BTreeSet::new(),
        pkg_tags: vec![BTreeSet::new(), BTreeSet::new()],
        tasks: vec![
            TaskSpec {
                pkg: PkgNode::Workspace(0),
                name: "test",
                tags: Vec::new(),
                scoped_src_inputs: false,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(0),
                name: "build",
                tags: vec!["ci".to_string()],
                scoped_src_inputs: false,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(1),
                name: "build",
                tags: vec!["ci".to_string()],
                scoped_src_inputs: false,
                has_command: true,
            },
        ],
        dep_edges: vec![(0, 1), (1, 2)],
        with_edges: Vec::new(),
        changed_files: Vec::new(),
        custom_global_dep: false,
        managed_setup: false,
        selectors: Vec::new(),
        affected: false,
        always_include: Vec::new(),
    };
    let pkg_graph = block_on(base_world.build_pkg_graph(root));

    let excluded_dep = TagWorld {
        selectors: vec![
            SelectorSpec::Package {
                target: PkgTarget::Exact(0),
                direction: Direction::None,
                exclude: false,
            },
            SelectorSpec::Tag {
                label: "ci".to_string(),
                dir: None,
                git_range: false,
                match_dependencies: false,
                direction: Direction::None,
                exclude: true,
            },
        ],
        ..base_world.clone()
    };
    let qualified_missing = TagWorld {
        selectors: vec![SelectorSpec::Tag {
            label: "missing".to_string(),
            dir: None,
            git_range: false,
            match_dependencies: false,
            direction: Direction::None,
            exclude: false,
        }],
        always_include: vec![1],
        ..base_world
    };

    for mode in [
        SelectionMode::LegacyPackageWithTags,
        SelectionMode::FilterUsingTasks,
    ] {
        assert_eq!(
            run_world_in_mode(&excluded_dep, &pkg_graph, root, mode, None),
            BTreeSet::from([
                TaskId::new("p0", "test"),
                TaskId::new("p0", "build"),
                TaskId::new("p1", "build"),
            ]),
            "excluded required dependencies, mode={mode:?}"
        );
        assert_eq!(
            run_world_in_mode(&qualified_missing, &pkg_graph, root, mode, None),
            BTreeSet::from([TaskId::new("p0", "build"), TaskId::new("p1", "build")]),
            "qualified task survives missing tag, mode={mode:?}"
        );
    }
}

#[test]
fn modes_preserve_package_vs_task_affected_and_legacy_package_selector_semantics() {
    let root = test_repo_root();
    let base_world = TagWorld {
        pkg_count: 3,
        pkg_edges: vec![(0, 2)],
        root_tags: BTreeSet::new(),
        pkg_tags: vec![
            BTreeSet::from(["ci".to_string()]),
            BTreeSet::new(),
            BTreeSet::new(),
        ],
        tasks: vec![
            TaskSpec {
                pkg: PkgNode::Workspace(0),
                name: "build",
                tags: Vec::new(),
                scoped_src_inputs: true,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(0),
                name: "test",
                tags: Vec::new(),
                scoped_src_inputs: false,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(1),
                name: "build",
                tags: vec!["ci".to_string()],
                scoped_src_inputs: true,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(2),
                name: "build",
                tags: Vec::new(),
                scoped_src_inputs: true,
                has_command: true,
            },
        ],
        dep_edges: vec![(0, 3), (1, 0)],
        with_edges: Vec::new(),
        changed_files: vec![ChangedFile::NonInput(0)],
        custom_global_dep: false,
        managed_setup: false,
        selectors: vec![SelectorSpec::Tag {
            label: "ci".to_string(),
            dir: None,
            git_range: false,
            match_dependencies: false,
            direction: Direction::None,
            exclude: false,
        }],
        affected: true,
        always_include: Vec::new(),
    };
    let pkg_graph = block_on(base_world.build_pkg_graph(root));

    assert_eq!(
        run_world_in_mode(
            &base_world,
            &pkg_graph,
            root,
            SelectionMode::LegacyPackageWithTags,
            None,
        ),
        BTreeSet::from([
            TaskId::new("p0", "build"),
            TaskId::new("p0", "test"),
            TaskId::new("p2", "build"),
        ]),
        "Mode 1 keeps package-level affected semantics when README.md changes outside inputs"
    );
    assert_eq!(
        run_world_in_mode(
            &base_world,
            &pkg_graph,
            root,
            SelectionMode::FilterUsingTasks,
            None,
        ),
        BTreeSet::from([
            TaskId::new("p0", "build"),
            TaskId::new("p0", "test"),
            TaskId::new("p2", "build"),
        ]),
        "p0#test uses default inputs and pulls p0#build and p2#build as required dependencies"
    );

    let scoped_only = TagWorld {
        tasks: vec![
            TaskSpec {
                pkg: PkgNode::Workspace(0),
                name: "build",
                tags: Vec::new(),
                scoped_src_inputs: true,
                has_command: true,
            },
            TaskSpec {
                pkg: PkgNode::Workspace(2),
                name: "build",
                tags: Vec::new(),
                scoped_src_inputs: true,
                has_command: true,
            },
        ],
        dep_edges: vec![(0, 1)],
        ..base_world.clone()
    };
    assert_eq!(
        run_world_in_mode(
            &scoped_only,
            &pkg_graph,
            root,
            SelectionMode::LegacyPackageWithTags,
            None,
        ),
        BTreeSet::from([TaskId::new("p0", "build"), TaskId::new("p2", "build")]),
        "Mode 1 selects package-affected scoped task on non-input file edit"
    );
    assert!(
        run_world_in_mode(
            &scoped_only,
            &pkg_graph,
            root,
            SelectionMode::FilterUsingTasks,
            None,
        )
        .is_empty(),
        "Mode 2 skips scoped task when only README.md changes outside src/**"
    );

    let legacy_pkg_filters = [
        SelectorSpec::Package {
            target: PkgTarget::Exact(2),
            direction: Direction::Dependents {
                exclude_self: false,
            },
            exclude: false,
        },
        SelectorSpec::Package {
            target: PkgTarget::Exact(2),
            direction: Direction::Deps {
                exclude_self: false,
            },
            exclude: false,
        },
        SelectorSpec::Package {
            target: PkgTarget::PrefixGlob,
            direction: Direction::None,
            exclude: false,
        },
        SelectorSpec::Package {
            target: PkgTarget::Exact(1),
            direction: Direction::None,
            exclude: true,
        },
    ];
    for pkg_selector in legacy_pkg_filters {
        let with_noop_tag = TagWorld {
            selectors: vec![
                pkg_selector.clone(),
                SelectorSpec::Tag {
                    label: "missing".to_string(),
                    dir: None,
                    git_range: false,
                    match_dependencies: false,
                    direction: Direction::None,
                    exclude: true,
                },
            ],
            affected: false,
            ..base_world.clone()
        };
        assert_eq!(
            run_world_in_mode(
                &with_noop_tag,
                &pkg_graph,
                root,
                SelectionMode::LegacyPackageWithTags,
                None,
            ),
            with_noop_tag.expected_selected_tasks(SelectionMode::LegacyPackageWithTags),
            "legacy package filter {pkg_selector:?} + !tag:missing"
        );
    }
}
