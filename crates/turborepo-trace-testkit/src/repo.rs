//! A test host model that reads `turbo.json` and `microfrontends.json` from a
//! fixture directory without depending on Turborepo's loaders. Package
//! boundaries come from the same built-in ecosystem declarations as the
//! production host.
//!
//! The adapter parity test checks it against the production host over the
//! repository fixtures.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use serde_json::Value;
use turborepo_trace_core::repo::{
    EcosystemPackage, MicrofrontendsApplication, MicrofrontendsConfig, MicrofrontendsGroup, Model,
    PackageQuery, RepoModel, TurboConfig, TurboFutureFlags, TurboGlobals, TurboRoot,
    TurboRootEntry, TurboTask,
};

/// A [`Model`] that reads the fixture's configuration from disk.
pub fn repo_model(_root: &Path) -> Model {
    Model(Arc::new(TestRepoModel::default()))
}

#[derive(Debug, Default)]
struct TestRepoModel {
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

#[derive(Clone, Debug)]
struct ConfigFile {
    path: PathBuf,
    value: Value,
}

fn read_config(path: &Path) -> Result<Option<ConfigFile>, String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(None);
    };
    let Some(value) = turborepo_trace_core::jsonc::parse(&text) else {
        return Err(format!("{}: parse error", path.display()));
    };
    Ok(Some(ConfigFile {
        path: path.to_path_buf(),
        value,
    }))
}

fn config_in(dir: &Path) -> Result<Option<ConfigFile>, String> {
    for name in ["turbo.json", "turbo.jsonc"] {
        let path = dir.join(name);
        if path.is_file() {
            return read_config(&path);
        }
    }
    Ok(None)
}

fn string_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    }
}

fn globals(root: Option<&ConfigFile>) -> TurboGlobals {
    let Some(root) = root else {
        return TurboGlobals::default();
    };
    TurboGlobals {
        dependencies: string_list(root.value.get("globalDependencies")),
        env: string_list(root.value.get("globalEnv")),
        pass_through_env: string_list(root.value.get("globalPassThroughEnv")),
    }
}

fn future_flags(root: Option<&ConfigFile>) -> TurboFutureFlags {
    let f = root.and_then(|r| r.value.get("futureFlags"));
    let on = |k: &str| f.and_then(|f| f.get(k)) == Some(&Value::Bool(true));
    TurboFutureFlags {
        cargo: on("experimentalCargoWorkspaces"),
        python: on("experimentalPythonWorkspaces"),
        go: on("experimentalGoWorkspaces"),
    }
}

fn tasks_of(v: &Value) -> Option<&serde_json::Map<String, Value>> {
    v.get("tasks")
        .or_else(|| v.get("pipeline"))
        .and_then(|t| t.as_object())
}

fn key_name(key: &str) -> &str {
    key.rsplit_once('#').map_or(key, |(_, n)| n)
}

fn key_package(key: &str) -> Option<&str> {
    key.split_once('#').map(|(p, _)| p)
}

fn path_to_root(rel: &str) -> String {
    let rel = rel.trim_matches('/');
    if rel.is_empty() || rel == "." {
        ".".to_owned()
    } else {
        vec![".."; rel.split('/').count()].join("/")
    }
}

fn resolve_glob(glob: &str, path_to_root: &str) -> String {
    let (neg, raw) = match glob.strip_prefix('!') {
        Some(r) => ("!", r),
        None => ("", glob),
    };
    let raw = match raw.strip_prefix("$TURBO_ROOT$/") {
        Some(rest) => format!("{path_to_root}/{rest}"),
        None => raw.to_owned(),
    };
    format!("{neg}{raw}")
}

fn merge_list(inherited: Option<&Vec<String>>, new: &[String]) -> Vec<String> {
    let extends = new.iter().position(|s| s == "$TURBO_EXTENDS$");
    match extends {
        Some(i) => {
            let mut out = inherited.cloned().unwrap_or_default();
            let rest: Vec<String> = new
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, s)| s.clone())
                .collect();
            out.extend(rest);
            out
        }
        None => new.to_vec(),
    }
}

fn merge_task(merged: &mut BTreeMap<String, Value>, raw: &serde_json::Map<String, Value>) {
    for (field, value) in raw {
        if field == "extends" {
            continue;
        }
        match field.as_str() {
            "dependsOn" | "inputs" | "outputs" | "env" | "passThroughEnv" => {
                let new = string_list(Some(value));
                let inherited = merged.get(field).and_then(|v| {
                    matches!(v, Value::Array(_) | Value::String(_)).then(|| string_list(Some(v)))
                });
                merged.insert(
                    field.clone(),
                    Value::Array(
                        merge_list(inherited.as_ref(), &new)
                            .into_iter()
                            .map(Value::String)
                            .collect(),
                    ),
                );
            }
            _ => {
                merged.insert(field.clone(), value.clone());
            }
        }
    }
}

