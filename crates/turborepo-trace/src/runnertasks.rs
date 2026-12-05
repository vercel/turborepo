//! Which package scripts start a test runner that applies a selection
//! itself.
//!
//! A caller that hands tasks the selection of `affected` (a document named
//! by `TURBO_TRACE_SELECTION`) asks here which tasks would read it, and for
//! which run of the runner the selection speaks. The answer comes from the
//! task model of the graph (`turborepo_trace_tasks`): what the commands of a
//! script start, through package managers, `npx`, `cross-env` and the
//! binaries of workspace packages that wrap a runner or forward to one.
//!
//! A script has such runs ([`ScriptRuns`]) when
//!
//! - the configuration that jest or vitest finds in the script's package by
//!   itself loads the plugin of `@turbo/trace`
//!   (`turborepo_trace_frameworks::selectionplugin`), and
//! - the script starts that runner in its own package.
//!
//! Each run is the one the trace models: the runner, started in the
//! package's directory, with that configuration ([`RunnerRun`]). The words
//! of the command are not judged here. Whether the run that really happens
//! is that run (another configuration, a setup file handed over on the
//! command line, a preloaded module) is for the plugin to see, in the runner,
//! on the configuration the runner resolved: it drops no test file of any
//! other run. So a wrong answer here costs no test: a run that is missed
//! gets no document, and a run that is not the modelled one runs every test.
//! What a wrong "yes" costs is a document, and with it another hash, for a
//! task that reads none: so a script that hands a binary of a workspace
//! package a word of its own is left alone ([`hands_a_binary_a_word`]).
//!
//! No graph is read or built. Nothing is read for a script whose text names
//! neither a runner nor a binary of a workspace package (a `build`, a
//! `lint`), and no script is analyzed in a package whose own configuration
//! does not load the plugin. Of the others, a script whose text starts with
//! the runner's name is such a run as it is; a script that names the runner
//! elsewhere, or a binary of a workspace package, is analyzed as the graph
//! store analyzes a package ([`may_start_a_runner`]).

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use rayon::prelude::*;
use turborepo_trace_frameworks::{
    ModuleResolver, SimpleResolver, Target, cmdline, common::is_path_request, selectionplugin,
};
use turborepo_trace_tasks::{
    Options, Task,
    sources::{Workspace, read_json},
    spec::{TaskId, TestRun},
};

use crate::api::{Changes, Repo};

/// A script of a package.
#[derive(Clone, Copy, Debug)]
pub struct Script<'a> {
    /// The directory of its package relative to the repository root,
    /// `/`-separated and empty for the root.
    pub dir: &'a str,
    /// Its name (`test`).
    pub name: &'a str,
    /// Its text (`jest --ci`).
    pub text: &'a str,
}

/// A run of a test runner as the trace models it: the runner, started in
/// the directory of the script's package, with the configuration it finds
/// there.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RunnerRun {
    /// The framework of the runner (`jest`, `vitest`).
    pub framework: String,
    /// The configuration file the runner reads, relative to the repository
    /// root and `/`-separated.
    pub config: String,
}

/// The runs of a script whose runner applies a selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptRuns {
    /// One run for each framework, sorted by framework.
    pub runs: Vec<RunnerRun>,
    /// The files that define how the script runs what it starts, by the task
    /// model (`TaskSpec::definition`): the source of a binary of a workspace
    /// package that the script runs, with the files of the binary's package
    /// that it imports or names by a path from its own location. A change of
    /// one of them selects every test the script starts. Empty for a script
    /// that is not analyzed (its text starts with the runner).
    pub definition: Vec<PathBuf>,
}

/// What the trace reads of a run's configuration and command, as paths
/// relative to the repository root, `/`-separated, with links followed.
///
/// The selection is made from a static reading of the configuration file.
/// The plugin, in the runner, looks at the configuration the runner really
/// resolved and drops a test file only when every file and directory of the
/// repository that it names is listed here: a value the reading missed (a
/// computed setup file, a directory modules are found in) keeps every test.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunReading {
    /// The files that the reading takes from the configuration and the
    /// command: the configuration file and the files it is assembled from,
    /// and what the trace makes an input of every test of the run (setup
    /// files, global setup and teardown, a test environment, transforms, a
    /// resolver, a runner, snapshot serializers and resolver, a preset) or
    /// resolves imports to (the file an alias names).
    pub inputs: Vec<String>,
    /// The directories that the reading takes as directories: the roots of
    /// the run, and the directories that aliases lead into.
    pub directories: Vec<String>,
    /// The files among [`RunReading::inputs`] that the command of the script
    /// preloads into the runner (`NODE_OPTIONS=--require ./x.js`).
    pub preloads: Vec<String>,
}

/// The reading of `run`, the run of the script with the text `script` in the
/// package in `dir` (relative to `root`, empty for the root package), which
/// the files `definition` define ([`ScriptRuns::definition`]).
///
/// The files of `definition` are inputs of the run: the selection takes
/// every test the script starts when one of them changes. A program that
/// wraps the runner hands it files of its own package (a reporter); the
/// plugin accepts one that is listed here.
///
/// It is the adapter's reading (`Framework::load`), which is what the graph
/// is built from, with the files the commands of the package's scripts
/// name. A module that is named as a package (a preset, an environment of a
/// workspace package) is not resolved here and is not listed: when it is
/// code of the repository, the plugin keeps every test.
pub fn run_reading(
    root: &Path,
    dir: &str,
    run: &RunnerRun,
    script: &str,
    definition: &[PathBuf],
) -> RunReading {
    let Some(framework) = turborepo_trace_frameworks::framework(&run.framework) else {
        return RunReading::default();
    };
    let Ok(real_root) = std::fs::canonicalize(root) else {
        return RunReading::default();
    };
    let mut inputs = BTreeSet::new();
    let mut directories = BTreeSet::new();
    macro_rules! add {
        ($path:expr) => {
            if let Some((path, directory)) = in_repository(&real_root, $path) {
                if directory {
                    directories.insert(path);
                } else {
                    inputs.insert(path);
                }
            }
        };
    }
    let config = root.join(&run.config);
    add!(&config);
    for file in definition {
        // (A manifest or a lockfile defines a run by the fields the script
        // reads of it, not as a file.)
        let by_field = file
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| DEFINED_BY_FIELD.contains(&name));
        if !by_field && let Some((path, false)) = in_repository(&real_root, file) {
            inputs.insert(path);
        }
    }
    let loaded = framework.load(&config);
    let resolver = SimpleResolver::default();
    if let Some(file) = &loaded.config_file {
        add!(file);
    }
    for project in &loaded.projects {
        let global = &project.global;
        for file in project
            .config_file
            .iter()
            .chain(&global.config_files)
            .chain(&global.js_entries)
        {
            add!(file);
        }
        for entry in &global.entries {
            match &entry.target {
                Target::Path(path) => add!(path),
                Target::Module { request, from_dir } => {
                    if let Some(path) = resolver.resolve(request, from_dir) {
                        add!(&path);
                    }
                }
            }
        }
        for root in project
            .resolution
            .roots
            .iter()
            .chain(&project.discovery.roots)
        {
            add!(root);
        }
        for alias in &project.resolution.aliases {
            for replacement in &alias.replacements {
                if let Some(path) = named_path(replacement, &project.root_dir) {
                    add!(&path);
                } else if let Some(entry) =
                    workspace_entry(replacement, &project.root_dir, &real_root)
                {
                    // Listed also when nothing built it yet: the runner
                    // names it once it is there.
                    inputs.insert(entry);
                }
            }
        }
    }
    // The files the script's own command preloads: listed only as inputs
    // that the reading has.
    let package = root.join(dir);
    let mut preloads = BTreeSet::new();
    for command in cmdline::script_commands(script) {
        let Some(cwd) = &command.cwd else {
            continue;
        };
        if command.framework != run.framework {
            continue;
        }
        let cwd = package.join(cwd);
        for value in command.preloads.iter().filter(|v| is_path_request(v)) {
            let listed = resolver
                .resolve(value, &cwd)
                .and_then(|path| in_repository(&real_root, &path))
                .filter(|(path, directory)| !directory && inputs.contains(path));
            if let Some((path, _)) = listed {
                preloads.insert(path);
            }
        }
    }
    RunReading {
        inputs: inputs.into_iter().collect(),
        directories: directories.into_iter().collect(),
        preloads: preloads.into_iter().collect(),
    }
}

