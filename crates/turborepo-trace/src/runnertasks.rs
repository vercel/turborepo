//! Which package scripts start a test runner that applies a selection
//! itself.
//!
//! A caller that hands tasks the selection of `affected` (the document of
//! `--for-runners`, named by `TURBO_TRACE_SELECTION`) asks here which tasks
//! would read it. The answer comes from the task model of the graph
//! (`turborepo_trace_tasks`): what the commands of a script start, through
//! package managers, `npx`, `cross-env` and the binaries of workspace
//! packages that wrap a runner or forward to one. So a script `vitest-wrap
//! --run`, where `vitest-wrap` is the `bin` of a workspace package that
//! spawns `pnpm exec vitest`, is a run of vitest in the script's package.
//!
//! A script is one of these ([`ScriptRuns`]) when
//!
//! - everything it is known to start is a run of jest or vitest in its own
//!   package (no other task, no runner the trace lists no tests of, no launch
//!   it cannot map), and
//! - the configuration of one of these runs loads the plugin of `@turbo/trace`
//!   (`turborepo_trace_frameworks::selectionplugin`).
//!
//! [`ScriptRuns::only_tests`] says more: the script is one command, that
//! command is the runner or a workspace binary around it, and nothing in the
//! command makes the runner do something besides running tests. Only then is
//! not starting the task the same as starting it with no test file selected.
//!
//! No graph is read or built: the scripts of the packages asked for are
//! analyzed, as the graph store analyzes them for a package.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use turborepo_trace_frameworks::selectionplugin;
use turborepo_trace_tasks::{
    Options, Task,
    registry::Recognition,
    sources::Workspace,
    spec::{TaskId, TestRun},
};

use crate::api::Repo;

/// The runs of a script whose runner applies a selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptRuns {
    /// The frameworks of the script's runs (`jest`, `vitest`), sorted.
    pub frameworks: Vec<String>,
    /// Whether the script does nothing but run these tests: see the module
    /// docs.
    pub only_tests: bool,
}

/// For each script of `scripts` (the directory of its package relative to
/// the repository root, `/`-separated and empty for the root; and its name):
/// its runs, when it starts a test runner that applies a selection. `None`
/// for every other script, and for every script off Unix.
pub fn selection_runs(repo: &Repo<'_>, scripts: &[(String, String)]) -> Vec<Option<ScriptRuns>> {
    if crate::api::supported().is_err() || scripts.is_empty() {
        return vec![None; scripts.len()];
    }
    let root = repo.root.as_std_path();
    let workspace = Workspace::from_roots(root, crate::adapter::member_dirs(repo.packages));
    // The tasks of a package, analyzed once.
    let mut analyzed: BTreeMap<String, Vec<Task>> = BTreeMap::new();
    scripts
        .iter()
        .map(|(dir, name)| {
            let rel = if dir.is_empty() { "." } else { dir.as_str() };
            let package = workspace.packages.iter().find(|p| p.rel == rel)?;
            let tasks = analyzed.entry(rel.to_owned()).or_insert_with(|| {
                turborepo_trace_tasks::analyze_package(&workspace, package, &Options::default())
            });
            let task = tasks.iter().find(|task| {
                matches!(&task.id, TaskId::Script { package, name: script }
                    if package == rel && script == name)
            })?;
            script_runs(task, &package.dir)
        })
        .collect()
}

/// The recognizers of a command that is a test runner with a plugin, or a
/// binary of a workspace package around one.
const RUNNERS: &[&str] = &["jest", "vitest", "bin-wrapper", "bin-forward"];

/// Characters that make a script more than one command of plain words.
const SHELL_SYNTAX: [char; 12] = ['$', '`', '(', ')', '<', '>', '&', '|', ';', '\n', '{', '}'];

/// Arguments with which a runner does something besides running tests
/// (prints, clears a cache, writes a coverage report, keeps running).
const MORE_THAN_TESTS: &[&str] = &[
    "--showConfig",
    "--listTests",
    "--clearCache",
    "--init",
    "--version",
    "--help",
    "--coverage",
    "--collectCoverage",
    "--watch",
    "--watchAll",
    "--ui",
    "bench",
    "typecheck",
    "list",
    "related",
    "init",
];