fn raw_task_applies(key: &str, bare: &str, is_root: bool) -> bool {
    match key_package(key) {
        None => true,
        Some(p) => p == bare || (is_root && p == "//"),
    }
}

fn build_task(merged: &BTreeMap<String, Value>, rel: &str) -> Result<TurboTask, String> {
    let to_root = path_to_root(rel);
    let mut task = TurboTask::default();
    for d in string_list(merged.get("dependsOn")) {
        if let Some(x) = d.strip_prefix('^') {
            task.topological_dependencies.push(x.to_owned());
        } else {
            task.task_dependencies.push(d);
        }
    }
    if merged.contains_key("inputs") {
        for raw in string_list(merged.get("inputs")) {
            if raw == "$TURBO_DEFAULT$" {
                task.default_inputs = true;
            } else {
                task.inputs.push(resolve_glob(&raw, &to_root));
            }
        }
    }
    for raw in string_list(merged.get("outputs")) {
        let resolved = resolve_glob(&raw, &to_root);
        if let Some(ex) = resolved.strip_prefix('!') {
            task.output_exclusions.push(ex.to_owned());
        } else {
            task.outputs.push(resolved);
        }
    }
    task.env = string_list(merged.get("env"));
    task.pass_through_env = string_list(merged.get("passThroughEnv"));
    task.persistent = merged.get("persistent") == Some(&Value::Bool(true));
    task.topological_dependencies.sort();
    task.task_dependencies.sort();
    task.env.sort();
    task.pass_through_env.sort();
    task.outputs.sort();
    task.output_exclusions.sort();
    Ok(task)
}

fn root_result(root: &Path) -> TurboRoot {
    for name in ["turbo.json", "turbo.jsonc"] {
        let path = root.join(name);
        if path.is_file() {
            match read_config(&path) {
                Ok(Some(c)) => {
                    let entries = tasks_of(&c.value)
                        .into_iter()
                        .flatten()
                        .map(|(key, def)| {
                            let map = def.as_object().cloned().unwrap_or_default();
                            let mut topo = Vec::new();
                            let mut task = Vec::new();
                            for d in string_list(map.get("dependsOn")) {
                                match d.strip_prefix('^') {
                                    Some(x) => topo.push(x.to_owned()),
                                    None => task.push(d),
                                }
                            }
                            TurboRootEntry {
                                name: key.clone(),
                                topological_dependencies: topo,
                                task_dependencies: task,
                            }
                        })
                        .collect();
                    return TurboRoot {
                        globals: globals(Some(&c)),
                        future_flags: future_flags(Some(&c)),
                        entries,
                        files: vec![c.path],
                        error: None,
                    };
                }
                Ok(None) => break,
                Err(e) => {
                    return TurboRoot {
                        files: vec![path],
                        error: Some(e),
                        ..Default::default()
                    };
                }
            }
        }
    }
    TurboRoot::default()
}

fn package_names(root: &Path) -> HashMap<String, PathBuf> {
    let mut out = HashMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() {
                let name = e.file_name();
                if !matches!(
                    name.to_str(),
                    Some(".git" | "node_modules" | "target" | ".turbo" | ".turbotrace")
                ) {
                    stack.push(p);
                }
                continue;
            }
            if e.file_name() == "package.json"
                && let Ok(text) = std::fs::read_to_string(&p)
                && let Ok(v) = serde_json::from_str::<Value>(&text)
                && let Some(name) = v.get("name").and_then(Value::as_str)
            {
                out.entry(name.to_owned()).or_insert_with(|| d.clone());
            }
        }
    }
    out
}

fn selectors(query: &PackageQuery<'_>, is_root: bool) -> Vec<String> {
    let mut out = Vec::new();
    if is_root {
        out.push("//".to_owned());
        if let Some(native) = query.native_name
            && native != "//"
        {
            out.push(native.to_owned());
        }
        return out;
    }
    if let Some(name) = query.name.or(query.native_name) {
        out.push(name.to_owned());
    } else {
        out.push(query.rel.to_owned());
    }
    if let Some(native) = query.native_name
        && !out.iter().any(|s| s == native)
    {
        out.push(native.to_owned());
    }
    out
}

