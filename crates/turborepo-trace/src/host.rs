//! The implementation of [`RepoModel`] over Turborepo's loaders.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf, RelativeUnixPath,
};
use turborepo_microfrontends_config::{CONFIG_NAMES, MICROFRONTENDS_PACKAGE, load_config};
use turborepo_repository::package_graph::{PackageGraph, PackageGraphNodeKind, PackageName};
use turborepo_trace_core::repo::{
    MicrofrontendsApplication, MicrofrontendsConfig, MicrofrontendsGroup, Model, PackageQuery,
    RepoModel, TurboConfig, TurboFutureFlags, TurboGlobals, TurboRoot, TurboRootEntry, TurboTask,
};
use turborepo_turbo_json::{
    ChainLoader, ConfigResolver, FutureFlags, HasConfigBeyondExtends, LoaderError,
    RawTaskDefinition, TaskConfig, TurboJson, TurboJsonLoader, TurboJsonReader, Validator,
};

/// One package scope snapshot from Turbo's package graph.
#[derive(Clone, Debug)]
struct Scope {
    identity: PackageName,
    bare: String,
    qualified: Option<String>,
    rel: String,
    has_mfe_dep: bool,
}

/// The disk-backed host model.
#[derive(Debug, Default)]
pub struct DiskModel {
    scopes: BTreeMap<String, Vec<Scope>>,
    loaders: Mutex<HashMap<(PathBuf, Option<String>), Result<Arc<LoaderState>, String>>>,
    packages: Mutex<HashMap<PackageKey, TurboConfig>>,
    roots: Mutex<HashMap<PathBuf, TurboRoot>>,
    microfrontends: Mutex<HashMap<(PathBuf, PathBuf), MicrofrontendsConfig>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PackageKey {
    root: PathBuf,
    rel: String,
    name: Option<String>,
    native_name: Option<String>,
}

struct LoaderState {
    loader: TurboJsonLoader,
    covered: BTreeSet<String>,
}

impl std::fmt::Debug for LoaderState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoaderState").finish()
    }
}

fn scope_toolchain(s: &Scope) -> Option<&str> {
    s.qualified
        .as_deref()
        .and_then(|q| q.split_once(':'))
        .map(|(toolchain, _)| toolchain)
}

impl DiskModel {
    /// Snapshots the package scopes of `graph` for the loader.
    pub fn from_graph(graph: &PackageGraph) -> DiskModel {
        let mut model = DiskModel::default();
        for (name, dir) in graph.package_scope_directories() {
            let rel = dir.as_str().replace('\\', "/");
            let rel = if rel.is_empty() { ".".to_owned() } else { rel };
            let is_root = name == PackageName::Root || rel == ".";
            if !is_root {
                let kind = graph.package_view(&name).map(|v| v.kind());
                if !matches!(
                    kind,
                    Some(PackageGraphNodeKind::Package | PackageGraphNodeKind::RootJavaScript)
                ) {
                    continue;
                }
            }
            let (bare, qualified) = if name == PackageName::Root || rel == "." {
                ("//".to_owned(), None)
            } else {
                match graph.package_selectors(&name) {
                    Some((bare, qualified)) => (bare.to_owned(), Some(qualified)),
                    None => (name.as_str().to_owned(), None),
                }
            };
            let has_mfe_dep = graph.has_dependency_declaration(&name, MICROFRONTENDS_PACKAGE);
            model.scopes.entry(rel.clone()).or_default().push(Scope {
                identity: name,
                bare,
                qualified,
                rel,
                has_mfe_dep,
            });
        }
        model
    }

    /// A [`Model`] backed by this host.
    pub fn model(self) -> Model {
        Model(Arc::new(self))
    }

