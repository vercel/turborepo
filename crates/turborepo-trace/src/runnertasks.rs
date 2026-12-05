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
//!   it cannot map),
//! - the configuration of one of these runs loads the plugin of `@turbo/trace`
//!   (`turborepo_trace_frameworks::selectionplugin`), and
//! - the script names no configuration but the one the runner finds in the
//!   package by itself: that one is the configuration the trace reads the
//!   package's tests with.
//!
//! No graph is read or built. Only the scripts that can start a runner are
//! analyzed, as the graph store analyzes them for a package: a script whose
//! text names `jest` or `vitest`, or a binary of a workspace package
//! ([`may_start_runner`]). For a run without such a script nothing is read
//! but, at most, the manifests of the workspace's packages for their
//! binaries.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use rayon::prelude::*;
use turborepo_trace_frameworks::selectionplugin;
use turborepo_trace_tasks::{
    Options, Task,
    sources::{Workspace, read_json},
    spec::{TaskId, TestRun},
};

use crate::api::Repo;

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

/// The runs of a script whose runner applies a selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptRuns {
    /// The frameworks of the script's runs (`jest`, `vitest`), sorted.
    pub frameworks: Vec<String>,
}

/// For each script of `scripts`: its runs, when it starts a test runner that
/// applies a selection. `None` for every other script, and for every script
/// off Unix.
pub fn selection_runs(repo: &Repo<'_>, scripts: &[Script<'_>]) -> Vec<Option<ScriptRuns>> {
    if crate::api::supported().is_err() {
        return vec![None; scripts.len()];
    }
    selection_runs_in(
        repo.root.as_std_path(),
        crate::adapter::member_dirs(repo.packages),
        scripts,
    )
}

/// The directory of a package, and the runs of its scripts by name.
type PackageRuns<'a> = (&'a str, Vec<(String, Option<ScriptRuns>)>);

