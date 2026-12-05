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
//! - every word of the command that starts the runner is understood
//!   ([`understood`]): the runner itself, or a binary of a workspace package
//!   that starts only the runner, and arguments that cannot change which test
//!   files the runner collects or what code it loads ([`BOOLEAN_FLAGS`],
//!   [`VALUE_FLAGS`]). A command that names a configuration, a root, a setup
//!   file, a path or a pattern, or anything this does not know, is not such a
//!   command: the trace reads the package's tests with the configuration the
//!   runner finds in the package by itself, and what it says of them holds for
//!   that run only.
//!
//! No graph is read or built. Only the scripts that can start a runner are
//! analyzed, as the graph store analyzes them for a package: a script whose
//! text is `jest` or `vitest`, or a binary of a workspace package, with
//! words that are all understood ([`may_be_understood`]). For a run without
//! such a script nothing is read but, at most, the manifests of the
//! workspace's packages for their binaries.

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
        .filter(|&i| may_be_understood(scripts[i].text, &binaries))
        .collect();
    let mut out = vec![None; scripts.len()];
    if candidates.is_empty() {
        return out;
    }
    // A script that names the runner itself says what it starts: only its
    // configuration is read. The others (a binary of a workspace package)
    // are analyzed.
    let (named, analyzed): (Vec<usize>, Vec<usize>) = candidates
        .into_iter()
        .partition(|&i| names_the_runner(scripts[i].text).is_some());
    let of_named: Vec<(usize, Option<ScriptRuns>)> = named
        .par_iter()
        .map(|&i| {
            let script = &scripts[i];
            let runs = names_the_runner(script.text).and_then(|framework| {
                let config = selectionplugin::config_in_dir(framework, &root.join(script.dir))?;
                selectionplugin::loaded_by(framework, &config).then(|| ScriptRuns {
                    frameworks: vec![framework.to_owned()],
                })
            });
            (i, runs)
        })
        .collect();
    for (i, runs) in of_named {
        out[i] = runs;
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
        out[i] = of_dirs
            .iter()
            .find(|(dir, _)| *dir == script.dir)
            .and_then(|(_, runs)| runs.iter().find(|(name, _)| name == script.name))
            .and_then(|(_, runs)| runs.clone());
    }
    out
}

/// The runs of the scripts of the package in `dir` (empty: the root), by the
/// task model: its scripts analyzed as the graph store analyzes them.
fn analyze(workspace: &Workspace, dir: &str) -> Vec<(String, Option<ScriptRuns>)> {
    let rel = if dir.is_empty() { "." } else { dir };
    let Some(package) = workspace.packages.iter().find(|package| package.rel == rel) else {
        return Vec::new();
    };
    turborepo_trace_tasks::analyze_package(workspace, package, &Options::default())
        .iter()
        .filter_map(|task| match &task.id {
            TaskId::Script { package: of, name } if of == rel => {
                Some((name.clone(), script_runs(task, &package.dir)))
            }
            _ => None,
        })
        .collect()
}

/// The framework of the runner that the text of a script names, when the
/// text says all there is to say of what the script starts: it is one
/// command, `jest` or `vitest` itself, with words that are all understood
/// ([`runner_command_understood`]). The task model says the same of such a
/// script, a run of that runner in the script's package, so it is not
/// asked. A script with another command beside the runner's is analyzed.
fn names_the_runner(text: &str) -> Option<&'static str> {
    if text.contains(|c: char| NOT_READ.contains(c)) || text.contains('&') {
        return None;
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    let runner = match runner_program(&words) {
        Some("jest") => "jest",
        Some("vitest") => "vitest",
        _ => return None,
    };
    runner_command_understood(&words, runner).then_some(runner)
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

/// Whether the text of a script can be one that [`understood`] accepts once
/// it is analyzed: one of its commands is `jest` or `vitest`, or a binary of
/// a workspace package, with words that are all understood, and the other
/// commands are programs. Every other script is not analyzed: one that
/// starts no runner, one that runs another script, and one with a word that
/// rules narrowing out whatever the analysis finds.
fn may_be_understood<'b>(text: &str, binaries: &dyn Fn() -> &'b BTreeSet<String>) -> bool {
    if text.contains(|c: char| NOT_READ.contains(c)) || text.replace("&&", "").contains('&') {
        return false;
    }
    let mut runners = 0;
    for command in text.split("&&") {
        let words: Vec<&str> = command.split_whitespace().collect();
        let program = runner_program(&words);
        let runner = match program {
            Some("jest") => runner_command_understood(&words, "jest"),
            Some("vitest") => runner_command_understood(&words, "vitest"),
            Some(binary) if binaries().contains(binary) => {
                runner_command_understood(&words, BIN_WRAPPER)
                    || runner_command_understood(&words, BIN_FORWARD)
            }
            _ => {
                if !other_command_understood(&words) {
                    return false;
                }
                continue;
            }
        };
        if !runner {
            return false;
        }
        runners += 1;
    }
    runners == 1
}