    fn query_scopes(&self, root: &Path, query: &PackageQuery<'_>) -> Vec<Scope> {
        let mut scopes = self.scopes.get(query.rel).cloned().unwrap_or_default();
        let is_root = query.rel == "." || query.rel.is_empty();
        if is_root {
            if !scopes.iter().any(|s| s.bare == "//") {
                scopes.insert(
                    0,
                    Scope {
                        identity: PackageName::Root,
                        bare: "//".to_owned(),
                        qualified: None,
                        rel: ".".to_owned(),
                        has_mfe_dep: false,
                    },
                );
            }
        } else if scopes.is_empty() {
            let name = query
                .name
                .or(query.native_name)
                .unwrap_or(query.rel)
                .to_owned();
            scopes.push(Scope {
                identity: PackageName::from(name.as_str()),
                bare: name,
                qualified: None,
                rel: query.rel.to_owned(),
                has_mfe_dep: false,
            });
        }
        if let Some(native) = query.native_name
            && !scopes.iter().any(|s| s.bare == native)
        {
            scopes.push(Scope {
                identity: PackageName::from(native),
                bare: native.to_owned(),
                qualified: None,
                rel: query.rel.to_owned(),
                has_mfe_dep: false,
            });
        }

        // The MFE dependency flag comes from the graph scope(s) at this
        // directory, not from the fallback selectors.
        let has_mfe_dep = self.scopes.get(query.rel).map_or_else(
            || self.has_mfe_dep_on_disk(root, query.dir),
            |existing| existing.iter().any(|s| s.has_mfe_dep),
        );
        for s in &mut scopes {
            s.has_mfe_dep = has_mfe_dep;
        }
        let mut seen = BTreeSet::new();
        scopes.retain(|s| seen.insert((s.bare.clone(), s.qualified.clone())));
        scopes
    }

    fn loader_for(&self, root: &Path, extra: Option<&Scope>) -> Result<Arc<LoaderState>, String> {
        let preferred = extra.and_then(scope_toolchain).map(str::to_owned);
        let key = (root.to_path_buf(), preferred);
        let mut loaders = self.loaders.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(Ok(state)) = loaders.get(&key)
            && extra.is_none_or(|s| state.covered.contains(&s.rel))
        {
            return Ok(Arc::clone(state));
        }
        let state = self.build_loader(root, extra).map(Arc::new);
        if state.is_ok() {
            loaders.insert(key, state.clone());
        }
        state
    }

    fn build_loader(&self, root: &Path, extra: Option<&Scope>) -> Result<LoaderState, String> {
        let abs_root = AbsoluteSystemPathBuf::try_from(root)
            .map_err(|e| format!("repository root {}: {e}", root.display()))?;
        let root_turbo = root_turbo_json(root);
        let abs_root_turbo = AbsoluteSystemPathBuf::try_from(root_turbo.as_path())
            .map_err(|e| format!("root turbo.json {}: {e}", root_turbo.display()))?;

        let preferred = extra.and_then(scope_toolchain).unwrap_or("javascript");
        let mut dirs: BTreeMap<PackageName, AnchoredSystemPathBuf> = BTreeMap::new();
        let mut covered = BTreeSet::new();
        let add_scope = |s: &Scope, dirs: &mut BTreeMap<PackageName, AnchoredSystemPathBuf>| {
            let raw = if s.rel == "." { "" } else { s.rel.as_str() };
            let Ok(anchored) = AnchoredSystemPathBuf::from_raw(raw) else {
                return;
            };
            dirs.entry(s.identity.clone())
                .or_insert_with(|| anchored.clone());
            if s.bare != "//" {
                let bare = PackageName::from(s.bare.as_str());
                if bare != s.identity
                    && (scope_toolchain(s) == Some(preferred) || !dirs.contains_key(&bare))
                {
                    // Bare extends selectors resolve in the declaring toolchain;
                    // another toolchain's same-named package must not shadow it.
                    dirs.insert(bare, anchored.clone());
                }
            }
            if let Some(q) = &s.qualified {
                let qualified = PackageName::from(q.as_str());
                if qualified != s.identity && Some(q.as_str()) != Some(s.bare.as_str()) {
                    dirs.entry(qualified).or_insert(anchored);
                }
            }
        };
        for scopes in self.scopes.values() {
            for s in scopes {
                covered.insert(s.rel.clone());
                add_scope(s, &mut dirs);
            }
        }
        if self.scopes.is_empty() {
            for (name, rel) in disk_package_dirs(root) {
                let identity = PackageName::from(name.as_str());
                let raw = if rel == "." { "" } else { rel.as_str() };
                if let Ok(anchored) = AnchoredSystemPathBuf::from_raw(raw) {
                    dirs.entry(identity).or_insert(anchored);
                }
                covered.insert(rel);
            }
        }
        if let Some(s) = extra {
            covered.insert(s.rel.clone());
            add_scope(s, &mut dirs);
        }
        let reader = TurboJsonReader::new(abs_root);
        let loader = TurboJsonLoader::workspace(
            reader,
            abs_root_turbo,
            dirs.iter().map(|(name, dir)| (name.clone(), dir.as_ref())),
        );
        Ok(LoaderState { loader, covered })
    }