/// Files that define a task by a part of their content: a change of the
/// file as such does not select every test of the task.
const DEFINED_BY_FIELD: [&str; 10] = [
    "package.json",
    "pnpm-lock.yaml",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "bun.lock",
    "Cargo.lock",
    "go.sum",
    "uv.lock",
    "poetry.lock",
];

/// Characters with which a string of a configuration is a pattern or a
/// template and not a path (the plugin has the same list).
const PATTERN: &str = "$*?()[]{}|^+\\";

/// The file or directory that `text`, the target of an alias, names: `text`
/// as a path (from `base` when it is relative), or, for a template that is no
/// path (`/repo/src/$1`), the directory in front of its first special
/// character. The plugin reads the strings of a resolved configuration the
/// same way.
fn named_path(text: &str, base: &Path) -> Option<PathBuf> {
    let existing = |text: &str| {
        let path = base.join(text);
        path.exists().then_some(path)
    };
    existing(text).or_else(|| {
        let special = text.find(|c: char| PATTERN.contains(c))?;
        let cut = text[..special].rfind('/')?;
        (cut > 0).then(|| existing(&text[..cut])).flatten()
    })
}

/// Conditions of `exports` that node takes when a configuration file asks
/// where a module is (`require.resolve`).
const REQUIRE_CONDITIONS: [&str; 5] = ["node", "node-addons", "module-sync", "require", "default"];

/// The file that `request`, the target of an alias that is a module request
/// and no path (`require.resolve("@repo/ui")` in a configuration reaches
/// the reading as the request `@repo/ui`), names when node resolves it from
/// `from`: the entry of a package of the workspace, relative to `real_root`
/// and `/`-separated. The graph resolves the request the same way and
/// links whoever imports through the alias to that file, or, when the file
/// is build output that git ignores, to what builds it.
///
/// `None` for a request of an installed package (not a file of the
/// repository), for one that is not found, and for a package whose
/// `exports` do not name one file for the request. The file itself need not
/// be there: build output is missing before the first build.
fn workspace_entry(request: &str, from: &Path, real_root: &Path) -> Option<String> {
    if is_path_request(request) || request.contains(|c: char| PATTERN.contains(c) || c == ':') {
        return None;
    }
    let mut parts = request.splitn(if request.starts_with('@') { 3 } else { 2 }, '/');
    let name = if request.starts_with('@') {
        format!("{}/{}", parts.next()?, parts.next()?)
    } else {
        parts.next()?.to_owned()
    };
    let subpath = parts.next().unwrap_or("");
    // The first directory of that name on node's way.
    let package = from
        .ancestors()
        .map(|dir| dir.join("node_modules").join(&name))
        .find(|dir| dir.is_dir())?;
    let package = std::fs::canonicalize(package).ok()?;
    let (inside, _) = in_repository(real_root, &package)?;
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(package.join("package.json")).ok()?).ok()?;
    let written = match manifest.get("exports") {
        Some(exports) => {
            let key = if subpath.is_empty() {
                ".".to_owned()
            } else {
                format!("./{subpath}")
            };
            let subpaths = exports
                .as_object()
                .is_some_and(|object| object.keys().any(|key| key.starts_with('.')));
            let value = if subpaths {
                exports.get(&key)?
            } else if subpath.is_empty() {
                exports
            } else {
                return None;
            };
            exported(value, 0)?.to_owned()
        }
        None if subpath.is_empty() => manifest
            .get("main")
            .and_then(|main| main.as_str())
            .unwrap_or("index.js")
            .to_owned(),
        None => subpath.to_owned(),
    };
    let mut entry: Vec<&str> = Vec::new();
    for part in written.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            part => entry.push(part),
        }
    }
    let mut entry = entry.join("/");
    // A request without an extension: the file node finds, when it is there.
    if !package.join(&entry).is_file() {
        let found = [".js", ".json", ".node", "/index.js"]
            .iter()
            .map(|suffix| format!("{entry}{suffix}"))
            .find(|candidate| package.join(candidate).is_file());
        match found {
            Some(found) => entry = found,
            None if Path::new(&entry).extension().is_none() => return None,
            None => {}
        }
    }
    Some(if inside.is_empty() {
        entry
    } else {
        format!("{inside}/{entry}")
    })
}

/// The file that the value of `exports` for one subpath gives node for a
/// `require`: a string, or the first condition of an object, in its order,
/// that node takes and that gives one.
fn exported(value: &serde_json::Value, depth: usize) -> Option<&str> {
    match value {
        serde_json::Value::String(file) => Some(file),
        serde_json::Value::Object(conditions) if depth < 8 => conditions
            .iter()
            .filter(|(name, _)| REQUIRE_CONDITIONS.contains(&name.as_str()))
            .find_map(|(_, value)| exported(value, depth + 1)),
        _ => None,
    }
}

/// Whether the graph that tests are selected from follows the file behind
/// every condition branch of the `exports` and `imports` of a package of
/// the workspace (`TraceOptions::first_party_branches`, which the graph
/// store switches on). A run then takes no file of the repository through
/// a condition that the selection did not follow, whatever conditions its
/// runner resolves with, and a caller has no conditions to hand a plugin
/// to compare ([`repository_conditions`]). The files of an installed
/// package are no inputs of a selection: its conditions do not matter.
pub const FOLLOWS_EVERY_CONDITION_BRANCH: bool = true;

/// The manifest fields by which the selection enters a package of the
/// workspace that has no `exports`: a reference to it depends on the file
/// behind each of them. A run that resolves by another field (a bundler's
/// list of main fields) can take a file the selection did not follow.
pub const FOLLOWED_MAIN_FIELDS: &[&str] = turborepo_trace_lang_js::resolve::FIRST_PARTY_MAIN_FIELDS;

