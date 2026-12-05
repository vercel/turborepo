#![cfg(unix)]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]
//! `turbo run` hands the test runners of a run the test files a change can
//! affect, when the runner loads the plugin of `@turbo/trace`.
//!
//! The fixture `run_affected_tests` is an npm workspace of packages with a
//! `test` script each:
//!
//! | Package | Script | Runner configuration |
//! |---|---|---|
//! | `apps/web` | `vitest run` | `turboTrace()` among the plugins |
//! | `packages/text` | `vitest run` | no plugin |
//! | `packages/plain` | `vitest run` | no configuration file |
//! | `packages/math` | `jest` | wrapped in `withTurboTrace` |
//! | `packages/dates` | `echo checked && jest` | wrapped in `withTurboTrace` |
//! | `packages/colors` | `vitest-wrap --run` | `turboTrace()` among the plugins |
//! | `packages/shapes` | `tsc --noEmit && vitest-wrap --run` | `turboTrace()` among the plugins |
//!
//! `vitest-wrap` is a binary of the workspace package `packages/test-tools`
//! that starts vitest through the package manager.
//!
//! No package is installed. The runners are stand-ins that print the
//! directory they run in and the document `TURBO_TRACE_SELECTION` names:
//! which test files a runner drops for a document is the plugin's part, and
//! which document a task gets is the part tested here. The tasks of `colors`
//! and `shapes` are planned (`--dry-run`) and not started. `turbo trace`
//! selects the tests, so this is Unix only.

mod common;

use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Output,
};

use common::{git, run_turbo_with_env, setup};

const TASKS: [&str; 7] = [
    "colors#test",
    "dates#test",
    "math#test",
    "plain#test",
    "shapes#test",
    "text#test",
    "web#test",
];

/// `turbo run test` for the packages whose scripts the stand-ins can run.
const RUN: [&str; 7] = [
    "run",
    "test",
    "--filter=dates",
    "--filter=math",
    "--filter=plain",
    "--filter=text",
    "--filter=web",
];