fn script_runs(task: &Task, package_dir: &Path) -> Option<ScriptRuns> {
    let mut runs: Vec<(&str, &Path)> = Vec::new();
    for run in &task.spec.runs {
        match run {
            TestRun::Tests { framework, dir }
                if selectionplugin::module_of(framework).is_some()
                    && same_directory(dir, package_dir) =>
            {
                runs.push((framework.as_str(), dir.as_path()));
            }
            // Another task, another runner, another directory, a launch that
            // cannot be mapped: not a script this narrows.
            _ => return None,
        }
    }
    let line = match task.lines.as_slice() {
        [line] => line.as_str(),
        _ => return None,
    };
    let named = named_config(line, package_dir);
    let loads = |framework: &str, dir: &Path| {
        named
            .clone()
            .or_else(|| selectionplugin::config_in_dir(framework, dir))
            .is_some_and(|config| selectionplugin::loaded_by(framework, &config))
    };
    if !runs.iter().any(|(framework, dir)| loads(framework, dir)) {
        return None;
    }
    let mut frameworks: Vec<String> = runs.iter().map(|(f, _)| (*f).to_owned()).collect();
    frameworks.sort();
    frameworks.dedup();
    let only_tests = !line.contains(SHELL_SYNTAX)
        && matches!(task.commands.as_slice(), [command]
            if command.recognition != Recognition::Unknown
                && command.recognizer.is_some_and(|r| RUNNERS.contains(&r)))
        && wrapped_tools(task).all(|tool| selectionplugin::module_of(tool).is_some())
        && !line
            .split_whitespace()
            .any(|word| MORE_THAN_TESTS.contains(&word.split('=').next().unwrap_or(word)));
    Some(ScriptRuns {
        frameworks,
        only_tests,
    })
}