/// The conditions that the selection resolves `exports` and `imports` of
/// packages with, and every condition that `exports` or `imports` of a
/// manifest of the workspace's packages (`members`, directories relative to
/// `root`, and the root package) names, sorted.
///
/// A run of a test runner can resolve with other conditions (a test
/// environment's `browser`). That gives another file of the repository only
/// through a condition that a manifest of the repository names: the plugin
/// of the runner drops no test file when such a condition is in force in
/// its run and not in the selection, or the other way round.
pub fn repository_conditions(root: &Path, members: &[String]) -> (Vec<String>, Vec<String>) {
    let read: Vec<String> = turborepo_trace_lang_js::resolve::DEFAULT_CONDITIONS
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let named: BTreeSet<String> = members
        .par_iter()
        .map(|dir| root.join(dir))
        .chain(rayon::iter::once(root.to_path_buf()))
        .flat_map_iter(|dir| {
            let mut names = Vec::new();
            // Most manifests have neither field: they are not parsed.
            let json = std::fs::read(dir.join("package.json"))
                .ok()
                .filter(|bytes| {
                    find(bytes, b"\"exports\"").is_some() || find(bytes, b"\"imports\"").is_some()
                })
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
            if let Some(json) = json {
                for field in ["exports", "imports"] {
                    if let Some(value) = json.get(field) {
                        condition_names(value, &mut names, 0);
                    }
                }
            }
            names
        })
        .collect();
    (read, named.into_iter().collect())
}

/// The condition names below `value` of `exports` or `imports`: the keys of
/// its objects that are no subpath (`./x`) and no import name (`#x`).
fn condition_names(value: &serde_json::Value, names: &mut Vec<String>, depth: usize) {
    if depth > 16 {
        return;
    }
    match value {
        serde_json::Value::Object(object) => {
            for (key, value) in object {
                if !key.starts_with('.') && !key.starts_with('#') {
                    names.push(key.clone());
                }
                condition_names(value, names, depth + 1);
            }
        }
        serde_json::Value::Array(items) => items
            .iter()
            .for_each(|item| condition_names(item, names, depth + 1)),
        _ => {}
    }
}

/// `path` relative to `real_root` (the repository root, links followed) and
/// `/`-separated, and whether it is a directory: `None` for a path that is
/// not there, is outside the repository or is installed code (a
/// `node_modules` directory on its real path).
fn in_repository(real_root: &Path, path: &Path) -> Option<(String, bool)> {
    let real = std::fs::canonicalize(path).ok()?;
    let inside = real.strip_prefix(real_root).ok()?;
    let mut parts = Vec::new();
    for part in inside.components() {
        let part = part.as_os_str().to_str()?;
        if part == "node_modules" {
            return None;
        }
        parts.push(part);
    }
    Some((parts.join("/"), real.is_dir()))
}

/// The runners with a plugin.
const FRAMEWORKS: [&str; 2] = ["jest", "vitest"];

/// For each script of `scripts`: its runs, when it starts a test runner that
/// applies a selection of `changes`. `None` for every other script, for
/// every script off Unix, and for every script when `changes` are read and
/// hold no change: there is no selection to apply then
/// ([`crate::api::has_changes`], asked only when the text of a script can
/// start a runner).
pub fn selection_runs(
    repo: &Repo<'_>,
    changes: &Changes,
    scripts: &[Script<'_>],
) -> Vec<Option<ScriptRuns>> {
    if crate::api::supported().is_err() {
        return vec![None; scripts.len()];
    }
    selection_runs_in(
        repo.root.as_std_path(),
        crate::adapter::member_dirs(repo.packages),
        scripts,
        &|| crate::api::has_changes(repo, changes),
    )
}

/// The directory of a package, and the frameworks its scripts start in it,
/// by script name.
type PackageRuns<'a> = (&'a str, Vec<(String, Vec<String>, Vec<PathBuf>)>);