    fn root_turbo_path(&self, root: &Path) -> PathBuf {
        root_turbo_json(root)
    }

    fn has_mfe_dep_on_disk(&self, root: &Path, dir: &Path) -> bool {
        let mut at = Some(dir);
        while let Some(d) = at {
            if let Ok(text) = std::fs::read_to_string(d.join("package.json"))
                && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
            {
                for field in [
                    "dependencies",
                    "devDependencies",
                    "peerDependencies",
                    "optionalDependencies",
                ] {
                    if v.get(field)
                        .and_then(|m| m.get(MICROFRONTENDS_PACKAGE))
                        .is_some()
                    {
                        return true;
                    }
                }
                return false;
            }
            if d == root {
                break;
            }
            at = d.parent();
        }
        false
    }

    fn root_and_files<'a>(
        &self,
        root: &Path,
        state: &'a LoaderState,
    ) -> (Option<&'a TurboJson>, Vec<PathBuf>, Option<String>) {
        match state.loader.load(&PackageName::Root) {
            Ok(tj) => {
                let files = tj
                    .path()
                    .map(|p| absolute_config_path(root, p))
                    .into_iter()
                    .collect();
                (Some(tj), files, None)
            }
            Err(e) if e.is_no_turbo_json() => (None, Vec::new(), None),
            Err(e) => (None, root_config_candidates(root), Some(e.to_string())),
        }
    }
}

fn disk_package_dirs(root: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if !matches!(
                    e.file_name().to_str(),
                    Some(".git" | "node_modules" | "target" | ".turbo" | ".turbotrace")
                ) {
                    stack.push(p);
                }
                continue;
            }
            if e.file_name() == "package.json"
                && let Ok(text) = std::fs::read_to_string(&p)
                && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
                && let Some(name) = v.get("name").and_then(|n| n.as_str())
            {
                let rel = dir
                    .strip_prefix(root)
                    .ok()
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                let rel = if rel.is_empty() { ".".to_owned() } else { rel };
                out.push((name.to_owned(), rel));
            }
        }
    }
    out
}

fn root_turbo_json(root: &Path) -> PathBuf {
    let json = root.join("turbo.json");
    let jsonc = root.join("turbo.jsonc");
    if json.exists() {
        json
    } else if jsonc.exists() {
        jsonc
    } else {
        json
    }
}

fn root_config_candidates(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for name in ["turbo.json", "turbo.jsonc"] {
        let p = root.join(name);
        if p.is_file() {
            out.push(p);
        }
    }
    if out.is_empty() {
        out.push(root.join("turbo.json"));
    }
    out
}

fn package_config_candidates(root: &Path, rel: &str) -> Vec<PathBuf> {
    let dir = if rel == "." || rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let mut out = Vec::new();
    for name in ["turbo.json", "turbo.jsonc"] {
        let p = dir.join(name);
        if p.is_file() {
            out.push(p);
        }
    }
    out
}

fn absolute_config_path(root: &Path, path: &str) -> PathBuf {
    let p = Path::new(path);
    let p = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    turborepo_trace_core::fsx::normalize(&p)
}