impl TestRepoModel {
    fn turbo_package(&self, root: &Path, query: &PackageQuery<'_>) -> TurboConfig {
        let root_cfg = match config_in(root) {
            Ok(c) => c,
            Err(e) => {
                return TurboConfig {
                    files: vec![root.join("turbo.json")],
                    error: Some(e),
                    ..Default::default()
                };
            }
        };
        if root_cfg.is_none() {
            return TurboConfig::default();
        }
        let root_globals = globals(root_cfg.as_ref());
        let mut files: Vec<PathBuf> = root_cfg.iter().map(|c| c.path.clone()).collect();
        let is_root = query.rel == "." || query.rel.is_empty();
        if !is_root {
            let package_cfg = match config_in(query.dir) {
                Ok(c) => c,
                Err(e) => {
                    files.extend(
                        ["turbo.json", "turbo.jsonc"]
                            .iter()
                            .map(|n| query.dir.join(n))
                            .filter(|p| p.is_file()),
                    );
                    return TurboConfig {
                        globals: root_globals,
                        files,
                        error: Some(e),
                        ..Default::default()
                    };
                }
            };
            let names_for_query = selectors(query, false);
            let mut chain: Vec<ConfigFile> = Vec::new();
            if let Some(pc) = package_cfg {
                let extends = string_list(pc.value.get("extends"));
                if extends.is_empty() {
                    // A package configuration must declare `extends`.
                    if let Some(root_c) = &root_cfg {
                        chain.push(root_c.clone());
                    }
                } else {
                    let names = package_names(root);
                    for e in extends {
                        if e == "//" {
                            if let Some(root_c) = &root_cfg {
                                chain.push(root_c.clone());
                            }
                        } else if let Some(dir) = names.get(&e) {
                            match config_in(dir) {
                                Ok(Some(c)) => chain.push(c),
                                Ok(None) => {
                                    files.extend(package_config_paths(dir));
                                    return TurboConfig {
                                        globals: root_globals,
                                        files,
                                        error: Some(format!(
                                            "Cannot extend from '{e}' without a package \
                                             'turbo.json'."
                                        )),
                                        ..Default::default()
                                    };
                                }
                                Err(err) => {
                                    return TurboConfig {
                                        globals: root_globals,
                                        files,
                                        error: Some(err),
                                        ..Default::default()
                                    };
                                }
                            }
                        } else {
                            return TurboConfig {
                                globals: root_globals,
                                files,
                                error: Some(format!(
                                    "Cannot extend from '{e}' without a package 'turbo.json'."
                                )),
                                ..Default::default()
                            };
                        }
                    }
                }
                files.push(pc.path.clone());
                chain.push(pc);
            } else if let Some(root_c) = &root_cfg {
                chain.push(root_c.clone());
            }
            files.sort();
            files.dedup();

            let mut names: BTreeSet<String> = BTreeSet::new();
            for config in &chain {
                if let Some(tasks) = tasks_of(&config.value) {
                    for key in tasks.keys() {
                        if names_for_query
                            .iter()
                            .any(|bare| raw_task_applies(key, bare, false))
                        {
                            names.insert(key_name(key).to_owned());
                        }
                    }
                }
            }
            let mut tasks = BTreeMap::new();
            for name in names {
                let mut merged: BTreeMap<String, Value> = BTreeMap::new();
                for bare in &names_for_query {
                    let mut defs: Vec<&serde_json::Map<String, Value>> = Vec::new();
                    let mut stop = false;
                    for config in chain.iter().rev() {
                        let Some(table) = tasks_of(&config.value) else {
                            continue;
                        };
                        let mut matches: Vec<&serde_json::Map<String, Value>> = Vec::new();
                        let scoped_key = format!("{bare}#{name}");
                        let scoped = table.get(&scoped_key);
                        if let Some(raw) = scoped
                            && let Some(obj) = raw.as_object()
                        {
                            matches.push(obj);
                        } else if let Some(raw) = table.get(&name)
                            && let Some(obj) = raw.as_object()
                        {
                            matches.push(obj);
                        }
                        for raw in matches.into_iter().rev() {
                            let reset = raw.get("extends") == Some(&Value::Bool(false));
                            let beyond = raw.keys().any(|k| k != "extends");
                            if !reset || beyond {
                                defs.push(raw);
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
                    defs.reverse();
                    for raw in defs {
                        merge_task(&mut merged, raw);
                    }
                }
                match build_task(&merged, query.rel) {
                    Ok(task) => {
                        tasks.insert(name, task);
                    }
                    Err(e) => {
                        return TurboConfig {
                            globals: root_globals,
                            files,
                            error: Some(e),
                            ..Default::default()
                        };
                    }
                }
            }
            return TurboConfig {
                tasks,
                globals: root_globals,
                files,
                error: None,
            };
        }
        // Root package: unscoped tasks, `//#task` keys and a root native
        // crate's `<crate>#task` keys.
        let mut_selectors = selectors(query, true);
        if let Some(cfg) = root_cfg {
            let mut names = BTreeSet::new();
            if let Some(table) = tasks_of(&cfg.value) {
                for key in table.keys() {
                    if mut_selectors
                        .iter()
                        .any(|bare| raw_task_applies(key, bare, true))
                    {
                        names.insert(key_name(key).to_owned());
                    }
                }
            }
            let mut tasks = BTreeMap::new();
            for name in names {
                let mut merged = BTreeMap::new();
                for bare in &mut_selectors {
                    let scoped_key = format!("{bare}#{name}");
                    let scoped = tasks_of(&cfg.value)
                        .and_then(|t| t.get(&scoped_key))
                        .and_then(Value::as_object);
                    if let Some(raw) = scoped.or_else(|| {
                        tasks_of(&cfg.value)
                            .and_then(|t| t.get(&name))
                            .and_then(Value::as_object)
                    }) {
                        merge_task(&mut merged, raw);
                    }
                }
                if let Ok(task) = build_task(&merged, ".") {
                    tasks.insert(name, task);
                }
            }
            return TurboConfig {
                tasks,
                globals: root_globals,
                files,
                error: None,
            };
        }
        TurboConfig {
            tasks: BTreeMap::new(),
            globals: root_globals,
            files,
            error: None,
        }
    }
}

fn package_config_paths(dir: &Path) -> Vec<PathBuf> {
    ["turbo.json", "turbo.jsonc"]
        .iter()
        .map(|n| dir.join(n))
        .filter(|p| p.is_file())
        .collect()
}

impl RepoModel for TestRepoModel {
    fn is_package_manifest(&self, file_name: &str) -> bool {
        turborepo_ecosystems::is_package_manifest(file_name)
    }

    fn ecosystem_package(
        &self,
        manifest: &str,
        contents: &str,
        dir: &str,
    ) -> Option<EcosystemPackage> {
        turborepo_ecosystems::package_for_manifest(manifest, contents, dir).map(|package| {
            EcosystemPackage {
                name: package.name,
                precedence: package.precedence,
            }
        })
    }

    fn turbo_package(&self, root: &Path, package: &PackageQuery<'_>) -> TurboConfig {
        let key = PackageKey {
            root: root.to_path_buf(),
            rel: package.rel.to_owned(),
            name: package.name.map(str::to_owned),
            native_name: package.native_name.map(str::to_owned),
        };
        if let Some(hit) = self
            .packages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return hit.clone();
        }
        let result = self.turbo_package(root, package);
        self.packages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, result.clone());
        result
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
        let result = root_result(root);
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
        let result = read_microfrontends(app_root);
        self.microfrontends
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, result.clone());
        result
    }
}