fn selection_runs_in(
    root: &Path,
    members: &[String],
    scripts: &[Script<'_>],
) -> Vec<Option<ScriptRuns>> {
    // The binaries of the workspace's packages, read when a script names
    // neither runner.
    let binaries = OnceLock::new();
    let binaries = || binaries.get_or_init(|| workspace_binaries(root, members));
    let candidates: Vec<usize> = (0..scripts.len())
        .filter(|&i| may_start_runner(scripts[i].text, &binaries))
        .collect();
    let mut out = vec![None; scripts.len()];
    if candidates.is_empty() {
        return out;
    }
    let workspace = Workspace::from_roots_with(root, members, &|manifest| read_json(manifest));
    // One analysis per package, on several threads.
    let mut dirs: Vec<&str> = candidates.iter().map(|&i| scripts[i].dir).collect();
    dirs.sort_unstable();
    dirs.dedup();
    let analyzed: Vec<PackageRuns<'_>> = dirs
        .par_iter()
        .map(|dir| {
            let dir: &str = dir;
            let rel = if dir.is_empty() { "." } else { dir };
            let runs = workspace
                .packages
                .iter()
                .find(|package| package.rel == rel)
                .map(|package| {
                    turborepo_trace_tasks::analyze_package(&workspace, package, &Options::default())
                        .iter()
                        .filter_map(|task| match &task.id {
                            TaskId::Script { package: of, name } if of == rel => {
                                Some((name.clone(), script_runs(task, &package.dir)))
                            }
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            (dir, runs)
        })
        .collect();
    for i in candidates {
        let script = &scripts[i];
        out[i] = analyzed
            .iter()
            .find(|(dir, _)| *dir == script.dir)
            .and_then(|(_, runs)| runs.iter().find(|(name, _)| name == script.name))
            .and_then(|(_, runs)| runs.clone());
    }
    out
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

/// Whether the text of a script can start jest or vitest: a word of it is
/// the runner (also by a path, `node_modules/.bin/jest`), or a binary of a
/// workspace package, which can wrap one. Every other script starts no
/// runner that the task model would find in its own package, so it is not
/// analyzed: a script that runs another script, or another program.
fn may_start_runner<'b>(text: &str, binaries: &dyn Fn() -> &'b BTreeSet<String>) -> bool {
    let words = || {
        text.split(|c: char| c.is_whitespace() || "\"'`;&|()=".contains(c))
            .filter(|word| !word.is_empty())
    };
    // The runner by its name, in any part of a path
    // (`node_modules/jest/bin/jest.js`).
    let runner = |part: &str| {
        let name = part.split_once('.').map_or(part, |(name, _)| name);
        selectionplugin::module_of(name).is_some()
    };
    words().any(|word| word.split('/').any(runner))
        || words().any(|word| binaries().contains(word.rsplit('/').next().unwrap_or(word)))
}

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
        let found = selectionplugin::config_in_dir(framework, dir)?;
        // A configuration the command names is the one the runner reads. The
        // trace reads the package's tests with the one found in the package:
        // with another one, what it says of them is not about this run.
        match &named {
            Some(Some(named)) if !same_file(named, &found) => return None,
            Some(None) => return None,
            _ => {}
        }
        selectionplugin::loaded_by(framework, &found).then_some(())
    };
    if !runs
        .iter()
        .any(|(framework, dir)| loads(framework, dir).is_some())
    {
        return None;
    }
    let mut frameworks: Vec<String> = runs.iter().map(|(f, _)| (*f).to_owned()).collect();
    frameworks.sort();
    frameworks.dedup();
    Some(ScriptRuns { frameworks })
}

/// Whether two paths name one directory, also through a link on the way.
fn same_directory(a: &Path, b: &Path) -> bool {
    a == b
        || matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

fn same_file(a: &Path, b: &Path) -> bool {
    same_directory(a, b)
}

/// The configuration the command names (`--config x`, `--config=x`, `-c x`):
/// `None` when it names none, `Some(None)` when what it names is no file
/// (JSON text, a computed value).
fn named_config(line: &str, package_dir: &Path) -> Option<Option<PathBuf>> {
    let mut words = line.split_whitespace();
    let mut named = None;
    while let Some(word) = words.next() {
        if let Some(path) = word.strip_prefix("--config=") {
            named = Some(path);
        } else if matches!(word, "--config" | "-c") {
            named = Some(words.next().unwrap_or_default());
        }
    }
    let path = turborepo_trace_core::fs::normalize(&package_dir.join(named?));
    Some(path.is_file().then_some(path))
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
        selection_runs_in(&root, &members, &scripts)
    }

    fn some(framework: &str) -> Option<ScriptRuns> {
        Some(ScriptRuns {
            frameworks: vec![framework.to_owned()],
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
                some("jest"),
                some("jest"),
                some("vitest"),
                some("jest"),
                some("vitest"),
                some("jest"),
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
            [some("vitest"), some("jest"), some("vitest")]
        );
    }

    #[test]
    fn a_binary_that_starts_another_tool_too() {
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
        assert_eq!(runs(dir.path(), &["a"]), [some("vitest")]);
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
                some("jest"),
                some("jest"),
                some("vitest"),
                some("jest"),
                some("jest"),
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
        let plain = "module.exports = {};\n";
        let dir = repository(&[
            // The one the runner finds by itself.
            (
                "a",
                "jest --config jest.config.js",
                &[("jest.config.js", JEST_PLUGIN)],
            ),
            (
                "b",
                "jest --config=./jest.config.js",
                &[("jest.config.js", JEST_PLUGIN)],
            ),
            // Another one, with the plugin or without: the trace reads the
            // package's tests with `jest.config.js`.
            (
                "c",
                "jest --config jest.ci.config.js",
                &[
                    ("jest.config.js", plain),
                    ("jest.ci.config.js", JEST_PLUGIN),
                ],
            ),
            (
                "d",
                "jest -c jest.ci.config.js",
                &[
                    ("jest.config.js", JEST_PLUGIN),
                    ("jest.ci.config.js", plain),
                ],
            ),
            // No file.
            (
                "e",
                "jest --config {\"testMatch\":[\"**/*.js\"]}",
                &[("jest.config.js", JEST_PLUGIN)],
            ),
            ("f", "jest --config", &[("jest.config.js", JEST_PLUGIN)]),
        ]);
        assert_eq!(
            runs(dir.path(), &["a", "b", "c", "d", "e", "f"]),
            [some("jest"), some("jest"), None, None, None, None]
        );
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
            "jest",
            "CI=1 jest --ci",
            "pnpm exec vitest run",
            "tsc --noEmit && ./node_modules/.bin/jest",
            "node --experimental-vm-modules node_modules/jest/bin/jest.js",
        ] {
            assert!(may_start_runner(script, &lookup), "{script}");
        }
        // A runner by its name asks for no binaries.
        assert_eq!(asked.get(), 0);
        for script in ["vt --run", "tsc --noEmit && check", "(cd . && vt)"] {
            assert!(may_start_runner(script, &lookup), "{script}");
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
            assert!(!may_start_runner(script, &lookup), "{script}");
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