/// The program of a command, after the words that may stand in front of a
/// runner ([`runner_prefix`]).
fn runner_program<'w>(words: &[&'w str]) -> Option<&'w str> {
    runner_prefix(words).first().copied()
}

/// `words` without the assignments and the wrappers that may stand in front
/// of a runner: `CI=1`, `cross-env`, `npx`, `yarn`, `pnpm exec`.
fn runner_prefix<'s, 'w>(words: &'s [&'w str]) -> &'s [&'w str] {
    let mut rest = words;
    loop {
        rest = match rest {
            [word, more @ ..] if assignment_understood(word) => more,
            ["cross-env" | "npx" | "yarn", more @ ..] => more,
            ["pnpm", "exec", more @ ..] => more,
            _ => return rest,
        };
    }
}

/// Whether `words` are a command beside the runner's that leaves the runner
/// as it is: a program, not a builtin of the shell and not an assignment
/// alone.
fn other_command_understood(words: &[&str]) -> bool {
    words
        .iter()
        .find(|word| !is_assignment(word))
        .is_some_and(|program| !SHELL_BUILTINS.contains(program))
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
    let mut configs = Vec::new();
    for (framework, dir) in &runs {
        let config = selectionplugin::config_in_dir(framework, dir)?;
        if !selectionplugin::loaded_by(framework, &config) {
            return None;
        }
        configs.push(config);
    }
    if runs.is_empty() || !understood(task, &configs) {
        return None;
    }
    let mut frameworks: Vec<String> = runs.iter().map(|(f, _)| (*f).to_owned()).collect();
    frameworks.sort();
    frameworks.dedup();
    Some(ScriptRuns { frameworks })
}

/// The recognizers of a command that is a test runner with a plugin, or a
/// binary of a workspace package around one.
const RUNNERS: &[&str] = &["jest", "vitest", BIN_WRAPPER, BIN_FORWARD];
const BIN_WRAPPER: &str = "bin-wrapper";
const BIN_FORWARD: &str = "bin-forward";

/// Characters of a script that this does not read: with one of them the
/// words of a command are not the words the runner gets.
const NOT_READ: &str = "$`()<>|;{}\"'\\*?[]~#!\n";

/// Shell builtins that change what the commands after them run with (the
/// environment, the directory, the meaning of a word). A program cannot.
const SHELL_BUILTINS: &[&str] = &[
    ".", "alias", "cd", "command", "env", "eval", "exec", "export", "popd", "pushd", "set",
    "source", "unset",
];

/// Variables that may be set in front of the runner, with any value: they
/// make no module load and no test file match. (`NODE_ENV` is in
/// [`assignment_understood`]; `NODE_OPTIONS` loads code and is not here.)
const VARIABLES: &[&str] = &["CI", "FORCE_COLOR", "NO_COLOR", "TZ", "LANG", "LC_ALL"];

/// Flags without a value that change neither the test files a runner
/// collects nor the code it loads. `--bail` may have a number.
const BOOLEAN_FLAGS: &[&str] = &[
    "--run",
    "--ci",
    "--silent",
    "--verbose",
    "--passWithNoTests",
    "--runInBand",
    "-i",
    "--colors",
    "--color",
    "--no-color",
    "--forceExit",
    "--detectOpenHandles",
    "--bail",
    "-b",
    "--expand",
    "-e",
    "--useStderr",
    "--logHeapUsage",
    "--hideSkippedTests",
];

/// Flags with a value (`--flag=value`, or the next word) of the same kind.
/// A reporter is a module, loaded by the runner and not by a test.
const VALUE_FLAGS: &[&str] = &[
    "--reporter",
    "--reporters",
    "--maxWorkers",
    "-w",
    "--minWorkers",
    "--maxConcurrency",
    "--testTimeout",
    "--bail",
    "--retry",
    "--outputFile",
    "--workerIdleMemoryLimit",
];

