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
//! task that reads none: so a binary that starts other tools besides the
//! runner is left alone ([`started_here`]).
//!
//! No graph is read or built. Nothing is read for a script whose text names
//! neither a runner nor a binary of a workspace package (a `build`, a
//! `lint`), and no script is analyzed in a package whose own configuration
//! does not load the plugin. Of the others, a script whose text starts with
//! the runner's name is such a run as it is; a script that names the runner
//! elsewhere, or a binary of a workspace package, is analyzed as the graph
//! store analyzes a package ([`may_start_a_runner`]).

use std::{collections::BTreeSet, path::Path, sync::OnceLock};

use rayon::prelude::*;
use turborepo_trace_frameworks::selectionplugin;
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
type PackageRuns<'a> = (&'a str, Vec<(String, Vec<String>)>);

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
            None => may_start_a_runner(script.text, &binaries).then_some((i, None)),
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
            Some(framework) => out[i] = script_runs(runs, &[framework.to_owned()]),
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
            .and_then(|(_, runs)| runs.iter().find(|(name, _)| name == script.name))
            .map(|(_, frameworks)| frameworks.as_slice());
        out[i] = started
            .zip(modelled(script.dir))
            .and_then(|(started, runs)| script_runs(runs, started));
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
fn script_runs(modelled: &[RunnerRun], started: &[String]) -> Option<ScriptRuns> {
    let runs: Vec<RunnerRun> = modelled
        .iter()
        .filter(|run| started.contains(&run.framework))
        .cloned()
        .collect();
    (!runs.is_empty()).then_some(ScriptRuns { runs })
}

/// The frameworks that the scripts of the package in `dir` (empty: the root)
/// start in the package's own directory, by the task model: its scripts
/// analyzed as the graph store analyzes them.
fn analyze(workspace: &Workspace, dir: &str) -> Vec<(String, Vec<String>)> {
    let rel = if dir.is_empty() { "." } else { dir };
    let Some(package) = workspace.packages.iter().find(|package| package.rel == rel) else {
        return Vec::new();
    };
    turborepo_trace_tasks::analyze_package(workspace, package, &Options::default())
        .iter()
        .filter_map(|task| match &task.id {
            TaskId::Script { package: of, name } if of == rel => {
                Some((name.clone(), started_here(task, &package.dir)))
            }
            _ => None,
        })
        .collect()
}

/// The frameworks with a plugin that `task` starts in `package_dir`.
///
/// None for a script that goes through a binary of a workspace package
/// which starts another tool too (a `repo` binary with `build`, `lint` and
/// `test` subcommands): the task model says what such a binary can start,
/// not what it starts for these words, and a `build` script that is handed
/// a document gets another hash for nothing. This costs narrowing, never a
/// test.
fn started_here(task: &Task, package_dir: &Path) -> Vec<String> {
    if !wrapped_tools(task).all(|tool| selectionplugin::module_of(tool).is_some()) {
        return Vec::new();
    }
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

/// The tools that the binaries of workspace packages in the task's commands
/// start, as the recognizer of such a binary reports each of them (`` `x`
/// runs `tsc` (inferred from ...) ``).
fn wrapped_tools(task: &Task) -> impl Iterator<Item = &str> {
    task.spec.uncertainties.iter().filter_map(|uncertainty| {
        let (_, rest) = uncertainty.detail.split_once("` runs `")?;
        let (tool, rest) = rest.split_once('`')?;
        rest.starts_with(" (inferred from ").then_some(tool)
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
        selection_runs_in(&root, &members, &scripts, &|| true)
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
        assert_eq!(runs(dir.path(), &["a"]), [None]);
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
            ("c", "configured --type=unit --service run", VITEST),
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
        assert_eq!(runs[4], some("e", "vitest"));
        // A binary that picks its program by a subcommand starts other
        // tools too: its `build` gets no document, and neither does its
        // `test`.
        assert_eq!((&runs[0], &runs[1]), (&None, &None));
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
            assert_eq!(
                analyze(&workspace, member),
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
}