fn read_microfrontends(app_root: &Path) -> MicrofrontendsConfig {
    for name in ["microfrontends.json", "microfrontends.jsonc"] {
        let path = app_root.join(name);
        if path.is_file() {
            let Ok(text) = std::fs::read_to_string(&path) else {
                return MicrofrontendsConfig {
                    file: Some(path),
                    errors: vec!["unreadable microfrontends config".to_owned()],
                    ..Default::default()
                };
            };
            let Some(v) = turborepo_trace_core::jsonc::parse(&text) else {
                return MicrofrontendsConfig {
                    file: Some(path),
                    errors: vec!["parse error".to_owned()],
                    ..Default::default()
                };
            };
            let Some(apps) = v.get("applications").and_then(Value::as_object) else {
                return MicrofrontendsConfig {
                    file: Some(path),
                    applications: Vec::new(),
                    errors: Vec::new(),
                };
            };
            let applications = apps
                .iter()
                .map(|(name, def)| {
                    let package_name = def
                        .get("packageName")
                        .and_then(Value::as_str)
                        .unwrap_or(name)
                        .to_owned();
                    let routing = def.get("routing").map(|r| {
                        r.as_array()
                            .into_iter()
                            .flatten()
                            .map(|g| MicrofrontendsGroup {
                                flag: g.get("flag").and_then(Value::as_str).map(str::to_owned),
                                paths: string_list(g.get("paths")),
                            })
                            .collect::<Vec<_>>()
                    });
                    MicrofrontendsApplication {
                        name: name.clone(),
                        package_name,
                        routing,
                    }
                })
                .collect();
            return MicrofrontendsConfig {
                file: Some(path),
                applications,
                errors: Vec::new(),
            };
        }
    }
    MicrofrontendsConfig::default()
}