/// Whether every word of the script's command that starts the runner is one
/// this knows, and the commands around it leave the runner as it is. See the
/// module docs. `configs` are the configurations the runs read.
fn understood(task: &Task, configs: &[PathBuf]) -> bool {
    let [line] = task.lines.as_slice() else {
        return false;
    };
    if line.contains(|c: char| NOT_READ.contains(c)) || line.replace("&&", "").contains('&') {
        return false;
    }
    let commands: Vec<Vec<&str>> = line
        .split("&&")
        .map(|command| command.split_whitespace().collect())
        .collect();
    // The reports of the task's commands are in the order of the script.
    if commands.len() != task.commands.len() {
        return false;
    }
    let mut runners = 0;
    for (words, report) in commands.iter().zip(&task.commands) {
        match report.recognizer.filter(|r| RUNNERS.contains(r)) {
            Some(recognizer) => {
                runners += 1;
                if !runner_command_understood(words, recognizer) {
                    return false;
                }
                if recognizer != "jest"
                    && recognizer != "vitest"
                    && !binary_understood(task, configs)
                {
                    return false;
                }
            }
            // Another command: a program, which leaves the next command's
            // environment and directory as they are.
            None => {
                if !other_command_understood(words) {
                    return false;
                }
            }
        }
    }
    runners == 1
}

/// Whether `words`, a command that starts a runner (`recognizer`: the
/// runner's, or that of a binary around it), are all understood.
fn runner_command_understood(words: &[&str], recognizer: &str) -> bool {
    let rest = match (recognizer, runner_prefix(words)) {
        ("jest", ["jest", arguments @ ..]) => arguments,
        ("vitest", ["vitest", "run", arguments @ ..] | ["vitest", arguments @ ..]) => arguments,
        // A binary that forwards to the program named first.
        (BIN_FORWARD, [binary, "jest", arguments @ ..]) if is_name(binary) => arguments,
        (BIN_FORWARD, [binary, "vitest", "run", arguments @ ..]) if is_name(binary) => arguments,
        (BIN_FORWARD, [binary, "vitest", arguments @ ..]) if is_name(binary) => arguments,
        (BIN_WRAPPER, [binary, arguments @ ..]) if is_name(binary) => arguments,
        _ => return false,
    };
    arguments_understood(rest)
}

/// Whether `arguments` are flags of [`BOOLEAN_FLAGS`] and [`VALUE_FLAGS`]
/// with their values, and nothing else: no path, no pattern, no flag this
/// does not know.
fn arguments_understood(arguments: &[&str]) -> bool {
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        if !argument.starts_with('-') {
            return false;
        }
        match argument.split_once('=') {
            Some((flag, value)) => {
                if !VALUE_FLAGS.contains(&flag) || value.is_empty() {
                    return false;
                }
            }
            None if BOOLEAN_FLAGS.contains(argument) => {}
            None if VALUE_FLAGS.contains(argument) => {
                // The value is the next word.
                if !arguments
                    .next()
                    .is_some_and(|value| !value.starts_with('-'))
                {
                    return false;
                }
            }
            None => return false,
        }
    }
    true
}

/// Whether `word` sets a variable of [`VARIABLES`], or `NODE_ENV` to the
/// value jest and vitest give it themselves.
fn assignment_understood(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, value)| {
        VARIABLES.contains(&name) || (name == "NODE_ENV" && value == "test")
    })
}

/// Whether `word` sets a variable (`NAME=value`).
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Whether `word` is the name of a binary, not a path or a flag.
fn is_name(word: &str) -> bool {
    !word.is_empty() && !word.starts_with('-') && !word.contains(['/', '='])
}