fn globals(tj: &TurboJson) -> TurboGlobals {
    TurboGlobals {
        dependencies: tj.global_deps.clone(),
        env: tj.global_env.clone(),
        pass_through_env: tj.global_pass_through_env.clone().unwrap_or_default(),
    }
}

fn future_flags(flags: FutureFlags) -> TurboFutureFlags {
    TurboFutureFlags {
        cargo: flags.experimental_cargo_workspaces,
        python: flags.experimental_python_workspaces,
        go: flags.experimental_go_workspaces,
    }
}

fn path_to_root(rel: &str) -> String {
    let rel = rel.trim_matches('/');
    if rel.is_empty() || rel == "." {
        ".".to_owned()
    } else {
        vec![".."; rel.split('/').count()].join("/")
    }
}

struct LoaderChain<'a>(&'a TurboJsonLoader);

impl<'a> ChainLoader<'a> for LoaderChain<'a> {
    type Error = LoaderError;

    fn load(&self, package: &PackageName) -> Result<Option<&'a TurboJson>, Self::Error> {
        match self.0.load(package) {
            Ok(tj) => Ok(Some(tj)),
            Err(e) if e.is_no_turbo_json() => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// The keys of `task` in `config` that apply to a package with the given bare
/// and qualified selectors, in the order Turborepo's task-definition resolver
/// reads them.
fn matching_task_defs<'a>(
    config: &'a TurboJson,
    bare: &str,
    qualified: Option<&str>,
    task: &str,
) -> Vec<&'a RawTaskDefinition> {
    let find = |package: Option<&str>| {
        config.tasks.0.iter().find_map(|(key, value)| {
            (key.task() == task && key.package() == package).then_some(&value.value)
        })
    };
    let bare_value = find(Some(bare));
    let qualified_value = qualified.and_then(|q| find(Some(q)));
    let scoped = bare_value.is_some() || qualified_value.is_some();
    let mut out = Vec::new();
    if scoped {
        if let Some(v) = bare_value {
            out.push(v);
        }
        if let Some(v) = qualified_value {
            out.push(v);
        }
    } else if let Some(base) = find(None) {
        out.push(base);
    }
    out
}

fn task_key_applies(
    package: Option<&str>,
    bare: &str,
    qualified: Option<&str>,
    is_root: bool,
) -> bool {
    match package {
        None => true,
        Some(p) => p == bare || qualified == Some(p) || (is_root && p == "//"),
    }
}

fn raw_dependencies(
    raw: &RawTaskDefinition,
    flags: &FutureFlags,
) -> Result<(Vec<String>, Vec<String>), String> {
    let config = TaskConfig::from_raw(raw.clone(), flags).map_err(|e| e.to_string())?;
    let mut topological = Vec::new();
    let mut task = Vec::new();
    if let Some(deps) = config.depends_on {
        for dep in deps.value {
            let (name, topo) = dep.value.into_parts();
            if topo {
                topological.push(name.to_string());
            } else {
                task.push(name.to_string());
            }
        }
    }
    Ok((topological, task))
}

impl RepoModel for DiskModel {
    fn turbo_package(&self, root: &Path, query: &PackageQuery<'_>) -> TurboConfig {
        let key = PackageKey {
            root: root.to_path_buf(),
            rel: query.rel.to_owned(),
            name: query.name.map(str::to_owned),
            native_name: query.native_name.map(str::to_owned),
        };
        if let Some(hit) = self
            .packages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return hit.clone();
        }
        let config = self.resolve_package(root, query);
        self.packages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, config.clone());
        config
    }

    fn turbo_root(&self, root: &Path) -> TurboRoot {
        if let Some(hit) = self
            .roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(root)
        {
            return hit.clone();
        }
        let result = self.resolve_root(root);
        self.roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(root.to_path_buf(), result.clone());
        result
    }

    fn microfrontends(
        &self,
        root: &Path,
        app_root: &Path,
        _package_name: Option<&str>,
    ) -> MicrofrontendsConfig {
        let key = (root.to_path_buf(), app_root.to_path_buf());
        if let Some(hit) = self
            .microfrontends
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return hit.clone();
        }
        let result = self.resolve_microfrontends(root, app_root);
        self.microfrontends
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, result.clone());
        result
    }
}