/// Whether two paths name one directory, also through a link on the way.
fn same_directory(a: &Path, b: &Path) -> bool {
    a == b
        || matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

/// The tools that the binaries of workspace packages in the task's commands
/// start, as the recognizer of such a binary reports each of them (`` `x`
/// runs `tsc` (inferred from ...) ``). A binary that starts `tsc` and then
/// the runner does more than run the tests.
fn wrapped_tools(task: &Task) -> impl Iterator<Item = &str> {
    task.spec.uncertainties.iter().filter_map(|uncertainty| {
        let (_, rest) = uncertainty.detail.split_once("` runs `")?;
        let (tool, rest) = rest.split_once('`')?;
        rest.starts_with(" (inferred from ").then_some(tool)
    })
}

/// The configuration file the command names (`--config x`, `--config=x`, `-c
/// x`), when it is a file.
fn named_config(line: &str, package_dir: &Path) -> Option<PathBuf> {
    let mut words = line.split_whitespace();
    let mut named = None;
    while let Some(word) = words.next() {
        if let Some(path) = word.strip_prefix("--config=") {
            named = Some(path);
        } else if matches!(word, "--config" | "-c") {
            named = words.next();
        }
    }
    let path = turborepo_trace_core::fs::normalize(&package_dir.join(named?));
    path.is_file().then_some(path)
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

    fn runs(root: &Path, names: &[&str]) -> Vec<Option<ScriptRuns>> {
        let root = fs::canonicalize(root).unwrap();
        let members: Vec<String> = fs::read_dir(root.join("packages"))
            .unwrap()
            .map(|entry| format!("packages/{}", entry.unwrap().file_name().to_string_lossy()))
            .collect();
        let workspace = Workspace::from_roots(&root, members);
        names
            .iter()
            .map(|name| {
                let rel = format!("packages/{name}");
                let package = workspace.packages.iter().find(|p| p.rel == rel).unwrap();
                let tasks = turborepo_trace_tasks::analyze_package(
                    &workspace,
                    package,
                    &Options::default(),
                );
                let task = tasks
                    .iter()
                    .find(|task| task.name == "test")
                    .unwrap_or_else(|| panic!("no test task in {name}"));
                let result = script_runs(task, &package.dir);
                eprintln!(
                    "{name}: lines {:?} commands {:?} runs {:?} -> {result:?}",
                    task.lines, task.commands, task.spec.runs
                );
                result
            })
            .collect()
    }

    fn some(framework: &str, only_tests: bool) -> Option<ScriptRuns> {
        Some(ScriptRuns {
            frameworks: vec![framework.to_owned()],
            only_tests,
        })
    }

    #[test]
    fn the_runner_started_directly() {
        let jest: &[(&str, &str)] = &[("jest.config.js", JEST_PLUGIN)];
        let vitest: &[(&str, &str)] = &[("vitest.config.ts", VITEST_PLUGIN)];
        let dir = repository(&[
            ("a", "jest", jest),
            ("b", "jest --ci --maxWorkers=2", jest),
            ("c", "vitest run", vitest),
            ("d", "CI=1 jest", jest),
            ("e", "pnpm exec vitest run", vitest),
            ("f", "cross-env NODE_ENV=test jest", jest),
        ]);
        assert_eq!(
            runs(dir.path(), &["a", "b", "c", "d", "e", "f"]),
            [
                some("jest", true),
                some("jest", true),
                some("vitest", true),
                some("jest", true),
                some("vitest", true),
                some("jest", true),
            ]
        );
    }

    #[test]
    fn the_runner_started_through_a_binary_of_a_workspace_package() {
        let jest: &[(&str, &str)] = &[("jest.config.js", JEST_PLUGIN)];
        let vitest: &[(&str, &str)] = &[("vitest.config.ts", VITEST_PLUGIN)];
        let dir = repository(&[
            ("a", "vitest-wrap --run", vitest),
            ("b", "jest-wrap", jest),
            ("c", "tsc --noEmit && vitest-wrap --run", vitest),
        ]);
        assert_eq!(
            runs(dir.path(), &["a", "b", "c"]),
            [
                some("vitest", true),
                some("jest", true),
                some("vitest", false)
            ]
        );
    }

    #[test]
    fn a_binary_that_starts_more_than_the_runner() {
        let vitest: &[(&str, &str)] = &[("vitest.config.ts", VITEST_PLUGIN)];
        let dir = repository(&[("a", "check-wrap", vitest)]);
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
        assert_eq!(runs(dir.path(), &["a"]), [some("vitest", false)]);
    }

    #[test]
    fn a_script_that_does_more_than_run_the_tests() {
        let jest: &[(&str, &str)] = &[("jest.config.js", JEST_PLUGIN)];
        let vitest: &[(&str, &str)] = &[("vitest.config.ts", VITEST_PLUGIN)];
        let dir = repository(&[
            ("a", "tsc --noEmit && jest", jest),
            ("b", "jest --coverage", jest),
            ("c", "vitest run --coverage", vitest),
            ("d", "echo checked && jest", jest),
            ("e", "jest > out.txt", jest),
        ]);
        assert_eq!(
            runs(dir.path(), &["a", "b", "c", "d", "e"]),
            [
                some("jest", false),
                some("jest", false),
                some("vitest", false),
                some("jest", false),
                some("jest", false),
            ]
        );
    }

    #[test]
    fn a_script_whose_runner_reads_no_selection() {
        let jest: &[(&str, &str)] = &[("jest.config.js", JEST_PLUGIN)];
        let dir = repository(&[
            // No plugin; no configuration file at all.
            ("a", "vitest run", &[("vitest.config.ts", VITEST_PLAIN)]),
            ("b", "vitest run", &[]),
            ("c", "jest", &[]),
            // No test runner, another runner, another task.
            ("d", "tsc --noEmit", jest),
            ("e", "node --test", jest),
            ("f", "pnpm run test:unit", jest),
            // The plugin of another runner.
            ("g", "vitest run", jest),
        ]);
        assert_eq!(
            runs(dir.path(), &["a", "b", "c", "d", "e", "f", "g"]),
            [None, None, None, None, None, None, None]
        );
    }

    #[test]
    fn the_configuration_the_command_names() {
        let dir = repository(&[
            (
                "a",
                "jest --config jest.ci.config.js",
                &[
                    ("jest.config.js", "module.exports = {};\n"),
                    ("jest.ci.config.js", JEST_PLUGIN),
                ],
            ),
            (
                "b",
                "jest --config=jest.ci.config.js",
                &[
                    ("jest.config.js", JEST_PLUGIN),
                    ("jest.ci.config.js", "module.exports = {};\n"),
                ],
            ),
        ]);
        assert_eq!(runs(dir.path(), &["a", "b"]), [some("jest", true), None]);
    }
}