fn selection_runs_in(
    root: &Path,
    members: &[String],
    scripts: &[Script<'_>],
    has_changes: &dyn Fn() -> bool,
) -> Vec<Option<ScriptRuns>> {
    let mut out = vec![None; scripts.len()];
    // The binaries of the workspace's packages, read when a script names
    // neither runner.
    let binaries = OnceLock::new();
    let binaries = || binaries.get_or_init(|| workspace_binaries(root, members));
    // The scripts whose text can start a runner: `Some` with the runner
    // the text starts with, `None` for a script to analyze.
    let candidates: Vec<(usize, Option<&'static str>)> = scripts
        .iter()
        .enumerate()
        .filter_map(|(i, script)| match starts_with_the_runner(script.text) {
            Some(framework) => Some((i, Some(framework))),
            // (A script that hands a binary a word is left alone before anything
            // of its package is read: a `build` costs what it costs without this.)
            None => (may_start_a_runner(script.text, &binaries)
                && !hands_a_binary_a_word(script.text, binaries()))
            .then_some((i, None)),
        })
        .collect();
    if candidates.is_empty() || !has_changes() {
        return out;
    }
    // Those of their packages whose own configuration loads the plugin,
    // with the runs the trace models there.
    let mut dirs: Vec<&str> = candidates.iter().map(|(i, _)| scripts[*i].dir).collect();
    dirs.sort_unstable();
    dirs.dedup();
    let with_plugin: Vec<(&str, Vec<RunnerRun>)> = dirs
        .par_iter()
        .filter_map(|dir| {
            let runs = modelled_runs(root, dir);
            (!runs.is_empty()).then_some((*dir, runs))
        })
        .collect();
    let modelled = |dir: &str| {
        with_plugin
            .iter()
            .find(|(of, _)| *of == dir)
            .map(|(_, runs)| runs.as_slice())
    };
    let mut analyzed: Vec<usize> = Vec::new();
    for (i, framework) in candidates {
        let Some(runs) = modelled(scripts[i].dir) else {
            continue;
        };
        match framework {
            Some(framework) => out[i] = script_runs(runs, &[framework.to_owned()], &[]),
            None => analyzed.push(i),
        }
    }
    if analyzed.is_empty() {
        return out;
    }
    let workspace = Workspace::from_roots_with(root, members, &|manifest| read_json(manifest));
    // One analysis per package, on several threads.
    let mut dirs: Vec<&str> = analyzed.iter().map(|&i| scripts[i].dir).collect();
    dirs.sort_unstable();
    dirs.dedup();
    let of_dirs: Vec<PackageRuns<'_>> = dirs
        .par_iter()
        .map(|dir| {
            let dir: &str = dir;
            (dir, analyze(&workspace, dir))
        })
        .collect();
    for i in analyzed {
        let script = &scripts[i];
        let started = of_dirs
            .iter()
            .find(|(dir, _)| *dir == script.dir)
            .and_then(|(_, runs)| runs.iter().find(|(name, ..)| name == script.name))
            .map(|(_, frameworks, definition)| (frameworks.as_slice(), definition.as_slice()));
        let vitest_only = hands_a_binary_the_run_word(script.text, binaries());
        out[i] = started
            .zip(modelled(script.dir))
            .and_then(|((started, definition), runs)| {
                if vitest_only {
                    let started: Vec<String> = started
                        .iter()
                        .filter(|framework| *framework == "vitest")
                        .cloned()
                        .collect();
                    script_runs(runs, &started, definition)
                } else {
                    script_runs(runs, started, definition)
                }
            });
    }
    out
}

/// The runs the trace models in the package in `dir`: one for each runner
/// whose configuration there loads the plugin.
fn modelled_runs(root: &Path, dir: &str) -> Vec<RunnerRun> {
    let package = root.join(dir);
    FRAMEWORKS
        .iter()
        .filter_map(|framework| {
            let config = selectionplugin::config_in_dir(framework, &package)?;
            if !selectionplugin::loaded_by(framework, &config) {
                return None;
            }
            let config = config.strip_prefix(root).ok()?.to_str()?.replace('\\', "/");
            Some(RunnerRun {
                framework: (*framework).to_owned(),
                config,
            })
        })
        .collect()
}

/// Those of `modelled` whose framework is among `started`.
fn script_runs(
    modelled: &[RunnerRun],
    started: &[String],
    definition: &[PathBuf],
) -> Option<ScriptRuns> {
    let runs: Vec<RunnerRun> = modelled
        .iter()
        .filter(|run| started.contains(&run.framework))
        .cloned()
        .collect();
    (!runs.is_empty()).then(|| ScriptRuns {
        runs,
        definition: definition.to_vec(),
    })
}

/// The frameworks that the scripts of the package in `dir` (empty: the root)
/// start in the package's own directory, by the task model: its scripts
/// analyzed as the graph store analyzes them. With each, the files that
/// define how the script runs ([`ScriptRuns::definition`]).
fn analyze(workspace: &Workspace, dir: &str) -> Vec<(String, Vec<String>, Vec<PathBuf>)> {
    let rel = if dir.is_empty() { "." } else { dir };
    let Some(package) = workspace.packages.iter().find(|package| package.rel == rel) else {
        return Vec::new();
    };
    turborepo_trace_tasks::analyze_package(workspace, package, &Options::default())
        .iter()
        .filter_map(|task| match &task.id {
            TaskId::Script { package: of, name } if of == rel => Some((
                name.clone(),
                started_here(task, &package.dir),
                task.spec.definition.clone(),
            )),
            _ => None,
        })
        .collect()
}

/// The frameworks with a plugin that `task` starts in `package_dir`.
fn started_here(task: &Task, package_dir: &Path) -> Vec<String> {
    let mut frameworks: Vec<String> = task
        .spec
        .runs
        .iter()
        .filter_map(|run| match run {
            TestRun::Tests { framework, dir }
                if selectionplugin::module_of(framework).is_some()
                    && same_directory(dir, package_dir) =>
            {
                Some(framework.clone())
            }
            _ => None,
        })
        .collect();
    frameworks.sort();
    frameworks.dedup();
    frameworks
}

/// Whether the text of a script hands a binary of a workspace package a
/// word that is no option (`repo build`, `tool test unit`).
///
/// The task model says what such a binary can start, not what it starts
/// for these words: a binary with `build`, `lint` and `test` subcommands
/// starts the runner for one of them, and one that forwards its words to
/// the runner starts `jest build`, a run of the tests whose path holds
/// `build`. A script with such a word is handed no document: for most of
/// them it would be another hash and a selection made for a task that runs
/// no test. This costs narrowing, never a test.
fn hands_a_binary_a_word(text: &str, binaries: &BTreeSet<String>) -> bool {
    // Each command of the text by itself.
    text.split(|c: char| "&|;()".contains(c)).any(|command| {
        let mut words = command
            .split_whitespace()
            .skip_while(|word| !binaries.contains(*word))
            .peekable();
        if words.next().is_none() {
            return false;
        }
        // The runner's own word for one run of the tests, handed on by a
        // binary that forwards its words.
        words.next_if(|word| *word == RUN_WORD);
        words.any(|word| !word.starts_with('-'))
    })
}

/// The word with which vitest runs the tests once (`vitest run`).
const RUN_WORD: &str = "run";

/// Whether the text of a script hands a binary of a workspace package the
/// word [`RUN_WORD`] as its first word. When the binary forwards its words
/// to vitest, that is `vitest run`: the run the trace models. A binary that
/// does something else for the word starts no vitest with the plugin, or a
/// run that the plugin does not accept: the document then costs the task
/// another hash, and never a test. Jest has no such word (`jest run` runs
/// the test files whose path holds `run`).
fn hands_a_binary_the_run_word(text: &str, binaries: &BTreeSet<String>) -> bool {
    text.split(|c: char| "&|;()".contains(c)).any(|command| {
        let mut words = command
            .split_whitespace()
            .skip_while(|word| !binaries.contains(*word));
        words.next().is_some() && words.next() == Some(RUN_WORD)
    })
}

/// The framework of the runner that the text of a script starts with
/// (`jest --ci`, `vitest run`), when the text is one command without shell
/// syntax: a run of that runner in the script's package, whatever its
/// arguments are. Such a script is not analyzed.
fn starts_with_the_runner(text: &str) -> Option<&'static str> {
    if text.contains(|c: char| SHELL_SYNTAX.contains(c)) {
        return None;
    }
    match text.split_whitespace().next()? {
        "jest" => Some("jest"),
        "vitest" => Some("vitest"),
        _ => None,
    }
}

/// Characters of a script with which its text is more than one command and
/// its words.
const SHELL_SYNTAX: &str = "$`()<>|;&{}\"'\\*?[]~#!\n";

/// Whether the text of a script can start a runner with a plugin, so that
/// the script is worth an analysis: a word of it is `jest` or `vitest`, also
/// as the last part of a path, or the name of a binary of a workspace
/// package. A `build` or `lint` script is not analyzed.
fn may_start_a_runner<'b>(text: &str, binaries: &dyn Fn() -> &'b BTreeSet<String>) -> bool {
    let words = || {
        text.split(|c: char| c.is_whitespace() || "&|;()=\"'`".contains(c))
            .filter(|word| !word.is_empty())
    };
    words().any(|word| {
        let name = word.rsplit('/').next().unwrap_or(word);
        FRAMEWORKS.contains(&name) || name == "jest.js" || name == "vitest.mjs"
    }) || words().any(|word| binaries().contains(word))
}