impl DiskModel {
    fn resolve_root(&self, root: &Path) -> TurboRoot {
        let extra = None;
        let state = match self.loader_for(root, extra) {
            Ok(s) => s,
            Err(e) => {
                return TurboRoot {
                    files: root_config_candidates(root),
                    error: Some(e),
                    ..Default::default()
                };
            }
        };
        let (tj, files, error) = self.root_and_files(root, &state);
        let Some(tj) = tj else {
            return TurboRoot {
                files: if self.root_turbo_path(root).is_file() {
                    files
                } else {
                    Vec::new()
                },
                error,
                ..Default::default()
            };
        };
        let flags = future_flags(tj.future_flags);
        let mut entries = Vec::new();
        let mut entry_error = None;
        for (key, raw) in &tj.tasks.0 {
            match raw_dependencies(&raw.value, &tj.future_flags) {
                Ok((topological_dependencies, task_dependencies)) => {
                    entries.push(TurboRootEntry {
                        name: key.to_string(),
                        topological_dependencies,
                        task_dependencies,
                    });
                }
                Err(e) => {
                    entry_error = Some(e);
                    break;
                }
            }
        }
        TurboRoot {
            globals: globals(tj),
            future_flags: flags,
            entries,
            files,
            error: entry_error,
        }
    }