/// The fixture, committed on `main`, with the stand-in runners.
fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    setup::copy_fixture("run_affected_tests", dir.path()).unwrap();
    setup::setup_git(dir.path()).unwrap();
    // `node_modules` is ignored: the stand-ins are no change and no input.
    let bin = dir.path().join("node_modules/.bin");
    fs::create_dir_all(&bin).unwrap();
    for runner in ["jest", "vitest"] {
        let path = bin.join(runner);
        fs::write(
            &path,
            format!(
                "#!/bin/sh\nif [ -n \"$TURBO_TRACE_SELECTION\" ]; then\n  echo \"runner={runner} \
                 dir=$(basename \"$PWD\") selection=$(cat \"$TURBO_TRACE_SELECTION\")\"\nelse\n  \
                 echo \"runner={runner} dir=$(basename \"$PWD\") selection=none\"\nfi\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    dir
}

/// The user's cache directory of the runs: in `.git`, so never part of the
/// tree.
fn cache_home(root: &Path) -> PathBuf {
    root.join(".git").join("trace-cache-home")
}

/// `turbo <args>` with `HEAD` as the base of the change, plus `env`.
fn turbo(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let home = cache_home(dir);
    let home = home.to_str().unwrap();
    let mut all = vec![("TURBO_SCM_BASE", "HEAD"), ("XDG_CACHE_HOME", home)];
    if cfg!(target_os = "macos") {
        all.push(("HOME", home));
    }
    all.extend_from_slice(env);
    run_turbo_with_env(dir, args, &all)
}

fn combined(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// What a dry run says of each task: its hash and its command.
struct Plan {
    tasks: BTreeMap<String, (String, String)>,
    stderr: String,
}

impl Plan {
    fn hash(&self, task: &str) -> &str {
        &self.tasks[task].0
    }

    fn command(&self, task: &str) -> &str {
        &self.tasks[task].1
    }
}

fn plan(dir: &Path, env: &[(&str, &str)]) -> Plan {
    let output = turbo(dir, &["run", "test", "--dry-run=json"], env);
    assert!(output.status.success(), "dry run failed: {output:?}");
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("dry-run emits JSON");
    let tasks = json["tasks"]
        .as_array()
        .expect("tasks array")
        .iter()
        // `test-tools` has no `test` script.
        .filter(|task| task["command"] != "<NONEXISTENT>")
        .map(|task| {
            (
                task["taskId"].as_str().expect("a task id").to_owned(),
                (
                    task["hash"].as_str().expect("a hash").to_owned(),
                    task["command"].as_str().expect("a command").to_owned(),
                ),
            )
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(tasks.keys().map(String::as_str).collect::<Vec<_>>(), TASKS);
    Plan {
        tasks,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// The plan of a run that leaves every task alone: the runners are handed a
/// selection by the user, so `turbo run` hands them none.
fn full_plan(dir: &Path) -> Plan {
    let plan = plan(
        dir,
        &[("TURBO_TRACE_SELECTION", "/nonexistent/selection.json")],
    );
    assert!(
        !plan.stderr.contains("affected tests:"),
        "nothing is narrowed: {}",
        plan.stderr
    );
    plan
}

/// Changes the code of the function in `file`. (A change of its comments
/// alone, or a new export that no test uses, can affect no test.)
fn edit(dir: &Path, file: &str) {
    let path = dir.join(file);
    let text = fs::read_to_string(&path).unwrap();
    let edited = text.replacen("{\n  return", "{\n  void 0;\n  return", 1);
    assert_ne!(edited, text, "{file} has a function to edit");
    fs::write(path, edited).unwrap();
}

fn commit(dir: &Path) {
    git(dir, &["add", "."]);
    git(dir, &["commit", "--quiet", "-m", "Changes"]);
}

/// A change of one source file of `math`: the jest task of `math` gets a
/// document with its affected test file, the vitest tasks of `web` and
/// `colors` (a script that is the runner, or a workspace binary around it)
/// do not run, the tasks of `dates` and `shapes` (whose scripts do more than
/// run the tests) run with a document that selects nothing, and the tasks of
/// `text` and `plain`, whose runners load no plugin, are left alone.
#[test]
fn a_change_narrows_the_tasks_whose_runner_loads_the_plugin() {
    let fixture = fixture();
    let dir = fixture.path();
    edit(dir, "packages/math/src/add.js");

    let full = full_plan(dir);
    let narrowed = plan(dir, &[]);
    for notice in [
        "affected tests: math#test runs 1 of 2 test files",
        "affected tests: dates#test runs 0 of 2 test files",
        "affected tests: shapes#test runs 0 of 2 test files",
        "affected tests: no test of web#test is selected; it does not run",
        "affected tests: no test of colors#test is selected; it does not run",
    ] {
        assert!(
            narrowed.stderr.contains(notice),
            "{notice}: {}",
            narrowed.stderr
        );
    }
    for task in ["text#test", "plain#test"] {
        assert!(
            !narrowed.stderr.contains(task),
            "a task without the plugin is not mentioned: {}",
            narrowed.stderr
        );
    }

    // The commands of the scripts stay; a task without a selected test has
    // none.
    assert_eq!(narrowed.command("math#test"), "jest");
    assert_eq!(narrowed.command("dates#test"), "echo checked && jest");
    assert_eq!(
        narrowed.command("shapes#test"),
        "tsc --noEmit && vitest-wrap --run"
    );
    assert_eq!(narrowed.command("text#test"), "vitest run");
    assert_eq!(narrowed.command("plain#test"), "vitest run");
    assert_eq!(narrowed.command("web#test"), "<OPT OUT>");
    assert_eq!(narrowed.command("colors#test"), "<OPT OUT>");
    assert_eq!(full.command("web#test"), "vitest run");
    assert_eq!(full.command("colors#test"), "vitest-wrap --run");

    // A narrowed task is not the task that runs every test.
    for task in [
        "math#test",
        "dates#test",
        "shapes#test",
        "web#test",
        "colors#test",
    ] {
        assert_ne!(narrowed.hash(task), full.hash(task), "{task}");
    }
    // A runner without the plugin, and one without a configuration file to
    // put a plugin in.
    for task in ["text#test", "plain#test"] {
        assert_eq!(narrowed.hash(task), full.hash(task), "{task}");
    }

    // The run: each runner gets the document of its own package, without a
    // word about it in turbo.json.
    let output = turbo(dir, &RUN, &[]);
    let log = combined(&output);
    assert!(output.status.success(), "run failed: {log}");
    for line in [
        "runner=jest dir=math \
         selection={\"version\":1,\"runAll\":false,\"runWhole\":[],\"files\":[\"packages/math/\
         test/add.test.js\"],\"unselected\":[\"packages/math/test/mul.test.js\"],\"total\":2}",
        "runner=jest dir=dates \
         selection={\"version\":1,\"runAll\":false,\"runWhole\":[],\"files\":[],\"unselected\":[\"\
         packages/dates/test/day.test.js\",\"packages/dates/test/week.test.js\"],\"total\":2}",
        "runner=vitest dir=text selection=none",
        "runner=vitest dir=plain selection=none",
        "checked",
    ] {
        assert!(log.contains(line), "{line}: {log}");
    }
    assert!(
        !log.contains("dir=web"),
        "the runner of a task without a selected test does not start: {log}"
    );
}

/// Without a change, with a base that cannot be read and when the selection
/// fails, every task runs as it is, with the hash it has without this
/// feature.
#[test]
fn without_a_selection_every_test_runs() {
    let fixture = fixture();
    let dir = fixture.path();
    edit(dir, "packages/math/src/add.js");
    let full = full_plan(dir);
    // The change narrows.
    assert_ne!(plan(dir, &[]).hash("math#test"), full.hash("math#test"));

    // The base is no revision of the repository.
    let unreadable = plan(dir, &[("TURBO_SCM_BASE", "no-such-revision")]);
    // The selection fails: a base that git would read as an option is
    // refused.
    let failed = plan(dir, &[("TURBO_SCM_BASE", "--upload-pack=x")]);
    assert!(
        failed.stderr.contains("every test runs"),
        "the failure is reported: {}",
        failed.stderr
    );
    for plan in [&unreadable, &failed] {
        for task in TASKS {
            assert_eq!(plan.hash(task), full.hash(task), "{task}");
            assert_eq!(plan.command(task), full.command(task), "{task}");
        }
        assert!(
            !plan.stderr.contains("test files"),
            "nothing is narrowed: {}",
            plan.stderr
        );
    }

    // No change: the same tree, committed.
    commit(dir);
    let full = full_plan(dir);
    let clean = plan(dir, &[]);
    assert!(
        !clean.stderr.contains("affected tests:"),
        "nothing is narrowed: {}",
        clean.stderr
    );
    for task in TASKS {
        assert_eq!(clean.hash(task), full.hash(task), "{task}");
        assert_eq!(clean.command(task), full.command(task), "{task}");
    }
    let output = turbo(dir, &RUN, &[]);
    let log = combined(&output);
    assert!(output.status.success(), "run failed: {log}");
    for package in ["math", "dates", "text", "web", "plain"] {
        let runner = if matches!(package, "math" | "dates") {
            "jest"
        } else {
            "vitest"
        };
        let line = format!("runner={runner} dir={package} selection=none");
        assert!(log.contains(&line), "{line}: {log}");
    }
}

/// The hash of a narrowed task holds the selection of its own package: a
/// change in another package, which selects other tests there, leaves it.
#[test]
fn a_change_elsewhere_keeps_the_hash_of_a_narrowed_task() {
    let fixture = fixture();
    let dir = fixture.path();
    edit(dir, "packages/math/src/add.js");
    let full = full_plan(dir);
    let one = plan(dir, &[]);
    assert_ne!(one.hash("math#test"), full.hash("math#test"));
    assert_eq!(one.command("web#test"), "<OPT OUT>");

    // A change of `web` selects one of its tests, and none of `math`.
    edit(dir, "apps/web/src/title.ts");
    let two = plan(dir, &[]);
    assert!(
        two.stderr
            .contains("affected tests: web#test runs 1 of 2 test files"),
        "{}",
        two.stderr
    );
    assert_eq!(two.command("web#test"), "vitest run");
    assert_ne!(two.hash("web#test"), one.hash("web#test"));
    assert_eq!(two.hash("math#test"), one.hash("math#test"));
    assert_eq!(two.hash("dates#test"), one.hash("dates#test"));

    // Another selection of `math` is another hash.
    edit(dir, "packages/math/src/mul.js");
    let three = plan(dir, &[]);
    assert_ne!(three.hash("math#test"), two.hash("math#test"));
    // Every known test of `math` is selected now: nothing can be left out,
    // and the task is the one that runs every test.
    assert_eq!(
        three.hash("math#test"),
        full_plan(dir).hash("math#test"),
        "{}",
        three.stderr
    );
}

/// A script that starts its runner through a binary of a workspace package
/// is narrowed like one that names the runner: `colors` gets the document of
/// its affected test file, and so does `shapes`, whose script runs `tsc`
/// first.
#[test]
fn a_runner_behind_a_workspace_binary_is_narrowed() {
    let fixture = fixture();
    let dir = fixture.path();
    edit(dir, "packages/colors/src/hex.ts");
    edit(dir, "packages/shapes/src/area.ts");
    let full = full_plan(dir);
    let narrowed = plan(dir, &[]);
    for notice in [
        "affected tests: colors#test runs 1 of 2 test files",
        "affected tests: shapes#test runs 1 of 2 test files",
    ] {
        assert!(
            narrowed.stderr.contains(notice),
            "{notice}: {}",
            narrowed.stderr
        );
    }
    assert_eq!(narrowed.command("colors#test"), "vitest-wrap --run");
    assert_eq!(
        narrowed.command("shapes#test"),
        "tsc --noEmit && vitest-wrap --run"
    );
    for task in ["colors#test", "shapes#test"] {
        assert_ne!(narrowed.hash(task), full.hash(task), "{task}");
    }
    // The documents of the two tasks, by their content.
    let selections = dir.join(".turbo/trace/selections");
    let documents: Vec<String> = fs::read_dir(&selections)
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    for files in [
        "\"files\":[\"packages/colors/test/hex.test.ts\"],\"unselected\":[\"packages/colors/test/\
         rgb.test.ts\"]",
        "\"files\":[\"packages/shapes/test/area.test.ts\"],\"unselected\":[\"packages/shapes/test/\
         edge.test.ts\"]",
    ] {
        assert!(
            documents.iter().any(|document| document.contains(files)),
            "{files}: {documents:?}"
        );
    }
}

/// The result of a narrowed task is cached under the narrowed hash: the same
/// selection of the same files is a hit, and the task that runs every test
/// of the same files is a miss.
#[test]
fn a_narrowed_result_is_no_cache_hit_for_a_full_run() {
    let fixture = fixture();
    let dir = fixture.path();
    edit(dir, "packages/math/src/add.js");
    let run = |env: &[(&str, &str)]| {
        let output = turbo(dir, &["run", "test", "--filter=math"], env);
        let log = combined(&output);
        assert!(output.status.success(), "run failed: {log}");
        log
    };

    let first = run(&[]);
    assert!(first.contains("cache miss"), "{first}");
    assert!(
        first.contains("\"files\":[\"packages/math/test/add.test.js\"]"),
        "{first}"
    );
    let second = run(&[]);
    assert!(second.contains("cache hit"), "{second}");
    assert!(
        second.contains("\"files\":[\"packages/math/test/add.test.js\"]"),
        "the narrowed log is replayed: {second}"
    );

    // The same files, and every test: committed, there is no change.
    commit(dir);
    let full = run(&[]);
    assert!(full.contains("cache miss"), "{full}");
    assert!(
        full.contains("runner=jest dir=math selection=none"),
        "{full}"
    );
    assert!(run(&[]).contains("cache hit"));
}

/// Writes `text` to `file` of the fixture.
fn write(dir: &Path, file: &str, text: &str) {
    let path = dir.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A module with one function, in the shape [`edit`] changes.
const MODULE: &str = "function f(a) {\n  return a + 1;\n}\nmodule.exports = { f };\n";

const JEST_WITH_PLUGIN: &str = "const { withTurboTrace } = require(\"@turbo/trace/jest\");\n";

/// The command a dry run of `args` plans for `task`.
fn planned_command(dir: &Path, args: &[&str], task: &str) -> String {
    let output = turbo(dir, args, &[]);
    assert!(output.status.success(), "dry run failed: {output:?}");
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("dry-run emits JSON");
    json["tasks"]
        .as_array()
        .expect("tasks array")
        .iter()
        .find(|planned| planned["taskId"] == task)
        .unwrap_or_else(|| panic!("no task {task}"))["command"]
        .as_str()
        .expect("a command")
        .to_owned()
}

/// The script hands jest a second root outside the package
/// (`jest --roots . ../../shared-tests`). A change that affects only the
/// test file there, which jest runs and `turbo trace affected` selects,
/// must not stop the task.
#[test]
#[ignore = "a task is not run although its runner takes a selected test file outside the package \
            directory (roots on the command line)"]
fn a_selected_test_file_outside_the_package_keeps_the_task() {
    let fixture = fixture();
    let dir = fixture.path();
    let manifest = fs::read_to_string(dir.join("packages/math/package.json")).unwrap();
    write(
        dir,
        "packages/math/package.json",
        &manifest.replace("\"jest\"", "\"jest --roots . ../../shared-tests\""),
    );
    write(dir, "shared-lib/s.js", MODULE);
    write(
        dir,
        "shared-tests/s.test.js",
        "const { f } = require(\"../shared-lib/s\");\ntest(\"f\", () => { expect(f(1)).toBe(2); \
         });\n",
    );
    commit(dir);
    edit(dir, "shared-lib/s.js");

    assert_eq!(
        planned_command(dir, &["run", "test", "--dry-run=json"], "math#test"),
        "jest --roots . ../../shared-tests"
    );
}

/// The same with vitest: `include` of the configuration reaches a directory
/// outside the package.
#[test]
#[ignore = "a task is not run although its runner takes a selected test file outside the package \
            directory (vitest include)"]
fn a_selected_test_file_that_include_reaches_outside_the_package_keeps_the_task() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "apps/web/vitest.config.ts",
        "import { turboTrace } from \"@turbo/trace/vitest\";\nimport { defineConfig } from \
         \"vitest/config\";\n\nexport default defineConfig({\n  plugins: [turboTrace()],\n  test: \
         {\n    include: [\"test/**/*.test.ts\", \"../../shared-vt/**/*.test.ts\"],\n  },\n});\n",
    );
    write(
        dir,
        "shared-vt/lib.ts",
        "export function lib(a: number): number {\n  return a + 1;\n}\n",
    );
    write(
        dir,
        "shared-vt/lib.test.ts",
        "import { expect, test } from \"vitest\";\nimport { lib } from \"./lib\";\ntest(\"lib\", \
         () => { expect(lib(1)).toBe(2); });\n",
    );
    commit(dir);
    edit(dir, "shared-vt/lib.ts");

    assert_eq!(
        planned_command(dir, &["run", "test", "--dry-run=json"], "web#test"),
        "vitest run"
    );
}

/// The script names a configuration (`jest --config jest.int.config.js`)
/// whose test files the selection does not list: neither selected nor
/// unselected. The plugin runs a file the document does not list, so the
/// task must start.
#[test]
#[ignore = "a task is not run although its runner takes test files the selection does not list \
            (the configuration the script names)"]
fn test_files_the_selection_does_not_list_keep_the_task() {
    let fixture = fixture();
    let dir = fixture.path();
    let manifest = fs::read_to_string(dir.join("packages/math/package.json")).unwrap();
    write(
        dir,
        "packages/math/package.json",
        &manifest.replace("\"jest\"", "\"jest --config jest.int.config.js\""),
    );
    write(
        dir,
        "packages/math/jest.int.config.js",
        &format!(
            "{JEST_WITH_PLUGIN}module.exports = withTurboTrace({{\n  testEnvironment: \
             \"node\",\n  testMatch: [\"<rootDir>/int/**/*.int.js\"],\n}});\n"
        ),
    );
    write(dir, "packages/math/src/slow.js", MODULE);
    write(
        dir,
        "packages/math/int/slow.int.js",
        "const { f } = require(\"../src/slow\");\ntest(\"f\", () => { expect(f(1)).toBe(2); });\n",
    );
    commit(dir);
    edit(dir, "packages/math/src/slow.js");

    assert_eq!(
        planned_command(dir, &["run", "test", "--dry-run=json"], "math#test"),
        "jest --config jest.int.config.js"
    );
}

/// vitest's type tests (`typecheck.include`) are files the selection does
/// not list.
#[test]
#[ignore = "a task is not run although its runner takes test files the selection does not list \
            (vitest type tests)"]
fn type_tests_the_selection_does_not_list_keep_the_task() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "apps/web/vitest.config.ts",
        "import { turboTrace } from \"@turbo/trace/vitest\";\nimport { defineConfig } from \
         \"vitest/config\";\n\nexport default defineConfig({\n  plugins: [turboTrace()],\n  test: \
         {\n    include: [\"test/**/*.test.ts\"],\n    typecheck: { enabled: true, include: \
         [\"types/**/*.test-d.ts\"] },\n  },\n});\n",
    );
    write(
        dir,
        "apps/web/src/shape.ts",
        "export function shape(a: number): number {\n  return a + 1;\n}\n",
    );
    write(
        dir,
        "apps/web/types/shape.test-d.ts",
        "import { expectTypeOf, test } from \"vitest\";\nimport { shape } from \
         \"../src/shape\";\ntest(\"shape\", () => { expectTypeOf(shape).returns.toBeNumber(); \
         });\n",
    );
    commit(dir);
    edit(dir, "apps/web/src/shape.ts");

    assert_eq!(
        planned_command(dir, &["run", "test", "--dry-run=json"], "web#test"),
        "vitest run"
    );
}

/// Arguments after `--` reach the runner: `-- --config jest.e2e.config.js`
/// makes jest run other test files than the script alone.
#[test]
#[ignore = "a task is not run although pass-through arguments make its runner take other test files"]
fn pass_through_arguments_keep_the_task() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/math/jest.e2e.config.js",
        "module.exports = {\n  testEnvironment: \"node\",\n  testMatch: \
         [\"<rootDir>/e2e/**/*.e2e.js\"],\n};\n",
    );
    write(dir, "packages/math/src/flow.js", MODULE);
    write(
        dir,
        "packages/math/e2e/flow.e2e.js",
        "const { f } = require(\"../src/flow\");\ntest(\"f\", () => { expect(f(1)).toBe(2); });\n",
    );
    commit(dir);
    edit(dir, "packages/math/src/flow.js");

    assert_eq!(
        planned_command(
            dir,
            &[
                "run",
                "test",
                "--dry-run=json",
                "--",
                "--config",
                "jest.e2e.config.js"
            ],
            "math#test"
        ),
        "jest"
    );
}

/// The package manager runs `pretest` before the script and `posttest` after
/// it. A task that does not run skips them too, and a failing `pretest`
/// becomes a pass.
#[test]
#[ignore = "a task with pretest and posttest scripts is not run when no test file is selected: the \
            hooks do not run either"]
fn a_script_with_lifecycle_hooks_keeps_the_task() {
    let fixture = fixture();
    let dir = fixture.path();
    let manifest = fs::read_to_string(dir.join("packages/math/package.json")).unwrap();
    write(
        dir,
        "packages/math/package.json",
        &manifest.replace(
            "\"test\": \"jest\"",
            "\"pretest\": \"node check.js\",\n    \"test\": \"jest\",\n    \"posttest\": \"node \
             report.js\"",
        ),
    );
    commit(dir);
    edit(dir, "apps/web/src/format.ts");

    assert_eq!(
        planned_command(dir, &["run", "test", "--dry-run=json"], "math#test"),
        "jest"
    );
}

/// A binary of a workspace package that checks something itself and writes a
/// report before it starts the runner does more than run the tests.
#[test]
#[ignore = "a task whose workspace binary does work of its own before it starts the runner is not \
            run when no test file is selected"]
fn a_workspace_binary_that_does_work_of_its_own_keeps_the_task() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/test-tools/bin/vitest-wrap.js",
        "#!/usr/bin/env node\nconst { spawnSync } = require(\"node:child_process\");\nconst fs = \
         require(\"node:fs\");\n\n// Every package has a license file, and the run leaves a \
         report.\nif (!fs.existsSync(\"LICENSE\")) {\n  console.error(\"no LICENSE file\");\n  \
         process.exit(3);\n}\nfs.writeFileSync(\"report.txt\", \"checked\\n\");\nconst args = \
         [\"exec\", \"vitest\", ...process.argv.slice(2), \"--reporter=default\"];\nconst result \
         = spawnSync(\"pnpm\", args, { stdio: \"inherit\" });\nprocess.exit(result.status ?? 1);\n",
    );
    commit(dir);
    edit(dir, "packages/math/src/add.js");

    assert_eq!(
        planned_command(dir, &["run", "test", "--dry-run=json"], "colors#test"),
        "vitest-wrap --run"
    );
}