/// The names of the binaries (`bin` of `package.json`) of the packages in
/// `members` and of the root package.
fn workspace_binaries(root: &Path, members: &[String]) -> BTreeSet<String> {
    members
        .par_iter()
        .map(|dir| root.join(dir))
        .chain(rayon::iter::once(root.to_path_buf()))
        .flat_map_iter(|dir| {
            let manifest = dir.join("package.json");
            // Most packages have no binary: their manifests are not parsed.
            let json = std::fs::read(&manifest)
                .ok()
                .filter(|bytes| find(bytes, b"\"bin\"").is_some())
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
            let Some(json) = json else {
                return Vec::new();
            };
            match &json["bin"] {
                serde_json::Value::Object(binaries) => binaries.keys().cloned().collect(),
                // One binary, named like the package without its scope.
                serde_json::Value::String(_) => json["name"]
                    .as_str()
                    .map(|name| name.rsplit('/').next().unwrap_or(name).to_owned())
                    .into_iter()
                    .collect(),
                _ => Vec::new(),
            }
        })
        .collect()
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Whether two paths name one file or directory, also through a link on the
/// way.
fn same_directory(a: &Path, b: &Path) -> bool {
    a == b
        || matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn write(root: &Path, name: &str, text: &str) {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    const JEST_PLUGIN: &str = "const { withTurboTrace } = \
                               require(\"@turbo/trace/jest\");\nmodule.exports = withTurboTrace({ \
                               testEnvironment: \"node\" });\n";
    const VITEST_PLUGIN: &str = "import { turboTrace } from \"@turbo/trace/vitest\";\nimport { \
                                 defineConfig } from \"vitest/config\";\nexport default \
                                 defineConfig({ plugins: [turboTrace()] });\n";
    const VITEST_PLAIN: &str =
        "import { defineConfig } from \"vitest/config\";\nexport default defineConfig({});\n";

    /// The files of a package: paths in it, and their text.
    type Files<'a> = &'a [(&'a str, &'a str)];

    /// A repository of packages, each with one `test` script and
    /// configuration files, and a package `tools` whose binaries wrap the
    /// runners.
    fn repository(packages: &[(&str, &str, Files<'_>)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join(".git")).unwrap();
        write(
            root,
            "package.json",
            "{\"name\":\"root\",\"private\":true,\"workspaces\":[\"packages/*\"]}\n",
        );
        write(
            root,
            "packages/tools/package.json",
            "{\"name\":\"tools\",\"version\":\"1.0.0\",\"bin\":{\"vitest-wrap\":\"bin/vitest-wrap.\
             js\",\"jest-wrap\":\"bin/jest-wrap.js\"}}\n",
        );
        for runner in ["vitest", "jest"] {
            write(
                root,
                &format!("packages/tools/bin/{runner}-wrap.js"),
                &format!(
                    "#!/usr/bin/env node\nconst {{ spawnSync }} = \
                     require(\"node:child_process\");\nconst args = [\"exec\", \"{runner}\", \
                     ...process.argv.slice(2), \"--reporter=default\"];\nconst result = \
                     spawnSync(\"pnpm\", args, {{ stdio: \"inherit\" \
                     }});\nprocess.exit(result.status ?? 1);\n"
                ),
            );
        }
        for (name, script, files) in packages {
            write(
                root,
                &format!("packages/{name}/package.json"),
                &serde_json::json!({
                    "name": name,
                    "version": "1.0.0",
                    "scripts": { "test": script },
                    "devDependencies": { "tools": "*" },
                })
                .to_string(),
            );
            for (file, text) in *files {
                write(root, &format!("packages/{name}/{file}"), text);
            }
        }
        dir
    }

    /// The runs of the `test` scripts of the packages `names`.
    fn runs(root: &Path, names: &[&str]) -> Vec<Option<ScriptRuns>> {
        let root = fs::canonicalize(root).unwrap();
        let members: Vec<String> = fs::read_dir(root.join("packages"))
            .unwrap()
            .map(|entry| format!("packages/{}", entry.unwrap().file_name().to_string_lossy()))
            .collect();
        let located: Vec<(String, String)> = names
            .iter()
            .map(|name| {
                let dir = format!("packages/{name}");
                let manifest: serde_json::Value = serde_json::from_slice(
                    &fs::read(root.join(&dir).join("package.json")).unwrap(),
                )
                .unwrap();
                (
                    dir,
                    manifest["scripts"]["test"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        let scripts: Vec<Script<'_>> = located
            .iter()
            .map(|(dir, text)| Script {
                dir,
                name: "test",
                text,
            })
            .collect();
        // What defines a script is asked for by the tests of the reading.
        selection_runs_in(&root, &members, &scripts, &|| true)
            .into_iter()
            .map(|runs| {
                runs.map(|runs| ScriptRuns {
                    definition: Vec::new(),
                    ..runs
                })
            })
            .collect()
    }

    /// The run of `framework` in the package `name`, with the configuration
    /// file named as the fixtures name it.
    fn some(name: &str, framework: &str) -> Option<ScriptRuns> {
        let config = if framework == "jest" {
            "jest.config.js"
        } else {
            "vitest.config.ts"
        };
        Some(ScriptRuns {
            runs: vec![RunnerRun {
                framework: framework.to_owned(),
                config: format!("packages/{name}/{config}"),
            }],
            definition: Vec::new(),
        })
    }

    /// One package for each script, named `p<index>`, with `files`.
    fn packages_of<'a>(scripts: &[(&'a str, Files<'a>)]) -> (tempfile::TempDir, Vec<String>) {
        let named: Vec<(String, &str, Files<'_>)> = scripts
            .iter()
            .enumerate()
            .map(|(i, (script, files))| (format!("p{i}"), *script, *files))
            .collect();
        let packages: Vec<(&str, &str, Files<'_>)> = named
            .iter()
            .map(|(name, script, files)| (name.as_str(), *script, *files))
            .collect();
        let names = named.iter().map(|(name, ..)| name.clone()).collect();
        (repository(&packages), names)
    }

    const JEST: Files<'static> = &[("jest.config.js", JEST_PLUGIN)];
    const VITEST: Files<'static> = &[("vitest.config.ts", VITEST_PLUGIN)];

    #[test]
    fn the_runner_started_directly() {
        let dir = repository(&[
            ("a", "jest", JEST),
            ("b", "jest --ci --maxWorkers=2", JEST),
            ("c", "vitest run", VITEST),
            ("d", "CI=1 jest", JEST),
            ("e", "pnpm exec vitest run", VITEST),
            ("f", "cross-env NODE_ENV=test jest", JEST),
        ]);
        assert_eq!(
            runs(dir.path(), &["a", "b", "c", "d", "e", "f"]),
            [
                some("a", "jest"),
                some("b", "jest"),
                some("c", "vitest"),
                some("d", "jest"),
                some("e", "vitest"),
                some("f", "jest"),
            ]
        );
    }

    /// A binary that starts another tool before the runner: the script has
    /// the run of the runner, and the plugin sees whether it is that run.
    #[test]
    fn a_binary_that_starts_another_tool_too() {
        let dir = repository(&[("a", "check-wrap", VITEST)]);
        write(
            dir.path(),
            "packages/tools/package.json",
            "{\"name\":\"tools\",\"version\":\"1.0.0\",\"bin\":{\"check-wrap\":\"bin/check-wrap.\
             js\"}}\n",
        );
        write(
            dir.path(),
            "packages/tools/bin/check-wrap.js",
            "#!/usr/bin/env node\nconst { spawnSync } = require(\"node:child_process\");\nconst \
             types = spawnSync(\"tsc\", [\"--noEmit\"], { stdio: \"inherit\" });\nconst tests = \
             spawnSync(\"vitest\", [\"run\"], { stdio: \"inherit\" });\nprocess.exit(types.status \
             || tests.status);\n",
        );
        assert_eq!(runs(dir.path(), &["a"]), [some("a", "vitest")]);
    }

    #[test]
    fn the_runner_started_through_a_binary_of_a_workspace_package() {
        let dir = repository(&[
            ("a", "vitest-wrap --run", VITEST),
            ("b", "jest-wrap", JEST),
            ("c", "tsc --noEmit && vitest-wrap --run", VITEST),
        ]);
        assert_eq!(
            runs(dir.path(), &["a", "b", "c"]),
            [some("a", "vitest"), some("b", "jest"), some("c", "vitest")]
        );
    }

    /// Whether there is a change is asked only for a script whose text can
    /// start a runner, and without one no script has a run.
    #[test]
    fn without_a_change_no_script_has_a_run() {
        let dir = repository(&[("a", "jest", JEST), ("b", "tsc --noEmit", JEST)]);
        let root = fs::canonicalize(dir.path()).unwrap();
        let members = ["packages/a".to_owned(), "packages/b".to_owned()];
        let script = |name: &'static str, text: &'static str| Script {
            dir: name,
            name: "test",
            text,
        };
        let asked = std::cell::Cell::new(0);
        let none = || {
            asked.set(asked.get() + 1);
            false
        };
        let build = [script("packages/b", "tsc --noEmit")];
        assert_eq!(selection_runs_in(&root, &members, &build, &none), [None]);
        assert_eq!(asked.get(), 0);
        let test = [script("packages/a", "jest")];
        assert_eq!(selection_runs_in(&root, &members, &test, &none), [None]);
        assert_eq!(asked.get(), 1);
        assert_eq!(
            selection_runs_in(&root, &members, &test, &|| true),
            [some("a", "jest")]
        );
    }

    #[test]
    fn a_script_whose_runner_reads_no_selection() {
        let dir = repository(&[
            // No plugin; no configuration file at all.
            ("a", "vitest run", &[("vitest.config.ts", VITEST_PLAIN)]),
            ("b", "vitest run", &[]),
            ("c", "jest", &[]),
            // No test runner, another runner, another task.
            ("d", "tsc --noEmit", JEST),
            ("e", "node --test", JEST),
            ("f", "pnpm run test:unit", JEST),
            // The plugin of another runner.
            ("g", "vitest run", JEST),
            ("h", "tsc --noEmit && vitest run", JEST),
        ]);
        assert_eq!(
            runs(dir.path(), &["a", "b", "c", "d", "e", "f", "g", "h"]),
            [None, None, None, None, None, None, None, None]
        );
    }

    /// The words of the command are not judged: whatever the script hands
    /// the runner, the run that is modelled is the runner in the package
    /// with the package's configuration, and the plugin compares.
    #[test]
    fn the_words_of_the_command_do_not_decide() {
        let jest: Files<'_> = &[
            ("jest.config.js", JEST_PLUGIN),
            ("jest.alt.config.js", JEST_PLUGIN),
        ];
        let scripts: Vec<(&str, Files<'_>)> = [
            "jest --config jest.config.js",
            "jest --config=jest.alt.config.js",
            "jest -ic jest.alt.config.js",
            "jest -c=jest.alt.config.js",
            "jest \"--config\" jest.alt.config.js",
            "jest --setupFilesAfterEnv ./extra-setup.js",
            "jest --rootDir .",
            "jest --roots . ../shared",
            "jest test/a.test.js",
            "jest --coverage",
            "jest --unknownFlag",
            "NODE_OPTIONS=--require=./pre.js jest",
            "TS_NODE_PROJECT=tsconfig.test.json DEBUG=1 jest",
            "tsc --noEmit && jest --coverage",
            "echo checked && jest",
        ]
        .into_iter()
        .map(|script| (script, jest))
        .collect();
        let (dir, names) = packages_of(&scripts);
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        for (((script, _), name), runs) in scripts.iter().zip(&names).zip(runs(dir.path(), &names))
        {
            assert_eq!(runs, some(name, "jest"), "{script}");
        }
    }

    /// A binary of a workspace package that starts only the runner, with
    /// options of its own, a configuration it names and a module it
    /// preloads: the script has the run of the package.
    #[test]
    fn a_binary_with_words_of_its_own() {
        let dir = repository(&[
            ("a", "repo build", VITEST),
            ("b", "repo test --type=unit --service", VITEST),
            ("c", "configured --type=unit --service", VITEST),
            ("d", "preloading", VITEST),
            ("e", "vitest-wrap --run test/a.test.ts", VITEST),
        ]);
        write(
            dir.path(),
            "packages/tools/package.json",
            "{\"name\":\"tools\",\"version\":\"1.0.0\",\"bin\":{\"repo\":\"bin/repo.js\",\"\
             configured\":\"bin/configured.js\",\"preloading\":\"bin/preloading.js\",\"\
             vitest-wrap\":\"bin/vitest-wrap.js\"}}\n",
        );
        let spawn = "#!/usr/bin/env node\nconst { spawnSync } = require(\"node:child_process\");\n";
        write(
            dir.path(),
            "packages/tools/bin/repo.js",
            &format!(
                "{spawn}const [command, ...rest] = process.argv.slice(2);\nconst program = \
                 command === \"test\" ? \"vitest\" : command === \"lint\" ? \"eslint\" : \
                 \"tsc\";\nprocess.exit(spawnSync(program, rest, {{ stdio: \"inherit\" \
                 }}).status);\n"
            ),
        );
        write(
            dir.path(),
            "packages/tools/bin/configured.js",
            &format!(
                "{spawn}process.exit(spawnSync(\"vitest\", [\"run\", \"--config\", \
                 \"vitest.ci.config.ts\"], {{ stdio: \"inherit\" }}).status);\n"
            ),
        );
        write(
            dir.path(),
            "packages/tools/bin/preloading.js",
            &format!(
                "{spawn}process.env.NODE_OPTIONS = \
                 `--require=${{__dirname}}/pre.js`;\nprocess.exit(spawnSync(\"vitest\", \
                 [\"run\"], {{ stdio: \"inherit\" }}).status);\n"
            ),
        );
        let runs = runs(dir.path(), &["a", "b", "c", "d", "e"]);
        assert_eq!(runs[2], some("c", "vitest"));
        assert_eq!(runs[3], some("d", "vitest"));
        // A binary that is handed a word of its own can pick its program by
        // it, or forward it to the runner as a filter: its `build` gets no
        // document, and neither does its `test`.
        assert_eq!((&runs[0], &runs[1], &runs[4]), (&None, &None, &None));
    }

    #[test]
    fn the_scripts_that_hand_a_binary_a_word() {
        let binaries: BTreeSet<String> = ["repo".to_owned(), "vitest-wrap".to_owned()].into();
        for text in [
            "repo build",
            "repo run build",
            "repo --ci run",
            "vitest-wrap run test/a.test.ts",
            "repo test --ci",
            "repo --ci test",
            "CI=1 repo test",
            "tsc --noEmit && repo test",
            "vitest-wrap --run test/a.test.ts",
        ] {
            assert!(hands_a_binary_a_word(text, &binaries), "{text}");
        }
        for text in [
            "repo",
            "vitest-wrap run",
            "vitest-wrap run --coverage",
            "repo --ci --type=unit",
            "vitest-wrap --run",
            "tsc --noEmit && vitest-wrap --run",
            "vitest-wrap --run && echo done",
            "vitest run test/a.test.ts",
            "jest build",
        ] {
            assert!(!hands_a_binary_a_word(text, &binaries), "{text}");
        }
    }

    #[test]
    fn the_scripts_that_are_analyzed() {
        let binaries: BTreeSet<String> = ["vt".to_owned(), "check".to_owned()].into();
        let asked = std::cell::Cell::new(0);
        let lookup = || {
            asked.set(asked.get() + 1);
            &binaries
        };
        for script in [
            "CI=1 jest --ci",
            "pnpm exec vitest run",
            "tsc --noEmit && jest --silent",
            "./node_modules/.bin/jest",
            "node node_modules/jest/bin/jest.js",
            "NODE_OPTIONS=--require=./pre.js jest",
        ] {
            assert!(may_start_a_runner(script, &lookup), "{script}");
        }
        // A runner by its name asks for no binaries.
        assert_eq!(asked.get(), 0);
        for script in ["vt --run", "tsc --noEmit && check", "vt build --type=unit"] {
            assert!(may_start_a_runner(script, &lookup), "{script}");
        }
        for script in [
            "",
            "tsc -p .",
            "eslint .",
            "pnpm run test:unit",
            "node --test",
            "next build",
            "jester",
            "vt2 --run",
            "node scripts/jest-report.mjs",
        ] {
            assert!(!may_start_a_runner(script, &lookup), "{script}");
        }
        for (script, framework) in [
            ("jest", Some("jest")),
            ("jest --config jest.alt.config.js --coverage", Some("jest")),
            ("vitest run --reporter=dot", Some("vitest")),
            ("vitest", Some("vitest")),
            ("jest && eslint .", None),
            ("jest $FLAGS", None),
            ("CI=1 jest", None),
            ("jester", None),
            ("", None),
        ] {
            assert_eq!(starts_with_the_runner(script), framework, "{script}");
        }
    }

    /// A script that starts with the runner's name is not analyzed: what is
    /// said of it is what the analysis says.
    #[test]
    fn a_script_that_starts_with_the_runner_is_the_run_the_task_model_finds() {
        let scripts: Vec<(&str, Files<'_>)> = vec![
            ("jest", JEST),
            ("jest --ci --maxWorkers=2 --reporters default", JEST),
            ("jest --coverage", JEST),
            ("vitest run --reporter=dot", VITEST),
            ("vitest", VITEST),
        ];
        let (dir, names) = packages_of(&scripts);
        let root = fs::canonicalize(dir.path()).unwrap();
        let members: Vec<String> = names
            .iter()
            .map(|name| format!("packages/{name}"))
            .collect();
        let workspace = Workspace::from_roots(&root, &members);
        for ((script, _), member) in scripts.iter().zip(&members) {
            let framework = starts_with_the_runner(script).unwrap();
            let analyzed: Vec<(String, Vec<String>)> = analyze(&workspace, member)
                .into_iter()
                .map(|(name, frameworks, _)| (name, frameworks))
                .collect();
            assert_eq!(
                analyzed,
                [("test".to_owned(), vec![framework.to_owned()])],
                "{script}"
            );
        }
    }

    #[test]
    fn the_binaries_of_the_workspace() {
        let dir = repository(&[]);
        let root = dir.path();
        write(
            root,
            "packages/single/package.json",
            "{\"name\":\"@acme/single\",\"bin\":\"cli.js\"}\n",
        );
        write(root, "packages/none/package.json", "{\"name\":\"none\"}\n");
        let members = [
            "packages/tools",
            "packages/single",
            "packages/none",
            "packages/gone",
        ]
        .map(str::to_owned);
        let names: Vec<String> = workspace_binaries(root, &members).into_iter().collect();
        assert_eq!(names, ["jest-wrap", "single", "vitest-wrap"]);
    }

    /// The reading of the run of jest in `packages/math` with `config` as
    /// its configuration file and `script` as its `test` script.
    fn reading(config: &str, script: &str, files: Files<'_>) -> RunReading {
        let mut all = vec![("jest.config.js", config)];
        all.extend_from_slice(files);
        let dir = repository(&[("math", script, &all)]);
        run_reading(
            dir.path(),
            "packages/math",
            &RunnerRun {
                framework: "jest".to_owned(),
                config: "packages/math/jest.config.js".to_owned(),
            },
            script,
            &[],
        )
    }

    fn owned(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    const SUPPORT: Files<'static> = &[
        ("support/setup.js", "global.SETUP = true;\n"),
        ("support/env.js", "module.exports = class {};\n"),
        ("support/serializer.js", "module.exports = {};\n"),
        ("src/index.js", "module.exports = 1;\n"),
        ("pre.js", "process.env.PRE = \"1\";\n"),
    ];

    #[test]
    fn the_reading_lists_what_the_configuration_names() {
        let read = reading(
            "const { withTurboTrace } = require(\"@turbo/trace/jest\");\nmodule.exports = \
             withTurboTrace({ setupFiles: [\"<rootDir>/support/setup.js\"], testEnvironment: \
             \"./support/env.js\", snapshotSerializers: [\"<rootDir>/support/serializer.js\"], \
             moduleNameMapper: { \"^@/(.*)$\": \"<rootDir>/src/$1\" } });\n",
            "jest",
            SUPPORT,
        );
        assert_eq!(
            read,
            RunReading {
                inputs: owned(&[
                    "packages/math/jest.config.js",
                    "packages/math/support/env.js",
                    "packages/math/support/serializer.js",
                    "packages/math/support/setup.js",
                ]),
                directories: owned(&["packages/math", "packages/math/src"]),
                preloads: Vec::new(),
            }
        );
    }

    /// A configuration built through the factory of `next/jest`, with the
    /// framework's transformer replaced by a file of the repository that is
    /// handed the framework's options: the file is an input of the run.
    #[test]
    fn the_reading_lists_a_transformer_of_the_repository_behind_a_framework_factory() {
        let start = "const nextJest = require(\"next/jest\");\nconst { withTurboTrace } = \
                     require(\"@turbo/trace/jest\");\nconst createJestConfig = nextJest({ dir: \
                     \"./\" });\nconst custom = { testEnvironment: \"jsdom\", setupFilesAfterEnv: \
                     [\"<rootDir>/support/setup.js\"] };\n";
        let files: Files<'_> = &[
            ("support/setup.js", "global.SETUP = true;\n"),
            (
                "tools/jest-transformer.js",
                "const inner = require(\"next/dist/build/swc/jest-transformer\");\nmodule.exports \
                 = { createTransformer: (options) => inner.createTransformer(options) };\n",
            ),
        ];
        for body in
            [
                // The options of the framework's entry, under a pattern of its own.
                "module.exports = withTurboTrace(async () => {\n  const config = await \
                 createJestConfig(custom)();\n  const [, options] = \
                 Object.values(config.transform)[0];\n  return { ...config, transform: { \
                 \"^.+\\\\.(t|j)sx?$\": [\"<rootDir>/tools/jest-transformer.js\", options] } \
                 };\n});\n",
                // Every entry of the framework rewritten.
                "module.exports = async () => {\n  const config = await \
                 createJestConfig(custom)();\n  return withTurboTrace({ ...config, transform: \
                 Object.fromEntries(Object.entries(config.transform).map(([pattern, entry]) => \
                 [pattern, [require.resolve(\"./tools/jest-transformer.js\"), entry[1]]])) \
                 });\n};\n",
                // The custom configuration names it, and the factory keeps it.
                "module.exports = withTurboTrace(createJestConfig({ ...custom, transform: { \
                 \"^.+\\\\.(t|j)sx?$\": [\"<rootDir>/tools/jest-transformer.js\", { pagesDir: \
                 __dirname + \"/pages\" }] } }));\n",
            ]
        {
            let read = reading(&format!("{start}{body}"), "jest", files);
            assert_eq!(
                read.inputs,
                owned(&[
                    "packages/math/jest.config.js",
                    "packages/math/support/setup.js",
                    "packages/math/tools/jest-transformer.js",
                ]),
                "{body}"
            );
        }
    }

    /// A binary of a workspace package that starts the runner with a
    /// reporter of its own package: the binary's source and the files it
    /// names by a path are inputs of the run. A file whose path the binary
    /// computes otherwise is not.
    #[test]
    fn the_reading_lists_the_files_of_the_binary_that_starts_the_runner() {
        let dir = repository(&[("math", "jest-report --ci", JEST)]);
        let root = fs::canonicalize(dir.path()).unwrap();
        write(
            &root,
            "packages/reporting/package.json",
            "{\"name\":\"reporting\",\"version\":\"1.0.0\",\"bin\":{\"jest-report\":\"bin/\
             jest-report.js\"}}\n",
        );
        write(
            &root,
            "packages/reporting/bin/jest-report.js",
            "#!/usr/bin/env node\nconst { spawnSync } = require(\"node:child_process\");\nconst \
             path = require(\"node:path\");\nconst { flags } = \
             require(\"../src/flags.js\");\nconst reporter = path.join(__dirname, \"..\", \
             \"reporters\", \"summary.js\");\nconst other = path.join(__dirname, \"..\", \
             \"reporters\", process.env.REPORTER ?? \"none\");\nconst result = \
             spawnSync(\"jest\", [`--reporters=${reporter}`, `--reporters=${other}`, ...flags, \
             ...process.argv.slice(2)], { stdio: \"inherit\" });\nprocess.exit(result.status ?? \
             1);\n",
        );
        write(
            &root,
            "packages/reporting/src/flags.js",
            "module.exports = { flags: [] };\n",
        );
        write(
            &root,
            "packages/reporting/reporters/summary.js",
            "const { format } = require(\"./format.js\");\nmodule.exports = class {};\n",
        );
        write(
            &root,
            "packages/reporting/reporters/format.js",
            "module.exports = {};\n",
        );
        write(
            &root,
            "packages/reporting/reporters/computed.js",
            "module.exports = class {};\n",
        );
        let members = vec!["packages/math".to_owned(), "packages/reporting".to_owned()];
        let text = "jest-report --ci";
        let scripts = [Script {
            dir: "packages/math",
            name: "test",
            text,
        }];
        let runs = selection_runs_in(&root, &members, &scripts, &|| true)
            .remove(0)
            .expect("the script starts jest");
        let read = run_reading(
            &root,
            "packages/math",
            &runs.runs[0],
            text,
            &runs.definition,
        );
        assert_eq!(
            read.inputs,
            owned(&[
                "packages/math/jest.config.js",
                "packages/reporting/bin/jest-report.js",
                "packages/reporting/reporters/format.js",
                "packages/reporting/reporters/summary.js",
                "packages/reporting/src/flags.js",
            ])
        );
    }

    /// `require.resolve("<package>")` as the target of an alias: the entry of
    /// a package of the workspace, also when nothing built it yet.
    #[test]
    fn the_reading_lists_the_entry_of_a_workspace_package_that_an_alias_names() {
        let config = "const { withTurboTrace } = require(\"@turbo/trace/jest\");\nmodule.exports \
                      = withTurboTrace({ moduleNameMapper: { \"^ui$\": require.resolve(\"ui\"), \
                      \"^kit$\": require.resolve(\"@repo/kit\"), \"^lib$\": \
                      require.resolve(\"installed\") } });\n";
        let dir = repository(&[("math", "jest", &[("jest.config.js", config)])]);
        let root = dir.path();
        // Build output that is not there, named by `main`.
        write(
            root,
            "packages/ui/package.json",
            "{ \"name\": \"ui\", \"main\": \"./dist/cjs/index.js\" }",
        );
        // `exports` with conditions, in their order: what `require` takes.
        write(
            root,
            "packages/kit/package.json",
            "{ \"name\": \"@repo/kit\", \"exports\": { \".\": { \"types\": \"./dist/index.d.ts\", \
             \"import\": \"./dist/index.mjs\", \"require\": \"./dist/index.cjs\", \"default\": \
             \"./dist/index.js\" } } }",
        );
        write(root, "packages/kit/dist/index.cjs", "");
        // An installed package is no file of the repository.
        write(
            root,
            "node_modules/installed/package.json",
            "{ \"name\": \"installed\", \"main\": \"index.js\" }",
        );
        fs::create_dir_all(root.join("node_modules/@repo")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("packages/ui"), root.join("node_modules/ui"))
                .unwrap();
            std::os::unix::fs::symlink(
                root.join("packages/kit"),
                root.join("node_modules/@repo/kit"),
            )
            .unwrap();
            let read = run_reading(
                root,
                "packages/math",
                &RunnerRun {
                    framework: "jest".to_owned(),
                    config: "packages/math/jest.config.js".to_owned(),
                },
                "jest",
                &[],
            );
            assert_eq!(
                read.inputs,
                owned(&[
                    "packages/kit/dist/index.cjs",
                    "packages/math/jest.config.js",
                    "packages/ui/dist/cjs/index.js",
                ])
            );
        }
    }

    #[test]
    fn the_conditions_of_the_repository_are_those_its_manifests_name() {
        let dir = repository(&[("math", "jest", &[])]);
        let root = dir.path();
        write(
            root,
            "packages/cond/package.json",
            "{ \"name\": \"cond\", \"exports\": { \".\": { \"browser\": \"./b.js\", \"default\": \
             \"./d.js\" }, \"./sub\": [{ \"special\": { \"import\": \"./s.mjs\" } }, \"./x.js\"] \
             }, \"imports\": { \"#in\": { \"node\": \"./n.js\" } } }",
        );
        let (read, named) = repository_conditions(
            root,
            &["packages/math".to_owned(), "packages/cond".to_owned()],
        );
        assert_eq!(read, owned(&["node", "import", "require", "default"]));
        assert_eq!(
            named,
            owned(&["browser", "default", "import", "node", "special"])
        );
    }

    /// A path that a required file joins from the parts of an array.
    #[test]
    fn the_reading_follows_a_path_joined_from_a_spread_array() {
        let read = reading(
            "const { withTurboTrace } = require(\"@turbo/trace/jest\");\nconst base = \
             require(\"./config/base.js\");\nmodule.exports = withTurboTrace({ ...base });\n",
            "jest",
            &[
                (
                    "config/base.js",
                    "const path = require(\"node:path\");\nconst dir = [\"..\", \
                     \"support\"];\nmodule.exports = { setupFiles: [path.join(__dirname, ...dir, \
                     \"setup.js\")] };\n",
                ),
                ("support/setup.js", "global.SETUP = true;\n"),
            ],
        );
        assert_eq!(
            read.inputs,
            owned(&[
                "packages/math/config/base.js",
                "packages/math/jest.config.js",
                "packages/math/support/setup.js",
            ])
        );
    }

    #[test]
    fn the_reading_lists_the_files_of_the_command() {
        let read = reading(
            JEST_PLUGIN,
            "NODE_OPTIONS=--require=./pre.js jest --setupFilesAfterEnv ./support/setup.js",
            SUPPORT,
        );
        assert_eq!(
            read.inputs,
            owned(&[
                "packages/math/jest.config.js",
                "packages/math/pre.js",
                "packages/math/support/setup.js",
            ])
        );
        assert_eq!(read.preloads, owned(&["packages/math/pre.js"]));
        // A module that is preloaded as a package is not a file to list.
        let read = reading(JEST_PLUGIN, "NODE_OPTIONS=--require=observe jest", SUPPORT);
        assert_eq!(read.preloads, Vec::<String>::new());
    }

    /// What the reading misses is not listed, and that is what makes the
    /// plugin keep every test: a directory of modules that the graph does not
    /// resolve through.
    #[test]
    fn the_reading_does_not_list_what_the_graph_does_not_follow() {
        let read = reading(
            "const { withTurboTrace } = require(\"@turbo/trace/jest\");\nmodule.exports = \
             withTurboTrace({ modulePaths: [\"<rootDir>/support\"], moduleDirectories: \
             [\"node_modules\", \"src\"] });\n",
            "jest",
            SUPPORT,
        );
        assert_eq!(read.inputs, owned(&["packages/math/jest.config.js"]));
        assert_eq!(read.directories, owned(&["packages/math"]));
    }

    #[test]
    fn a_path_of_a_template_is_the_directory_in_front_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "src/a.js", "");
        assert_eq!(named_path("src/$1", root), Some(root.join("src")));
        assert_eq!(named_path("src/a.js", root), Some(root.join("src/a.js")));
        assert_eq!(named_path("src/(.*)/x", root), Some(root.join("src")));
        assert_eq!(named_path("$1", root), None);
        assert_eq!(named_path("other/$1", root), None);
        assert_eq!(named_path("identity-obj-proxy", root), None);
    }
}