    fn resolve_package(&self, root: &Path, query: &PackageQuery<'_>) -> TurboConfig {
        let scopes = self.query_scopes(root, query);
        let Some(primary) = scopes.first().cloned() else {
            return TurboConfig::default();
        };
        let state = match self.loader_for(root, Some(&primary)) {
            Ok(s) => s,
            Err(e) => {
                return TurboConfig {
                    files: Vec::new(),
                    error: Some(e),
                    ..Default::default()
                };
            }
        };
        let (root_tj, root_files, root_error) = self.root_and_files(root, &state);
        let root_globals = root_tj.map(globals).unwrap_or_default();
        if let Some(e) = root_error {
            return TurboConfig {
                globals: root_globals,
                files: root_files,
                error: Some(e),
                ..Default::default()
            };
        }
        if root_tj.is_none() {
            return TurboConfig::default();
        }

        let is_root = query.rel == "." || query.rel.is_empty();
        let package = if is_root {
            PackageName::Root
        } else {
            primary.identity.clone()
        };
        let resolver = ConfigResolver::new(LoaderChain(&state.loader), Validator::new());
        let chain = match resolver.chain(&package) {
            Ok(chain) => chain,
            Err(e) => {
                let mut files = root_files;
                // Chain resolution may have read or probed extended configs in
                // other packages before failing; keep every covered package's
                // config probes as observations so creating or repairing one
                // invalidates the cached error.
                let mut probe = |rel: &str| {
                    let dir = if rel == "." || rel.is_empty() {
                        root.to_path_buf()
                    } else {
                        root.join(rel)
                    };
                    for name in ["turbo.json", "turbo.jsonc"] {
                        files.push(dir.join(name));
                    }
                };
                for rel in &state.covered {
                    probe(rel);
                }
                probe(query.rel);
                files.sort();
                files.dedup();
                return TurboConfig {
                    globals: root_globals,
                    files,
                    error: Some(e.to_string()),
                    ..Default::default()
                };
            }
        };

        let mut files = root_files;
        for config in &chain {
            if let Some(path) = config.path() {
                files.push(absolute_config_path(root, path));
            }
        }
        if files.is_empty() {
            files.extend(package_config_candidates(root, query.rel));
        }
        files.sort();
        files.dedup();

        let mut names: BTreeSet<String> = BTreeSet::new();
        for config in &chain {
            for key in config.tasks.0.keys() {
                let applies = scopes.iter().any(|s| {
                    task_key_applies(key.package(), &s.bare, s.qualified.as_deref(), is_root)
                });
                if applies {
                    names.insert(key.task().to_owned());
                }
            }
        }

        let path_to_root = path_to_root(query.rel);
        let Ok(root_path) = RelativeUnixPath::new(&path_to_root) else {
            return TurboConfig {
                globals: root_globals,
                files,
                error: Some(format!("invalid path to root `{path_to_root}`")),
                ..Default::default()
            };
        };
        let mut tasks = BTreeMap::new();
        for name in names {
            let mut defs: Vec<TaskConfig> = Vec::new();
            for scope in &scopes {
                let mut scope_defs: Vec<TaskConfig> = Vec::new();
                let mut stop = false;
                for config in chain.iter().rev() {
                    let matches =
                        matching_task_defs(config, &scope.bare, scope.qualified.as_deref(), &name);
                    for raw in matches.into_iter().rev() {
                        let definition =
                            match TaskConfig::from_raw(raw.clone(), &config.future_flags) {
                                Ok(d) => d,
                                Err(e) => {
                                    return TurboConfig {
                                        globals: root_globals,
                                        files,
                                        error: Some(e.to_string()),
                                        ..Default::default()
                                    };
                                }
                            };
                        let reset = raw
                            .extends
                            .as_ref()
                            .is_some_and(|extends| !*extends.as_inner());
                        if !reset || definition.has_config_beyond_extends() {
                            scope_defs.push(definition);
                        }
                        if reset {
                            stop = true;
                            break;
                        }
                    }
                    if stop {
                        break;
                    }
                }
                scope_defs.reverse();
                defs.extend(scope_defs);
            }
            if defs.is_empty() {
                continue;
            }
            let merged: TaskConfig = defs.into_iter().collect();
            let resolved = match merged.resolve(root_path) {
                Ok(definition) => definition,
                Err(e) => {
                    return TurboConfig {
                        globals: root_globals,
                        files,
                        error: Some(e.to_string()),
                        ..Default::default()
                    };
                }
            };
            tasks.insert(
                name,
                TurboTask {
                    topological_dependencies: resolved
                        .topological_dependencies
                        .iter()
                        .map(|d| d.as_inner().to_string())
                        .collect(),
                    task_dependencies: resolved
                        .task_dependencies
                        .iter()
                        .map(|d| d.as_inner().to_string())
                        .collect(),
                    inputs: resolved.inputs.globs.clone(),
                    default_inputs: resolved.inputs.default,
                    jit_inputs: resolved.inputs.jit_globs.clone(),
                    default_jit_inputs: resolved.inputs.jit_default,
                    outputs: resolved.outputs.inclusions.clone(),
                    output_exclusions: resolved.outputs.exclusions.clone(),
                    env: resolved.env.clone(),
                    pass_through_env: resolved.pass_through_env.clone().unwrap_or_default(),
                    persistent: resolved.persistent,
                },
            );
        }
        TurboConfig {
            tasks,
            globals: root_globals,
            files,
            error: None,
        }
    }