/// With `TURBO_TRACE_SELECTION` set by the user the run narrows nothing and
/// the task has the hash of a full run, but the variable reaches the runner:
/// what it runs is the user's selection. That result must not be replayed
/// for a run of every test.
#[test]
#[ignore = "a result of the user's own selection is cached under the hash of a full run and \
            replayed for one"]
fn a_result_of_the_users_selection_is_no_cache_hit_for_a_full_run() {
    let fixture = fixture();
    let dir = fixture.path();
    let document = cache_home(dir).join("selection.json");
    write(
        dir,
        ".git/trace-cache-home/selection.json",
        "{\"version\":1,\"runAll\":false,\"runWhole\":[],\"files\":[\"packages/math/test/add.test.\
         js\"],\"unselected\":[\"packages/math/test/mul.test.js\"],\"total\":2}\n",
    );
    let run = |env: &[(&str, &str)]| {
        let output = turbo(dir, &["run", "test", "--filter=math"], env);
        let log = combined(&output);
        assert!(output.status.success(), "run failed: {log}");
        log
    };

    let narrowed = run(&[("TURBO_TRACE_SELECTION", document.to_str().unwrap())]);
    assert!(narrowed.contains("cache miss"), "{narrowed}");
    assert!(
        narrowed.contains("\"unselected\":[\"packages/math/test/mul.test.js\"]"),
        "the runner reads the user's selection: {narrowed}"
    );
    // The same files, and every test.
    let full = run(&[]);
    assert!(full.contains("cache miss"), "{full}");
    assert!(
        full.contains("runner=jest dir=math selection=none"),
        "{full}"
    );
}