/// Whether the binary of a workspace package that the task's command names
/// starts the runner and nothing else, with arguments this knows: every
/// tool the trace infers from its source is a runner with a plugin, and
/// every string of its source that reads as a flag is one of
/// [`BOOLEAN_FLAGS`] and [`VALUE_FLAGS`]. A binary that names
/// `NODE_OPTIONS`, a configuration or a setup file is not understood.
fn binary_understood(task: &Task, configs: &[PathBuf]) -> bool {
    use turborepo_trace_tasks::recognizers::bins::wrapper;
    if !wrapped_tools(task).all(|tool| selectionplugin::module_of(tool).is_some()) {
        return false;
    }
    // The files that define the task besides the runner's configuration: the
    // source of the binary.
    task.spec
        .definition
        .iter()
        .filter(|file| !configs.iter().any(|config| same_directory(config, file)))
        .all(|file| {
            let Ok(source) = std::fs::read_to_string(file) else {
                return false;
            };
            wrapper::lex(&source).lits.iter().all(|literal| {
                let value = literal.value.as_str();
                !value.contains("NODE_OPTIONS")
                    && (!value.starts_with('-')
                        || value == "-"
                        || value.split_whitespace().all(|word| {
                            let flag = word.split_once('=').map_or(word, |(flag, _)| flag);
                            BOOLEAN_FLAGS.contains(&flag) || VALUE_FLAGS.contains(&flag)
                        }))
            })
        })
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
        assert_eq!(runs(dir.path(), &["a"]), [None]);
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
            [some("jest"), None, None, some("jest"), None]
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
    fn a_command_with_a_word_that_is_not_understood() {
        let jest: &[(&str, &str)] = &[
            ("jest.config.js", JEST_PLUGIN),
            ("jest.alt.config.js", JEST_PLUGIN),
        ];
        let scripts = [
            // A configuration, however it is named, also the package's own.
            "jest --config jest.config.js",
            "jest --config=jest.alt.config.js",
            "jest -c jest.alt.config.js",
            "jest -ic jest.alt.config.js",
            "jest -c=jest.alt.config.js",
            "jest \"--config\" jest.alt.config.js",
            "jest --config {\"testMatch\":[\"**/*.js\"]}",
            // What the runner loads, where it looks, which files it takes.
            "jest --setupFilesAfterEnv ./extra-setup.js",
            "jest --setupFiles=./extra-setup.js",
            "jest --globalSetup ./global.js",
            "jest --transform {}",
            "jest --rootDir .",
            "jest --roots . ../shared",
            "jest --projects a b",
            "jest --testMatch **/*.js",
            "jest --testPathPattern unit",
            "jest test/a.test.js",
            "jest -t adds",
            "jest --shard=1/2",
            "jest --coverage",
            "jest --watch",
            "jest --unknownFlag",
            "jest --maxWorkers",
            // The environment and the shell.
            "NODE_OPTIONS=--require=./pre.js jest",
            "NODE_ENV=production jest",
            "DEBUG=1 jest",
            "export NODE_OPTIONS=--require=./pre.js && jest",
            "cd . && jest",
            "jest $JEST_FLAGS",
            "jest > out.txt",
            "jest; echo done",
            "jest || true",
            "jest & jest",
            "yarn run jest",
            "node node_modules/jest/bin/jest.js",
        ];
        let packages: Vec<(String, &str, Files<'_>)> = scripts
            .iter()
            .enumerate()
            .map(|(i, script)| (format!("p{i}"), *script, jest))
            .collect();
        let packages: Vec<(&str, &str, Files<'_>)> = packages
            .iter()
            .map(|(name, script, files)| (name.as_str(), *script, *files))
            .collect();
        let dir = repository(&packages);
        let names: Vec<&str> = packages.iter().map(|(name, ..)| *name).collect();
        for (script, runs) in scripts.iter().zip(runs(dir.path(), &names)) {
            assert_eq!(runs, None, "{script}");
        }
    }

    #[test]
    fn a_command_of_understood_words() {
        let jest: &[(&str, &str)] = &[("jest.config.js", JEST_PLUGIN)];
        let vitest: &[(&str, &str)] = &[("vitest.config.ts", VITEST_PLUGIN)];
        let scripts = [
            ("jest --ci --silent --passWithNoTests --runInBand", jest),
            ("jest -i --verbose --forceExit --bail", jest),
            ("jest --bail=1 --maxWorkers 50% --testTimeout=10000", jest),
            ("jest --reporters default --reporters=jest-junit", jest),
            ("CI=1 TZ=UTC FORCE_COLOR=0 NODE_ENV=test jest", jest),
            ("npx jest --ci", jest),
            ("yarn jest", jest),
            ("vitest --run --reporter=dot --reporter verbose", vitest),
            ("cross-env CI=1 vitest run --silent", vitest),
            ("tsc --noEmit && vitest run && echo done", vitest),
        ];
        let packages: Vec<(String, &str, Files<'_>)> = scripts
            .iter()
            .enumerate()
            .map(|(i, (script, files))| (format!("p{i}"), *script, *files))
            .collect();
        let packages: Vec<(&str, &str, Files<'_>)> = packages
            .iter()
            .map(|(name, script, files)| (name.as_str(), *script, *files))
            .collect();
        let dir = repository(&packages);
        let names: Vec<&str> = packages.iter().map(|(name, ..)| *name).collect();
        for ((script, _), runs) in scripts.iter().zip(runs(dir.path(), &names)) {
            assert!(runs.is_some(), "{script}");
        }
    }

    #[test]
    fn a_binary_with_a_word_that_is_not_understood() {
        let vitest: &[(&str, &str)] = &[("vitest.config.ts", VITEST_PLUGIN)];
        let dir = repository(&[
            // A binary with subcommands, one of which starts the runner: a
            // `build` or `lint` script is no test run.
            ("a", "repo build", vitest),
            ("b", "repo lint", vitest),
            ("c", "repo test", vitest),
            // A binary that hands the runner a configuration, a setup file,
            // or a preloaded module.
            ("d", "configured", vitest),
            ("e", "preloading", vitest),
            // A wrapper with an argument that is not understood.
            ("f", "vitest-wrap --run test/a.test.ts", vitest),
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
                 \"--require=./pre.js\";\nprocess.exit(spawnSync(\"vitest\", [\"run\"], {{ stdio: \
                 \"inherit\" }}).status);\n"
            ),
        );
        assert_eq!(
            runs(dir.path(), &["a", "b", "c", "d", "e", "f"]),
            [None, None, None, None, None, None]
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
            "tsc --noEmit && jest --silent",
        ] {
            assert!(may_be_understood(script, &lookup), "{script}");
        }
        // A runner by its name asks for no binaries, and `tsc` for them once.
        assert_eq!(asked.get(), 1);
        for script in [
            "vt --run",
            "tsc --noEmit && check",
            "vt vitest run --silent",
        ] {
            assert!(may_be_understood(script, &lookup), "{script}");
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
            // A binary with a word that is not understood: a `build` script.
            "vt build",
            "check lint",
            "jest --config jest.ci.config.js",
            "jest && vitest run",
            "./node_modules/.bin/jest",
        ] {
            assert!(!may_be_understood(script, &lookup), "{script}");
        }
    }

    /// A script that names the runner is not analyzed: what is said of it
    /// is what the analysis says.
    #[test]
    fn a_script_that_names_the_runner_is_the_run_the_task_model_finds() {
        let jest: &[(&str, &str)] = &[("jest.config.js", JEST_PLUGIN)];
        let vitest: &[(&str, &str)] = &[("vitest.config.ts", VITEST_PLUGIN)];
        let scripts: [(&str, Files<'_>, &str); 7] = [
            ("jest", jest, "jest"),
            ("jest --ci --maxWorkers=2 --reporters default", jest, "jest"),
            ("CI=1 NODE_ENV=test jest -i", jest, "jest"),
            ("npx jest --silent", jest, "jest"),
            ("cross-env TZ=UTC vitest run", vitest, "vitest"),
            ("pnpm exec vitest --run --reporter=dot", vitest, "vitest"),
            ("vitest", vitest, "vitest"),
        ];
        let packages: Vec<(String, &str, Files<'_>)> = scripts
            .iter()
            .enumerate()
            .map(|(i, (script, files, _))| (format!("p{i}"), *script, *files))
            .collect();
        let packages: Vec<(&str, &str, Files<'_>)> = packages
            .iter()
            .map(|(name, script, files)| (name.as_str(), *script, *files))
            .collect();
        let dir = repository(&packages);
        let root = fs::canonicalize(dir.path()).unwrap();
        let members: Vec<String> = packages
            .iter()
            .map(|(name, ..)| format!("packages/{name}"))
            .collect();
        let workspace = Workspace::from_roots(&root, &members);
        for ((script, _, framework), member) in scripts.iter().zip(&members) {
            assert_eq!(names_the_runner(script), Some(*framework), "{script}");
            let analyzed = analyze(&workspace, member);
            assert_eq!(analyzed, [("test".to_owned(), some(framework))], "{script}");
        }
        for script in [
            "tsc --noEmit && jest",
            "jest && pnpm run lint",
            "vitest-wrap --run",
            "jest --coverage",
            "jest test/a.test.js",
            "",
        ] {
            assert_eq!(names_the_runner(script), None, "{script}");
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