    fn resolve_microfrontends(&self, root: &Path, app_root: &Path) -> MicrofrontendsConfig {
        let abs_root = match AbsoluteSystemPath::from_std_path(root) {
            Ok(p) => p,
            Err(e) => {
                return MicrofrontendsConfig {
                    errors: vec![format!("repository root {}: {e}", root.display())],
                    ..Default::default()
                };
            }
        };
        let abs_app = match AbsoluteSystemPath::from_std_path(app_root) {
            Ok(p) => p,
            Err(e) => {
                return MicrofrontendsConfig {
                    errors: vec![format!("app root {}: {e}", app_root.display())],
                    ..Default::default()
                };
            }
        };
        let anchored = match abs_root.anchor(abs_app) {
            Ok(a) => a,
            Err(e) => {
                return MicrofrontendsConfig {
                    errors: vec![format!("app root {}: {e}", app_root.display())],
                    ..Default::default()
                };
            }
        };
        let has_dep = if self.scopes.is_empty() {
            self.has_mfe_dep_on_disk(root, app_root)
        } else {
            self.scopes.values().flatten().any(|s| s.has_mfe_dep)
        };
        match load_config(abs_root, &anchored, has_dep) {
            Ok(Some(config)) => {
                let file = config
                    .path()
                    .map(|p| absolute_config_path(root, p.as_str()));
                let applications = config
                    .applications()
                    .map(|app| {
                        let routing = config.routing(app.application_name).map(|groups| {
                            groups
                                .iter()
                                .map(|group| MicrofrontendsGroup {
                                    flag: group.flag.clone(),
                                    paths: group.paths.clone(),
                                })
                                .collect::<Vec<_>>()
                        });
                        MicrofrontendsApplication {
                            name: app.application_name.to_owned(),
                            package_name: app.package.to_owned(),
                            routing,
                        }
                    })
                    .collect();
                MicrofrontendsConfig {
                    file,
                    applications,
                    errors: Vec::new(),
                }
            }
            Ok(None) => MicrofrontendsConfig::default(),
            Err(e) => MicrofrontendsConfig {
                file: CONFIG_NAMES
                    .iter()
                    .map(|name| app_root.join(name))
                    .find(|p| p.is_file()),
                applications: Vec::new(),
                errors: vec![e.to_string()],
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root_with(files: &[(&str, &str)]) -> std::path::PathBuf {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        for (rel, contents) in files {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, contents).unwrap();
        }
        // Keep the directory alive for the caller by leaking it: these tests
        // only need a unique path for the host to read.
        std::mem::forget(dir);
        root
    }

    #[test]
    fn turbo_config_uses_the_loader_error_path() {
        let root = root_with(&[
            (
                "package.json",
                r#"{"name":"root","scripts":{"build":"node x.js"}}"#,
            ),
            ("turbo.json", "\"{"),
        ]);
        let mut ws =
            turborepo_trace_tasks::sources::Workspace::from_roots(&root, Vec::<String>::new());
        ws.model = Model::new(DiskModel::default());
        let set = turborepo_trace_tasks::discover(&ws, &turborepo_trace_tasks::Options::default());
        let task = set
            .get(&"task:.#build".parse().unwrap())
            .expect("the script task exists");
        assert!(
            task.spec
                .uncertainties
                .iter()
                .any(|u| u.kind == turborepo_trace_core::UncertaintyKind::ParseIncomplete),
            "{:?}",
            task.spec.uncertainties
        );
    }

    #[test]
    fn microfrontends_follow_the_shared_strictness() {
        let strict = root_with(&[
            ("package.json", r#"{"name":"app"}"#),
            (
                "microfrontends.json",
                r#"{"applications":{"app":{},"docs":{"routing":[{"paths":["/docs"],"flag":"new-help"}]}}}"#,
            ),
        ]);
        let config = DiskModel::default().microfrontends(&strict, &strict, Some("app"));
        assert!(config.file.is_some());
        assert!(
            !config.errors.is_empty(),
            "a provider-only field without the dependency is rejected: {config:?}"
        );
        assert!(config.applications.is_empty());

        let lenient = root_with(&[
            (
                "package.json",
                r#"{"name":"app","dependencies":{"@vercel/microfrontends":"1.0.0"}}"#,
            ),
            (
                "microfrontends.json",
                r#"{"applications":{"app":{},"docs":{"routing":[{"paths":["/docs"],"flag":"new-help"}]}}}"#,
            ),
        ]);
        let config = DiskModel::default().microfrontends(&lenient, &lenient, Some("app"));
        assert!(config.errors.is_empty(), "{config:?}");
        let docs = config
            .applications
            .iter()
            .find(|a| a.name == "docs")
            .expect("docs application");
        assert_eq!(
            docs.routing.as_ref().unwrap()[0].flag.as_deref(),
            Some("new-help")
        );
    }
}
