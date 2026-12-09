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
//! which document a task gets is the part tested here. Which test files a
//! runner drops for a document is the plugin's part: it drops them only in
//! the run the document says it was made for, and the tests of the package
//! `@turbo/trace` show that with the real runners, also for the scripts
//! here whose run is another one (`run_differs` below). The tasks of `colors`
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

/// What a dry run says of each task: its hash, its command, and the
/// selection its runner is handed (the document's path and digest).
struct Plan {
    tasks: BTreeMap<String, (String, String)>,
    selections: BTreeMap<String, (String, String)>,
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
    plan_with(dir, &[], env)
}

/// [`plan`] of a run with the pass-through arguments `arguments`.
fn plan_with(dir: &Path, arguments: &[&str], env: &[(&str, &str)]) -> Plan {
    let mut args = vec!["run", "test", "--dry-run=json"];
    if !arguments.is_empty() {
        args.push("--");
        args.extend_from_slice(arguments);
    }
    let output = turbo(dir, &args, env);
    assert!(output.status.success(), "dry run failed: {output:?}");
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("dry-run emits JSON");
    let planned: Vec<&serde_json::Value> = json["tasks"]
        .as_array()
        .expect("tasks array")
        .iter()
        // `test-tools` has no `test` script.
        .filter(|task| task["command"] != "<NONEXISTENT>")
        .collect();
    let selections = planned
        .iter()
        .filter_map(|task| {
            let selection = task.get("testSelection")?;
            Some((
                task["taskId"].as_str()?.to_owned(),
                (
                    selection["path"].as_str()?.to_owned(),
                    selection["digest"].as_str()?.to_owned(),
                ),
            ))
        })
        .collect();
    let tasks = planned
        .iter()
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
        selections,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// The plan of a run that leaves every task alone: the narrowing is
/// switched off.
fn full_plan(dir: &Path) -> Plan {
    let plan = plan(dir, &[("TURBO_AFFECTED_TESTS", "0")]);
    assert!(
        !plan.stderr.contains("affected tests:"),
        "nothing is narrowed: {}",
        plan.stderr
    );
    assert!(plan.selections.is_empty(), "{:?}", plan.selections);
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
/// document with its affected test file, the tasks of `web`, `colors`,
/// `dates` and `shapes` run with a document that selects none of their test
/// files, and the tasks of `text` and `plain`, whose runners load no plugin,
/// are left alone. Every script runs as it is written.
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
        "affected tests: web#test runs 0 of 2 test files",
        "affected tests: colors#test runs 0 of 2 test files",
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

    assert!(
        !narrowed.stderr.contains("does not run"),
        "a script always runs: {}",
        narrowed.stderr
    );
    // The commands of the scripts stay, also without a selected test.
    assert_eq!(narrowed.command("math#test"), "jest");
    assert_eq!(narrowed.command("dates#test"), "echo checked && jest");
    assert_eq!(
        narrowed.command("shapes#test"),
        "tsc --noEmit && vitest-wrap --run"
    );
    assert_eq!(narrowed.command("text#test"), "vitest run");
    assert_eq!(narrowed.command("plain#test"), "vitest run");
    assert_eq!(narrowed.command("web#test"), "vitest run");
    assert_eq!(narrowed.command("colors#test"), "vitest-wrap --run");
    for task in TASKS {
        assert_eq!(narrowed.command(task), full.command(task), "{task}");
    }

    // The dry run names the document of each narrowed task: a file named by
    // the digest that is part of the task's hash.
    assert_eq!(
        narrowed.selections.keys().collect::<Vec<_>>(),
        [
            "colors#test",
            "dates#test",
            "math#test",
            "shapes#test",
            "web#test"
        ]
    );
    for (task, (path, digest)) in &narrowed.selections {
        assert!(
            path.ends_with(&format!(".turbo/trace/selections/{digest}.json")),
            "{task}: {path}"
        );
        assert!(Path::new(path).is_file(), "{task}: {path}");
    }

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
        format!(
            "runner=jest dir=math selection={}",
            document(
                "jest",
                "packages/math",
                "jest.config.js",
                &["packages/math/test/add.test.js"],
                &["packages/math/test/mul.test.js"],
                &["packages/math/src/add.js"],
            )
        ),
        format!(
            "runner=jest dir=dates selection={}",
            document(
                "jest",
                "packages/dates",
                "jest.config.js",
                &[],
                &[
                    "packages/dates/test/day.test.js",
                    "packages/dates/test/week.test.js"
                ],
                &[],
            )
        ),
        "runner=vitest dir=text selection=none".to_owned(),
        "runner=vitest dir=plain selection=none".to_owned(),
        "checked".to_owned(),
    ] {
        assert!(log.contains(&line), "{line}: {log}");
    }
    // A task without a selected test file starts its runner all the same:
    // the runner drops the files the document lists and runs any other.
    let line = format!(
        "runner=vitest dir=web selection={}",
        document(
            "vitest",
            "apps/web",
            "vitest.config.ts",
            &[],
            &[
                "apps/web/test/format.test.ts",
                "apps/web/test/title.test.ts"
            ],
            &[],
        )
    );
    assert!(log.contains(&line), "{line}: {log}");
}

/// The document of a task of the package in `dir` whose script starts
/// `runner` with the configuration file `config` of the package: its
/// selected and its other test files, and the run it is made for.
fn document(
    runner: &str,
    dir: &str,
    config: &str,
    files: &[&str],
    unselected: &[&str],
    changed: &[&str],
) -> String {
    let list = |paths: &[&str]| {
        paths
            .iter()
            .map(|path| format!("\"{path}\""))
            .collect::<Vec<_>>()
            .join(",")
    };
    let total = files.len() + unselected.len();
    [
        "{\"version\":3,\"runAll\":false,".to_owned(),
        format!("\"runWhole\":{{\"{runner}\":[]}},"),
        format!("\"files\":[{}],", list(files)),
        format!("\"unselected\":[{}],", list(unselected)),
        format!("\"total\":{total},"),
        format!("\"assumptions\":{{\"{runner}\":{{\"cwd\":\"{dir}\","),
        format!("\"config\":\"{dir}/{config}\",\"preloads\":[],"),
        // What the selection read of the configuration: the file, and the
        // package directory as the root of the run.
        format!("\"inputs\":[\"{dir}/{config}\"],\"directories\":[\"{dir}\"],"),
        "\"conditions\":\"all\",".to_owned(),
        // The changed files of the package itself.
        "\"conditionNames\":[],".to_owned(),
        // The fields by which the selection enters a package without `exports`.
        "\"mainFields\":[\"browser\",\"module\",\"jsnext:main\",\"jsnext\",\"main\"],".to_owned(),
        format!("\"changed\":[{}]}}}}}}", list(changed)),
    ]
    .concat()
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

/// A base that is another commit than the one checked out, and no file that
/// differs from it (a change and the commit that takes it back): the
/// comparison was made, and no test is affected. That is not the run
/// without a change against the commit that is checked out, which runs
/// every test.
#[test]
fn no_changed_file_against_another_commit_selects_no_test() {
    let fixture = fixture();
    let dir = fixture.path();
    let full = full_plan(dir);
    let original = fs::read_to_string(dir.join("packages/math/src/add.js")).unwrap();
    edit(dir, "packages/math/src/add.js");
    commit(dir);
    fs::write(dir.join("packages/math/src/add.js"), original).unwrap();
    commit(dir);

    // Against the commit before both: the same tree.
    let base = [("TURBO_SCM_BASE", "HEAD~2")];
    let reverted = plan(dir, &base);
    assert!(
        reverted
            .stderr
            .contains("affected tests: no file differs from the base of the changes"),
        "{}",
        reverted.stderr
    );
    for task in ["math#test", "dates#test", "web#test"] {
        assert_ne!(reverted.hash(task), full.hash(task), "{task} is narrowed");
    }
    let output = turbo(dir, &RUN, &base);
    let log = combined(&output);
    assert!(output.status.success(), "run failed: {log}");
    assert!(
        log.contains("runner=jest dir=math selection={"),
        "math is handed a document: {log}"
    );
    assert!(!log.contains("dir=math selection=none"), "{log}");
    let document = task_document(dir, "math#test", &base).expect("a document for math");
    assert_eq!(document["files"], serde_json::json!([]), "{document}");
    assert_eq!(
        document["unselected"],
        serde_json::json!([
            "packages/math/test/add.test.js",
            "packages/math/test/mul.test.js"
        ]),
        "{document}"
    );

    // Against the commit that is checked out: nothing to narrow with, and
    // nothing said.
    let clean = plan(dir, &[]);
    assert!(
        !clean.stderr.contains("affected tests:"),
        "{}",
        clean.stderr
    );
    for task in TASKS {
        assert_eq!(clean.hash(task), full.hash(task), "{task}");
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
    assert_eq!(one.command("web#test"), "vitest run");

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

/// Another version of the runner (in the manifest that declares it, in the
/// lockfile) and another entry of the task in `turbo.json` change what
/// every test of the task runs with. The selection follows them: no test
/// file of such a task is dropped. A change of a manifest that reaches no
/// test narrows as any other change.
#[test]
fn a_changed_runner_version_or_task_entry_runs_the_tests() {
    let jest_tasks = ["math#test", "dates#test"];
    for (file, from, to, tasks) in [
        (
            "packages/math/package.json",
            "\"jest\": \"29.7.0\"",
            "\"jest\": \"29.6.0\"",
            &["math#test"][..],
        ),
        (
            "package-lock.json",
            "\"node_modules/jest\": {\n      \"version\": \"29.7.0\"",
            "\"node_modules/jest\": {\n      \"version\": \"29.6.0\"",
            &jest_tasks[..],
        ),
        (
            "turbo.json",
            "\"test\": {}",
            "\"test\": { \"outputs\": [] }",
            &TASKS[..],
        ),
    ] {
        let fixture = fixture();
        let dir = fixture.path();
        replace(dir, file, from, to);
        for task in tasks {
            assert_eq!(
                dropped(dir, task, &[]),
                Vec::<String>::new(),
                "{file}: {task}"
            );
        }
        // The file is accounted for: nothing is said about a file that no
        // test reads.
        let planned = plan(dir, &[]);
        assert!(
            !planned.stderr.contains("taken as read by no test"),
            "{file}: {}",
            planned.stderr
        );
    }

    let fixture = fixture();
    let dir = fixture.path();
    edit(dir, "packages/math/src/add.js");
    replace(
        dir,
        "packages/text/package.json",
        "\"private\": true,",
        "\"private\": true,\n  \"description\": \"changed\",",
    );
    assert_eq!(
        dropped(dir, "math#test", &[]),
        ["packages/math/test/mul.test.js"]
    );
}

/// Pass-through arguments reach the runner and can make it another run
/// (`--config`): they are part of the task's hash, and the task is handed
/// the document of the run the selection speaks for, which the plugin
/// compares with the run it is in. The switch `TURBO_AFFECTED_TESTS=0`
/// leaves every task alone.
#[test]
fn pass_through_arguments_keep_the_document_and_the_switch_narrows_nothing() {
    let fixture = fixture();
    let dir = fixture.path();
    edit(dir, "packages/math/src/add.js");
    let plain = plan(dir, &[]);
    assert!(!plain.selections.is_empty());

    let with_arguments = plan_with(dir, &["--ci"], &[]);
    let full = plan_with(dir, &["--ci"], &[("TURBO_AFFECTED_TESTS", "0")]);
    // The same document: it says nothing of the arguments.
    assert_eq!(with_arguments.selections, plain.selections);
    for task in plain.selections.keys() {
        assert_ne!(with_arguments.hash(task), full.hash(task), "{task}");
        assert_ne!(with_arguments.hash(task), plain.hash(task), "{task}");
    }
    assert_eq!(
        run_differs(dir, "math#test", &["--config", "jest.e2e.config.js"]),
        Some((
            "packages/math".to_owned(),
            "packages/math/jest.config.js".to_owned()
        ))
    );
    for off in ["0", "false", "off"] {
        let switched = plan(dir, &[("TURBO_AFFECTED_TESTS", off)]);
        assert!(switched.selections.is_empty(), "{off}");
        assert!(!switched.stderr.contains("affected tests:"), "{off}");
    }
}

/// A selection the user hands the runners (`TURBO_TRACE_SELECTION` set for
/// `turbo`): `turbo run` makes none, and the digest of the user's document
/// is part of the hash of every script of the run, whatever the script
/// starts. A task that declares the variable in its `env` has the value in
/// its hash and is left as it is.
#[test]
fn a_selection_of_the_user_is_hashed_for_every_script() {
    let fixture = fixture();
    let dir = fixture.path();
    edit(dir, "packages/math/src/add.js");
    let full = full_plan(dir);
    let document = |name: &str, unselected: &str| {
        write(
            dir,
            &format!(".git/trace-cache-home/{name}"),
            &format!(
                "{{\"version\":1,\"runAll\":false,\"runWhole\":[],\"files\":[],\"unselected\":[\"\
                 {unselected}\"],\"total\":1}}\n"
            ),
        );
        cache_home(dir).join(name).to_str().unwrap().to_owned()
    };
    let one = document("one.json", "packages/math/test/mul.test.js");
    let other = document("other.json", "packages/math/test/add.test.js");

    let planned = plan(dir, &[("TURBO_TRACE_SELECTION", one.as_str())]);
    assert!(
        !planned.stderr.contains("affected tests:"),
        "the run makes no selection: {}",
        planned.stderr
    );
    assert_eq!(planned.selections.keys().collect::<Vec<_>>(), TASKS);
    for task in TASKS {
        assert_ne!(planned.hash(task), full.hash(task), "{task}");
        assert_eq!(planned.selections[task].0, one, "{task}");
    }
    // The same document is the same hash, another document another one.
    let again = plan(dir, &[("TURBO_TRACE_SELECTION", one.as_str())]);
    let another = plan(dir, &[("TURBO_TRACE_SELECTION", other.as_str())]);
    for task in TASKS {
        assert_eq!(again.hash(task), planned.hash(task), "{task}");
        assert_ne!(another.hash(task), planned.hash(task), "{task}");
    }
    // A document that cannot be read: the plugin runs every test.
    let unreadable = plan(
        dir,
        &[("TURBO_TRACE_SELECTION", "/nonexistent/selection.json")],
    );
    assert!(unreadable.selections.is_empty());
    for task in TASKS {
        assert_eq!(unreadable.hash(task), full.hash(task), "{task}");
    }

    // The variable declared in `env`, as a repository that hands the runners
    // a selection itself does: its value is in the hash, and nothing is
    // added. The same value is the same hash, whatever the document holds.
    replace(
        dir,
        "turbo.json",
        "\"test\": {}",
        "\"test\": { \"env\": [\"TURBO_TRACE_SELECTION\"] }",
    );
    let declared = plan(dir, &[("TURBO_TRACE_SELECTION", one.as_str())]);
    assert!(declared.selections.is_empty(), "{:?}", declared.selections);
    fs::copy(&other, &one).unwrap();
    let rewritten = plan(dir, &[("TURBO_TRACE_SELECTION", one.as_str())]);
    let renamed = plan(dir, &[("TURBO_TRACE_SELECTION", other.as_str())]);
    for task in TASKS {
        assert_eq!(rewritten.hash(task), declared.hash(task), "{task}");
        assert_ne!(renamed.hash(task), declared.hash(task), "{task}");
    }
}

/// A changed file that nothing in the graph reads, where a tool can read it
/// without an import, leaves the task of its package with every test: a
/// data file, a file directly in the package's directory. One directly in
/// the root directory leaves every task. Documentation does not, and a
/// source file further down that no test loads does not.
#[test]
fn a_changed_file_without_a_reader_narrows_nothing_in_its_package() {
    let fixture = fixture();
    let dir = fixture.path();
    write(dir, "packages/dates/data/rates.csv", "day,rate\n");
    write(
        dir,
        "packages/colors/postcss.config.js",
        "module.exports = {};\n",
    );
    write(dir, "apps/web/src/orphan.ts", "export const orphan = 1;\n");
    write(dir, ".swcrc", "{}\n");
    commit(dir);

    edit(dir, "packages/math/src/add.js");
    write(dir, "packages/math/README.md", "# math\n");
    write(dir, "README.md", "# The repository\n");
    write(dir, "apps/web/src/orphan.ts", "export const orphan = 2;\n");
    let planned = plan(dir, &[]);
    for notice in [
        "affected tests: math#test runs 1 of 2 test files",
        "affected tests: web#test runs 0 of 2 test files",
    ] {
        assert!(
            planned.stderr.contains(notice),
            "{notice}: {}",
            planned.stderr
        );
    }

    write(dir, "packages/dates/data/rates.csv", "day,rate\n1,2\n");
    write(
        dir,
        "packages/colors/postcss.config.js",
        "module.exports = { plugins: [] };\n",
    );
    let full = full_plan(dir);
    let planned = plan(dir, &[]);
    for notice in [
        "affected tests: dates#test runs every test: packages/dates/data/rates.csv changed, and \
         nothing says what reads it",
        "affected tests: colors#test runs every test: packages/colors/postcss.config.js changed, \
         and nothing says what reads it",
    ] {
        assert!(
            planned.stderr.contains(notice),
            "{notice}: {}",
            planned.stderr
        );
    }
    for task in ["dates#test", "colors#test"] {
        assert!(!planned.selections.contains_key(task), "{task}");
        assert_eq!(planned.hash(task), full.hash(task), "{task}");
    }
    for task in ["math#test", "web#test", "shapes#test"] {
        assert!(planned.selections.contains_key(task), "{task}");
    }

    // At the top of the repository: the configuration of a tool that takes
    // no part in a test run, and data that no test tool finds by a name,
    // leave the tasks narrowed, and one line says what was assumed.
    write(dir, "knip.json", "{}\n");
    write(dir, "lint-suppressions.json", "{}\n");
    let planned = plan(dir, &[]);
    for task in ["math#test", "web#test", "shapes#test"] {
        assert!(planned.selections.contains_key(task), "{task}");
    }
    assert!(
        planned.stderr.contains(
            "affected tests: knip.json and 1 more changed and nothing reads it: taken as read by \
             no test"
        ),
        "{}",
        planned.stderr
    );
    fs::remove_file(dir.join("knip.json")).unwrap();
    fs::remove_file(dir.join("lint-suppressions.json")).unwrap();

    // The configuration of a tool of the test run does not.
    write(dir, ".swcrc", "{ \"jsc\": {} }\n");
    let full = full_plan(dir);
    let planned = plan(dir, &[]);
    assert!(planned.selections.is_empty(), "{:?}", planned.selections);
    for task in TASKS {
        assert_eq!(planned.hash(task), full.hash(task), "{task}");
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

/// `TURBO_AFFECTED_TESTS=0` makes a run of every test: no document is part
/// of a task's hash. A selection of the user's (`TURBO_TRACE_SELECTION`)
/// must then not reach the runner, in loose environment mode or through
/// `passThroughEnv`, or the result of some of the tests would be replayed
/// for a run of all of them.
#[test]
fn the_switch_withholds_the_users_selection_from_the_runner() {
    for pass_through in [false, true] {
        let fixture = fixture();
        let dir = fixture.path();
        let mut args = vec!["run", "test", "--filter=math"];
        if pass_through {
            replace(
                dir,
                "turbo.json",
                "\"test\": {}",
                "\"test\": { \"passThroughEnv\": [\"TURBO_TRACE_SELECTION\"] }",
            );
            commit(dir);
        } else {
            args.push("--env-mode=loose");
        }
        let document = cache_home(dir).join("selection.json");
        write(
            dir,
            ".git/trace-cache-home/selection.json",
            "{\"version\":1,\"runAll\":false,\"runWhole\":[],\"files\":[\"packages/math/test/add.\
             test.js\"],\"unselected\":[\"packages/math/test/mul.test.js\"],\"total\":2}\n",
        );
        let run = |env: &[(&str, &str)]| {
            let output = turbo(dir, &args, env);
            let log = combined(&output);
            assert!(output.status.success(), "run failed: {log}");
            log
        };

        // Without the switch the runner reads the user's selection.
        let narrowed = run(&[("TURBO_TRACE_SELECTION", document.to_str().unwrap())]);
        assert!(
            narrowed.contains("\"unselected\":[\"packages/math/test/mul.test.js\"]"),
            "pass_through={pass_through}: {narrowed}"
        );
        let switched = run(&[
            ("TURBO_TRACE_SELECTION", document.to_str().unwrap()),
            ("TURBO_AFFECTED_TESTS", "0"),
        ]);
        assert!(
            switched.contains("cache miss"),
            "pass_through={pass_through}: {switched}"
        );
        assert!(
            switched.contains("runner=jest dir=math selection=none"),
            "the runner is handed no selection: pass_through={pass_through}: {switched}"
        );
        // The same files and every test: the same run.
        let full = run(&[("TURBO_AFFECTED_TESTS", "0")]);
        assert!(
            full.contains("cache hit"),
            "pass_through={pass_through}: {full}"
        );
        assert!(
            full.contains("runner=jest dir=math selection=none"),
            "pass_through={pass_through}: {full}"
        );
    }
}

/// The test files that the document of `task` lists as not selected, in a
/// dry run of `turbo run test` with `env`: the files its runner drops. Empty
/// when the task is handed no document.
fn dropped(dir: &Path, task: &str, env: &[(&str, &str)]) -> Vec<String> {
    let output = turbo(dir, &["run", "test", "--dry-run=json"], env);
    assert!(output.status.success(), "dry run failed: {output:?}");
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("dry-run emits JSON");
    let planned = json["tasks"]
        .as_array()
        .expect("tasks array")
        .iter()
        .find(|planned| planned["taskId"] == task)
        .unwrap_or_else(|| panic!("no task {task}"));
    let Some(path) = planned["testSelection"]["path"].as_str() else {
        return Vec::new();
    };
    let document: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    document["unselected"]
        .as_array()
        .expect("unselected")
        .iter()
        .map(|file| file.as_str().unwrap().to_owned())
        .collect()
}

/// The document that `task` is handed in a dry run of `turbo run test` with
/// `env`, if it is handed one.
fn task_document(dir: &Path, task: &str, env: &[(&str, &str)]) -> Option<serde_json::Value> {
    let output = turbo(dir, &["run", "test", "--dry-run=json"], env);
    assert!(output.status.success(), "dry run failed: {output:?}");
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("dry-run emits JSON");
    let planned = json["tasks"]
        .as_array()
        .expect("tasks array")
        .iter()
        .find(|planned| planned["taskId"] == task)
        .unwrap_or_else(|| panic!("no task {task}"));
    let path = planned["testSelection"]["path"].as_str()?;
    Some(serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap())
}

/// What the document of `task` says the selection read of the run of
/// `runner`: the files, the directories and the preloaded files. `None`
/// when the task is handed no document.
fn reading(
    dir: &Path,
    task: &str,
    runner: &str,
    env: &[(&str, &str)],
) -> Option<(Vec<String>, Vec<String>, Vec<String>)> {
    let document = task_document(dir, task, env)?;
    let run = &document["assumptions"][runner];
    let list = |key: &str| -> Vec<String> {
        run[key]
            .as_array()
            .unwrap_or_else(|| panic!("{key} of {document}"))
            .iter()
            .map(|path| path.as_str().unwrap().to_owned())
            .collect()
    };
    Some((list("inputs"), list("directories"), list("preloads")))
}

/// Whether the runner of `task` drops a test file in a run whose resolved
/// configuration names `path`, a file or a directory of the repository.
///
/// It does not when the task is handed no document, when the document
/// lists no file as not selected, and when the document does not list
/// `path` among what the selection read of the run: the plugin checks the
/// configuration the runner resolved against that reading and keeps every
/// test file for a path that is not in it (the tests of `@turbo/trace` show
/// that with the real runners).
fn drops_in_a_run_that_names(
    dir: &Path,
    task: &str,
    runner: &str,
    env: &[(&str, &str)],
    path: &str,
) -> bool {
    if dropped(dir, task, env).is_empty() {
        return false;
    }
    let (inputs, directories, _) = reading(dir, task, runner, env).expect("a document");
    inputs
        .iter()
        .chain(&directories)
        .any(|listed| listed == path)
}

/// The run that the document of `task` says it was made for, in a dry run
/// of `turbo run test` with the pass-through arguments `arguments`: the
/// directory and the configuration file of the one runner of the task.
/// `None` when the task is handed no document.
///
/// A script that starts another run (another configuration, a setup file
/// or a preloaded module the document does not list) keeps every test
/// file: the plugin compares, in the runner. The tests of `@turbo/trace`
/// run these scripts with the real runners.
fn run_differs(dir: &Path, task: &str, arguments: &[&str]) -> Option<(String, String)> {
    let mut args = vec!["run", "test", "--dry-run=json"];
    if !arguments.is_empty() {
        args.push("--");
        args.extend_from_slice(arguments);
    }
    let output = turbo(dir, &args, &[]);
    assert!(output.status.success(), "dry run failed: {output:?}");
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("dry-run emits JSON");
    let planned = json["tasks"]
        .as_array()
        .expect("tasks array")
        .iter()
        .find(|planned| planned["taskId"] == task)
        .unwrap_or_else(|| panic!("no task {task}"));
    let path = planned["testSelection"]["path"].as_str()?;
    let document: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(document["version"], 3, "{document}");
    let assumptions = document["assumptions"].as_object().expect("assumptions");
    assert_eq!(assumptions.len(), 1, "{document}");
    let run = assumptions.values().next().unwrap();
    Some((
        run["cwd"].as_str().unwrap().to_owned(),
        run["config"].as_str().unwrap().to_owned(),
    ))
}

/// The run of jest in `packages/math` with the package's own configuration.
fn the_run_of_math() -> Option<(String, String)> {
    Some((
        "packages/math".to_owned(),
        "packages/math/jest.config.js".to_owned(),
    ))
}

/// Replaces `from` with `to` in `file`.
fn replace(dir: &Path, file: &str, from: &str, to: &str) {
    let text = fs::read_to_string(dir.join(file)).unwrap();
    assert!(text.contains(from), "{file} holds {from}");
    write(dir, file, &text.replacen(from, to, 1));
}

/// A second jest configuration of `packages/math` that loads the plugin and
/// a setup file of its own, for the same test files.
fn second_configuration(dir: &Path) {
    write(
        dir,
        "packages/math/jest.alt.config.js",
        &format!(
            "{JEST_WITH_PLUGIN}module.exports = withTurboTrace({{ testEnvironment: \"node\", \
             testMatch: [\"<rootDir>/test/**/*.test.js\"], setupFilesAfterEnv: \
             [\"<rootDir>/alt-setup.js\"] }});\n"
        ),
    );
    write(
        dir,
        "packages/math/alt-setup.js",
        "global.ALT = \"good\";\n",
    );
}

/// The script names another configuration, in any way jest reads: bundled
/// short options, `-c=`, a quoted option, the long option. With real jest
/// 29.7.0 a change of the second configuration's setup file that fails
/// every test left a task green that was narrowed for the package's own
/// configuration: 0 of 3 files ran.
///
/// No test file is dropped for that change. And the words of the script
/// are not what keeps them: for any change, the document says which run it
/// was made for, the package's own configuration, and the plugin drops
/// nothing in another run.
#[test]
fn another_configuration_named_in_the_script_is_not_the_run_of_the_document() {
    for script in [
        "jest -ic jest.alt.config.js",
        "jest -c=jest.alt.config.js",
        "jest \\\"--config\\\" jest.alt.config.js",
        "jest --config jest.alt.config.js",
    ] {
        let fixture = fixture();
        let dir = fixture.path();
        replace(
            dir,
            "packages/math/package.json",
            "\"test\": \"jest\"",
            &format!("\"test\": \"{script}\""),
        );
        second_configuration(dir);
        commit(dir);
        write(dir, "packages/math/alt-setup.js", "global.ALT = \"bad\";\n");
        assert_eq!(
            dropped(dir, "math#test", &[]),
            Vec::<String>::new(),
            "{script}"
        );

        commit(dir);
        edit(dir, "packages/math/src/add.js");
        assert_eq!(
            run_differs(dir, "math#test", &[]),
            the_run_of_math(),
            "{script}"
        );
    }
}

/// The script hands jest a setup file (`--setupFilesAfterEnv`): every test
/// file of the package runs with it, and so it does with the argument after
/// `--`. With real jest a change of the setup file that fails every test
/// left the task green. No test file is dropped for that change, and for
/// any other change the document is made for the run without the setup
/// file.
#[test]
fn a_changed_setup_file_of_the_command_runs_the_tests() {
    let fixture = fixture();
    let dir = fixture.path();
    replace(
        dir,
        "packages/math/package.json",
        "\"test\": \"jest\"",
        "\"test\": \"jest --setupFilesAfterEnv ./extra-setup.js\"",
    );
    write(
        dir,
        "packages/math/extra-setup.js",
        "global.EXTRA = \"good\";\n",
    );
    commit(dir);
    write(
        dir,
        "packages/math/extra-setup.js",
        "global.EXTRA = \"bad\";\n",
    );
    assert_eq!(dropped(dir, "math#test", &[]), Vec::<String>::new());

    commit(dir);
    edit(dir, "packages/math/src/add.js");
    assert_eq!(run_differs(dir, "math#test", &[]), the_run_of_math());
    assert_eq!(
        run_differs(
            dir,
            "math#test",
            &["--setupFilesAfterEnv", "./extra-setup.js"]
        ),
        the_run_of_math()
    );
}

/// The script preloads a module into the runner (`NODE_OPTIONS=--require`).
/// No test file is dropped for a change of the module, and for any other
/// change the document lists no preloaded module.
#[test]
fn a_changed_preloaded_module_runs_the_tests() {
    let fixture = fixture();
    let dir = fixture.path();
    replace(
        dir,
        "packages/math/package.json",
        "\"test\": \"jest\"",
        "\"test\": \"NODE_OPTIONS=--require=./pre.js jest\"",
    );
    write(
        dir,
        "packages/math/pre.js",
        "process.env.PRELOADED = \"good\";\n",
    );
    commit(dir);
    write(
        dir,
        "packages/math/pre.js",
        "process.env.PRELOADED = \"bad\";\n",
    );
    assert_eq!(dropped(dir, "math#test", &[]), Vec::<String>::new());

    commit(dir);
    edit(dir, "packages/math/src/add.js");
    assert_eq!(run_differs(dir, "math#test", &[]), the_run_of_math());
    // The selection takes the module as an input of every test: the
    // document lists it, and the plugin lets the run preload it.
    let (inputs, _, preloads) = reading(dir, "math#test", "jest", &[]).unwrap();
    assert_eq!(preloads, ["packages/math/pre.js"]);
    assert!(
        inputs.contains(&"packages/math/pre.js".to_owned()),
        "{inputs:?}"
    );
}

/// The words of a script do not decide whether its task is narrowed:
/// variables in front of the runner, the package's own configuration by
/// name, a flag with a value, a report. Each of these scripts starts jest
/// in its package, and its task gets the document of the package.
#[test]
fn a_script_with_words_of_its_own_is_narrowed() {
    for script in [
        "TS_NODE_PROJECT=tsconfig.test.json DEBUG=1 jest",
        "jest --config jest.config.js",
        "jest --coverage --maxWorkers=50%",
        "jest --ci --reporters=default --testTimeout 10000 test/add.test.js",
    ] {
        let fixture = fixture();
        let dir = fixture.path();
        replace(
            dir,
            "packages/math/package.json",
            "\"test\": \"jest\"",
            &format!("\"test\": \"{script}\""),
        );
        commit(dir);
        edit(dir, "packages/math/src/add.js");

        assert_eq!(
            run_differs(dir, "math#test", &[]),
            the_run_of_math(),
            "{script}"
        );
        assert_eq!(
            dropped(dir, "math#test", &[]),
            ["packages/math/test/mul.test.js"],
            "{script}"
        );
    }
}

/// A script of the root package that runs the tasks of the packages
/// (`turbo run test`), and a package whose script starts a runner the
/// selection lists no test files of, leave the jest and vitest tasks of
/// the other packages narrowed: a directory runs whole for the runner that
/// cannot be narrowed there, not for every runner.
#[test]
fn a_root_script_and_another_runner_leave_the_other_tasks_narrowed() {
    let fixture = fixture();
    let dir = fixture.path();
    replace(
        dir,
        "package.json",
        "\"private\": true,",
        "\"private\": true,\n  \"scripts\": { \"test\": \"turbo run test\", \"unit-test\": \
         \"turbo run test\" },",
    );
    replace(
        dir,
        "packages/plain/package.json",
        "\"test\": \"vitest run\"",
        "\"test\": \"mocha\"",
    );
    replace(
        dir,
        "packages/dates/package.json",
        "\"test\": \"echo checked && jest\"",
        "\"test\": \"jest && playwright test\"",
    );
    commit(dir);
    edit(dir, "packages/math/src/add.js");

    assert_eq!(
        dropped(dir, "math#test", &[]),
        ["packages/math/test/mul.test.js"]
    );
    // A Playwright run next to the jest run of one script.
    assert_eq!(
        dropped(dir, "dates#test", &[]),
        [
            "packages/dates/test/day.test.js",
            "packages/dates/test/week.test.js"
        ]
    );
    assert_eq!(dropped(dir, "web#test", &[]).len(), 2);
}

/// jest transforms every file with babel-jest, which reads the package's
/// `babel.config.js`. The file is an input of the task: without the plugin
/// its change runs every test.
#[test]
fn a_changed_babel_configuration_runs_the_tests() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/math/babel.config.js",
        "module.exports = { plugins: [] };\n",
    );
    commit(dir);
    write(
        dir,
        "packages/math/babel.config.js",
        "module.exports = { plugins: [() => ({ visitor: { NumericLiteral(path) { path.node.value \
         += 1; } } })] };\n",
    );

    assert_eq!(dropped(dir, "math#test", &[]), Vec::<String>::new());
}

/// The runner of the root package collects the test files of every package
/// and runs them with a setup file of its own. The document of the root's
/// task lists the test files of the packages, selected as tests of their
/// own packages' runners. The same holds for a package inside a package.
#[test]
fn a_runner_that_collects_the_tests_of_other_packages_runs_them_for_its_own_setup() {
    let fixture = fixture();
    let dir = fixture.path();
    replace(
        dir,
        "package.json",
        "\"private\": true,",
        "\"private\": true,\n  \"scripts\": { \"test\": \"jest\" },",
    );
    replace(
        dir,
        "turbo.json",
        "\"test\": {}",
        "\"test\": {},\n    \"//#test\": {}",
    );
    write(
        dir,
        "jest.config.js",
        &format!(
            "{JEST_WITH_PLUGIN}module.exports = withTurboTrace({{ testEnvironment: \"node\", \
             testMatch: [\"<rootDir>/packages/*/test/**/*.test.js\"], setupFilesAfterEnv: \
             [\"<rootDir>/root-setup.js\"] }});\n"
        ),
    );
    write(dir, "root-setup.js", "global.FLAG = \"good\";\n");
    commit(dir);
    write(dir, "root-setup.js", "global.FLAG = \"bad\";\n");

    let dropped = dropped(dir, "//#test", &[]);
    assert!(
        !dropped
            .iter()
            .any(|file| file.starts_with("packages/math/")),
        "{dropped:?}"
    );
}

/// A test of `math` loads the build output of `dates` (`main` is
/// `dist/index.js`, written by the `build` script, ignored by git), and the
/// task depends on `^build`. A change of the source of `dates` gives the
/// task of `math` another hash, and without the plugin every test of it
/// runs after the build. With real jest the task stayed green with 0 of 3
/// files, with the output present and with it absent.
#[test]
fn a_test_of_the_build_output_of_a_changed_dependency_runs() {
    let fixture = fixture();
    let dir = fixture.path();
    replace(
        dir,
        "packages/dates/package.json",
        "\"scripts\": {",
        "\"main\": \"dist/index.js\",\n  \"scripts\": {\n    \"build\": \"node build.js\",",
    );
    write(
        dir,
        "packages/dates/build.js",
        "const fs = require(\"node:fs\");\nfs.mkdirSync(\"dist\", { recursive: true \
         });\nfs.copyFileSync(\"src/day.js\", \"dist/index.js\");\n",
    );
    replace(
        dir,
        "packages/math/package.json",
        "\"devDependencies\": {",
        "\"dependencies\": { \"dates\": \"*\" },\n  \"devDependencies\": {",
    );
    write(
        dir,
        "packages/math/test/day.test.js",
        "const { day } = require(\"dates\");\ntest(\"day\", () => { expect(day(new \
         Date(0))).toBe(4); });\n",
    );
    replace(
        dir,
        "turbo.json",
        "\"test\": {}",
        "\"test\": { \"dependsOn\": [\"^build\"] },\n    \"build\": { \"outputs\": [\"dist/**\"] }",
    );
    let ignored = fs::read_to_string(dir.join(".gitignore")).unwrap();
    write(dir, ".gitignore", &format!("{ignored}dist/\n"));
    // As after an install and a build.
    std::os::unix::fs::symlink("../packages/dates", dir.join("node_modules/dates")).unwrap();
    fs::create_dir_all(dir.join("packages/dates/dist")).unwrap();
    fs::copy(
        dir.join("packages/dates/src/day.js"),
        dir.join("packages/dates/dist/index.js"),
    )
    .unwrap();
    commit(dir);
    edit(dir, "packages/dates/src/day.js");

    let dropped = dropped(dir, "math#test", &[]);
    assert!(
        !dropped.contains(&"packages/math/test/day.test.js".to_owned()),
        "{dropped:?}"
    );
}

/// The task declares an environment variable (`env`), and the run has
/// another value for it than the runs before: the task's hash changes, and
/// without the plugin every test runs with the new value. The selection is
/// made from the changed files alone. With real jest a test that fails for
/// the new value did not run (0 of 3 files) and the task was cached green.
#[test]
#[ignore = "an assumption, stated in the reference: the tests that are not selected passed at the \
            base of the changes in the same environment"]
fn a_declared_environment_variable_is_not_a_file_change() {
    let fixture = fixture();
    let dir = fixture.path();
    replace(
        dir,
        "turbo.json",
        "\"test\": {}",
        "\"test\": { \"env\": [\"MODE\"] }",
    );
    commit(dir);
    edit(dir, "packages/dates/src/day.js");

    let before = plan(dir, &[("MODE", "a"), ("TURBO_AFFECTED_TESTS", "0")]);
    let after = plan(dir, &[("MODE", "b"), ("TURBO_AFFECTED_TESTS", "0")]);
    assert_ne!(before.hash("math#test"), after.hash("math#test"));
    // No result exists for `MODE=b`: nothing says the tests pass with it.
    assert_eq!(
        dropped(dir, "math#test", &[("MODE", "b")]),
        Vec::<String>::new()
    );
}

/// As `a_result_of_the_users_selection_is_no_cache_hit_for_a_full_run`,
/// for the tasks the run does not narrow itself: with pass-through
/// arguments, and with a script that names a configuration. The runner
/// reads the user's selection all the same.
#[test]
fn a_result_of_the_users_selection_is_no_cache_hit_for_a_full_run_of_a_task_left_alone() {
    for named in [false, true] {
        let fixture = fixture();
        let dir = fixture.path();
        let mut args = vec!["run", "test", "--filter=math"];
        if named {
            replace(
                dir,
                "packages/math/package.json",
                "\"test\": \"jest\"",
                "\"test\": \"jest --config jest.alt.config.js\"",
            );
            second_configuration(dir);
            commit(dir);
        } else {
            args.extend_from_slice(&["--", "--ci"]);
        }
        let document = cache_home(dir).join("selection.json");
        write(
            dir,
            ".git/trace-cache-home/selection.json",
            "{\"version\":1,\"runAll\":false,\"runWhole\":[],\"files\":[\"packages/math/test/add.\
             test.js\"],\"unselected\":[\"packages/math/test/mul.test.js\"],\"total\":2}\n",
        );
        let run = |env: &[(&str, &str)]| {
            let output = turbo(dir, &args, env);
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
        assert!(full.contains("cache miss"), "named={named}: {full}");
    }
}

/// The configuration of jest in `packages/math`, with `rest` as further
/// keys of the object handed to the plugin.
fn jest_config(rest: &str) -> String {
    format!(
        "{JEST_WITH_PLUGIN}const path = require(\"node:path\");\nconst fs = \
         require(\"node:fs\");\nmodule.exports = withTurboTrace({{ testEnvironment: \"node\", \
         testMatch: [\"<rootDir>/test/**/*.test.js\"], {rest} }});\n"
    )
}

/// The configuration of vitest in `packages/colors`, with `rest` as further
/// keys of `test`.
fn vitest_config(rest: &str) -> String {
    format!(
        "import {{ readdirSync }} from \"node:fs\";\nimport {{ turboTrace }} from \
         \"@turbo/trace/vitest\";\nimport {{ defineConfig }} from \"vitest/config\";\nexport \
         default defineConfig({{ plugins: [turboTrace()], test: {{ include: \
         [\"test/**/*.test.ts\"], {rest} }} }});\n"
    )
}

/// A configuration spreads the object of a file it requires, and that file
/// joins the path of a setup file from the parts of an array. Jest runs
/// the setup file in every test: no test file is dropped for a change of
/// it, whether the selection read the path or not.
#[test]
fn a_setup_file_joined_from_a_spread_array_runs_the_tests() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/math/jest.config.js",
        &format!(
            "{JEST_WITH_PLUGIN}const base = require(\"./config/jest.base.js\");\nmodule.exports = \
             withTurboTrace({{ ...base }});\n"
        ),
    );
    write(
        dir,
        "packages/math/config/jest.base.js",
        "const path = require(\"node:path\");\nconst dir = [\"..\", \"support\"];\nmodule.exports \
         = { testEnvironment: \"node\", testMatch: [\"<rootDir>/test/**/*.test.js\"], setupFiles: \
         [path.join(__dirname, ...dir, \"setup.js\")] };\n",
    );
    write(
        dir,
        "packages/math/support/setup.js",
        "global.MODE = \"good\";\n",
    );
    commit(dir);
    write(
        dir,
        "packages/math/support/setup.js",
        "global.MODE = \"bad\";\n",
    );

    assert!(!drops_in_a_run_that_names(
        dir,
        "math#test",
        "jest",
        &[],
        "packages/math/support/setup.js"
    ));
}

/// The setup files of vitest are the files of a directory, listed when the
/// configuration is read. No test file is dropped for a change of one.
#[test]
fn the_setup_files_of_a_directory_run_the_tests_of_vitest() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/colors/vitest.config.ts",
        &vitest_config("setupFiles: readdirSync(\"support\").map((name) => \"./support/\" + name)"),
    );
    write(
        dir,
        "packages/colors/support/setup.ts",
        "(globalThis as any).MODE = \"good\";\n",
    );
    commit(dir);
    write(
        dir,
        "packages/colors/support/setup.ts",
        "(globalThis as any).MODE = \"bad\";\n",
    );

    assert!(!drops_in_a_run_that_names(
        dir,
        "colors#test",
        "vitest",
        &[],
        "packages/colors/support/setup.ts"
    ));
}

/// The setup file of vitest is named by an environment variable. The
/// run resolves it into its configuration, and the selection did not read
/// it there: no test file is dropped.
#[test]
fn a_setup_file_named_by_a_variable_runs_the_tests_of_vitest() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/colors/vitest.config.ts",
        &vitest_config("setupFiles: process.env.SETUP_FILE ? [process.env.SETUP_FILE] : []"),
    );
    write(
        dir,
        "packages/colors/support/setup.ts",
        "(globalThis as any).MODE = \"good\";\n",
    );
    commit(dir);
    write(
        dir,
        "packages/colors/support/setup.ts",
        "(globalThis as any).MODE = \"bad\";\n",
    );

    assert!(!drops_in_a_run_that_names(
        dir,
        "colors#test",
        "vitest",
        &[("SETUP_FILE", "./support/setup.ts")],
        "packages/colors/support/setup.ts"
    ));
}

/// Jest finds a module without a path in the directories of `modulePaths`
/// and `moduleDirectories`. A test that requires such a module runs for a
/// change of it.
#[test]
fn a_module_of_a_configured_directory_runs_the_test_that_requires_it() {
    for key in [
        "modulePaths: [\"<rootDir>/support\"]",
        "moduleDirectories: [\"node_modules\", \"support\"]",
    ] {
        let fixture = fixture();
        let dir = fixture.path();
        write(dir, "packages/math/jest.config.js", &jest_config(key));
        write(
            dir,
            "packages/math/support/flagmod.js",
            "module.exports = \"good\";\n",
        );
        write(
            dir,
            "packages/math/test/flag.test.js",
            "test(\"flag\", () => { expect(require(\"flagmod\")).toBe(\"good\"); });\n",
        );
        commit(dir);
        write(
            dir,
            "packages/math/support/flagmod.js",
            "module.exports = \"bad\";\n",
        );

        // Jest resolves the directory into its configuration: a run that
        // names a directory the selection did not read keeps every test.
        assert!(
            !drops_in_a_run_that_names(dir, "math#test", "jest", &[], "packages/math/support"),
            "{key}"
        );
    }
}

/// Jest loads a snapshot serializer of the configuration into every test.
#[test]
fn a_changed_snapshot_serializer_runs_the_tests() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/math/jest.config.js",
        &jest_config("snapshotSerializers: [\"<rootDir>/support/serializer.js\"]"),
    );
    write(
        dir,
        "packages/math/support/serializer.js",
        "module.exports = { test: () => false, print: () => \"\" };\n",
    );
    commit(dir);
    write(
        dir,
        "packages/math/support/serializer.js",
        "throw new Error(\"bad\");\n",
    );

    assert_eq!(dropped(dir, "math#test", &[]), Vec::<String>::new());
}

/// Babel reads a `.babelrc.js` in the directory of a file it compiles. In
/// a directory of the package it is a changed file that nothing in the
/// graph reads: every test runs, as for one at the top of the package.
#[test]
fn a_changed_babel_configuration_in_a_directory_runs_the_tests() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/math/src/.babelrc.js",
        "module.exports = {};\n",
    );
    commit(dir);
    write(
        dir,
        "packages/math/src/.babelrc.js",
        "module.exports = { plugins: [() => ({ visitor: { NumericLiteral(path) { path.node.value \
         += 1; } } })] };\n",
    );

    assert_eq!(dropped(dir, "math#test", &[]), Vec::<String>::new());
}

/// The same for a `.babelrc.js` that the change adds.
#[test]
fn a_new_babel_configuration_in_a_directory_runs_the_tests() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/math/src/.babelrc.js",
        "module.exports = { plugins: [() => ({ visitor: { NumericLiteral(path) { path.node.value \
         += 1; } } })] };\n",
    );

    assert_eq!(dropped(dir, "math#test", &[]), Vec::<String>::new());
}

/// A module that is preloaded from an installed package reads a file of
/// the package it runs in (`config/values.json`): a data file in a
/// directory of the package that nothing in the graph reads. Every test of
/// the package runs for a change of it. (The plugin lets a run preload an
/// installed package only when its options vouch for the package.)
#[test]
fn a_changed_file_that_a_preloaded_package_reads_runs_the_tests() {
    let fixture = fixture();
    let dir = fixture.path();
    replace(
        dir,
        "packages/math/package.json",
        "\"test\": \"jest\"",
        "\"test\": \"NODE_OPTIONS=--require=envload jest\"",
    );
    write(
        dir,
        "packages/math/config/values.json",
        "{ \"VALUE\": \"good\" }\n",
    );
    commit(dir);
    write(
        dir,
        "packages/math/config/values.json",
        "{ \"VALUE\": \"bad\" }\n",
    );

    assert_eq!(dropped(dir, "math#test", &[]), Vec::<String>::new());
}

/// A package manager copies a `file:` dependency on a directory of the
/// repository into `node_modules`: its real path is an installed one, and
/// its code is the repository's. A run that preloads it is not a run in
/// which the plugin drops a test file.
#[test]
fn a_changed_directory_dependency_that_is_preloaded_runs_the_tests() {
    let fixture = fixture();
    let dir = fixture.path();
    replace(
        dir,
        "packages/math/package.json",
        "\"test\": \"jest\"",
        "\"test\": \"NODE_OPTIONS=--require=pre jest\"",
    );
    replace(
        dir,
        "packages/math/package.json",
        "\"devDependencies\": {",
        "\"devDependencies\": {\n    \"pre\": \"file:../../vendor/pre\",",
    );
    write(
        dir,
        "vendor/pre/package.json",
        "{ \"name\": \"pre\", \"version\": \"1.0.0\", \"main\": \"index.js\" }\n",
    );
    write(dir, "vendor/pre/index.js", "process.env.PRE = \"good\";\n");
    commit(dir);
    write(dir, "vendor/pre/index.js", "process.env.PRE = \"bad\";\n");

    // A package is not a file the document can list: the plugin lets a
    // run preload only the files that are listed, or a package that its
    // options vouch for and that a registry answers for, which a `file:`
    // dependency is not.
    if let Some((_, _, preloads)) = reading(dir, "math#test", "jest", &[]) {
        assert_eq!(preloads, Vec::<String>::new());
    }
}

/// Whether the document of `math#test` lists `test/flag.test.js` as not
/// selected: the file its runner would drop.
fn drops_the_flag_test(dir: &Path) -> bool {
    dropped(dir, "math#test", &[])
        .iter()
        .any(|file| file == "packages/math/test/flag.test.js")
}

/// A test of `packages/math` that fails when `expression` is `"bad"`.
fn flag_test(dir: &Path, expression: &str) {
    write(
        dir,
        "packages/math/test/flag.test.js",
        &format!("test(\"flag\", () => {{ expect({expression}).not.toBe(\"bad\"); }});\n"),
    );
}

/// Jest looks for a module without a path in the directories of
/// `NODE_PATH` too. A script that sets the variable runs the test that
/// requires such a module for a change of it.
#[test]
#[ignore = "selection gap, tracked separately: the plugin keeps every file of a run with NODE_PATH \
            in the repository"]
fn a_module_found_through_node_path_runs_the_test_that_requires_it() {
    let fixture = fixture();
    let dir = fixture.path();
    replace(
        dir,
        "packages/math/package.json",
        "\"test\": \"jest\"",
        "\"test\": \"NODE_PATH=src jest\"",
    );
    write(
        dir,
        "packages/math/src/helper.js",
        "module.exports = { v: \"good\" };\n",
    );
    flag_test(dir, "require(\"helper\").v");
    commit(dir);
    write(
        dir,
        "packages/math/src/helper.js",
        "module.exports = { v: \"bad\" };\n",
    );

    assert!(!drops_the_flag_test(dir));
}

/// Jest finds a directory with a `package.json` below its roots, outside
/// `node_modules`, by the name in that manifest. A test that requires the
/// name runs for a change of the directory's code.
#[test]
#[ignore = "selection gap, tracked separately"]
fn a_module_found_by_the_name_of_a_manifest_runs_the_test_that_requires_it() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/math/vendor/widget/package.json",
        "{ \"name\": \"widget\", \"version\": \"1.0.0\", \"main\": \"index.js\" }\n",
    );
    write(
        dir,
        "packages/math/vendor/widget/index.js",
        "module.exports = { v: \"good\" };\n",
    );
    flag_test(dir, "require(\"widget\").v");
    commit(dir);
    write(
        dir,
        "packages/math/vendor/widget/index.js",
        "module.exports = { v: \"bad\" };\n",
    );

    assert!(!drops_the_flag_test(dir));
}

/// A `babel.config.js` names a plugin by the path of a file of the
/// package. Babel runs it on every file jest loads: no test file is
/// dropped for a change of the plugin.
#[test]
#[ignore = "selection gap, tracked separately"]
fn a_changed_plugin_of_the_babel_configuration_runs_the_tests() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/math/babel.config.js",
        "module.exports = { plugins: [\"./tools/babel-plugin.js\"] };\n",
    );
    write(
        dir,
        "packages/math/tools/babel-plugin.js",
        "module.exports = () => ({ visitor: {} });\n",
    );
    commit(dir);
    write(
        dir,
        "packages/math/tools/babel-plugin.js",
        "module.exports = () => ({ visitor: { NumericLiteral(path) { path.node.value += 1; } } \
         });\n",
    );

    assert_eq!(dropped(dir, "math#test", &[]), Vec::<String>::new());
}

/// A test starts a program of its package through a shell
/// (`execSync("node bin/cli.js")`). It runs for a change of the program
/// and of what the program requires.
#[test]
#[ignore = "selection gap, tracked separately"]
fn a_program_that_a_test_starts_through_a_shell_runs_the_test() {
    for changed in ["bin/cli.js", "lib/msg.js"] {
        let fixture = fixture();
        let dir = fixture.path();
        write(
            dir,
            "packages/math/bin/cli.js",
            "console.log(require(\"../lib/msg\").v);\n",
        );
        write(
            dir,
            "packages/math/lib/msg.js",
            "module.exports = { v: \"good\" };\n",
        );
        flag_test(
            dir,
            "require(\"node:child_process\").execSync(\"node bin/cli.js\", { cwd: \
             require(\"node:path\").join(__dirname, \"..\") }).toString().trim()",
        );
        commit(dir);
        let text = fs::read_to_string(dir.join("packages/math").join(changed)).unwrap();
        write(
            dir,
            &format!("packages/math/{changed}"),
            &format!("{text}// changed\n"),
        );

        assert!(!drops_the_flag_test(dir), "{changed}");
    }
}

/// A package of the workspace with the conditions `browser` and `special`
/// in its `exports`, and `packages/math` depending on it.
fn conditional_package(dir: &Path) {
    write(
        dir,
        "packages/cond/package.json",
        "{ \"name\": \"cond\", \"version\": \"1.0.0\", \"private\": true, \"exports\": { \".\": { \
         \"special\": \"./special.js\", \"browser\": \"./browser.js\", \"default\": \
         \"./default.js\" } } }\n",
    );
    for file in ["special", "browser", "default"] {
        write(
            dir,
            &format!("packages/cond/{file}.js"),
            "module.exports = { v: \"good\" };\n",
        );
    }
    replace(
        dir,
        "packages/math/package.json",
        "\"devDependencies\": {",
        "\"devDependencies\": {\n    \"cond\": \"*\",",
    );
    flag_test(dir, "require(\"cond\").v");
}

/// The test environment says which conditions of a package's `exports`
/// jest takes: `customExportConditions` of the configuration, `browser`
/// for jsdom, also when a comment of the test file names the environment.
/// The selection follows the file behind every condition branch of a
/// package of the workspace, so a change behind any branch selects the
/// test, and the document says that every branch was followed: the plugin
/// has no conditions to compare.
#[test]
fn the_document_says_that_every_condition_branch_was_followed() {
    let fixture = fixture();
    let dir = fixture.path();
    conditional_package(dir);
    // As an install links a package of the workspace.
    std::os::unix::fs::symlink("../packages/cond", dir.join("node_modules/cond")).unwrap();
    commit(dir);
    write(
        dir,
        "packages/cond/browser.js",
        "module.exports = { v: \"bad\" };\n",
    );

    let document = task_document(dir, "math#test", &[]).expect("a document");
    let read = &document["assumptions"]["jest"];
    assert_eq!(read["conditions"], serde_json::json!("all"));
    assert_eq!(read["conditionNames"], serde_json::json!([]));
    // The file behind `browser`, which the selection's own conditions do
    // not take, runs the test that requires the package.
    assert!(!drops_the_flag_test(dir));
}

/// A reporter of the repository can fail a run for a test's result. The
/// selection takes one that the configuration names as an input of the
/// project's tests, and the document lists it: the plugin accepts a run
/// with a reporter that is listed.
#[test]
fn a_reporter_of_the_package_is_an_input_of_the_document() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/math/jest.config.js",
        &jest_config("reporters: [\"default\", \"<rootDir>/tools/reporter.js\"]"),
    );
    write(
        dir,
        "packages/math/tools/reporter.js",
        "module.exports = class {};\n",
    );
    commit(dir);
    write(
        dir,
        "packages/math/src/add.js",
        "module.exports = (a, b) => b + a;\n",
    );

    let document = task_document(dir, "math#test", &[]).expect("a document");
    let inputs = document["assumptions"]["jest"]["inputs"]
        .as_array()
        .unwrap();
    assert!(
        inputs
            .iter()
            .any(|file| file == "packages/math/tools/reporter.js"),
        "{inputs:?}"
    );
}

/// `ts-jest` checks the types of every test file it compiles. A
/// declaration file that no file imports (`types/global.d.ts`, included by
/// the `tsconfig.json`) changes whether a test compiles.
#[test]
#[ignore = "selection gap, tracked separately: the plugin keeps every file under ts-jest with type \
            checks"]
fn a_changed_ambient_declaration_runs_the_tests_of_ts_jest() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/math/jest.config.js",
        &format!(
            "{JEST_WITH_PLUGIN}module.exports = withTurboTrace({{ testEnvironment: \"node\", \
             testMatch: [\"<rootDir>/test/**/*.test.ts\"], transform: {{ \"\\\\.ts$\": \
             \"ts-jest\" }} }});\n"
        ),
    );
    write(
        dir,
        "packages/math/tsconfig.json",
        "{ \"compilerOptions\": { \"strict\": true }, \"include\": [\"src\", \"test\", \"types\"] \
         }\n",
    );
    write(
        dir,
        "packages/math/types/global.d.ts",
        "interface Shape { a: number }\n",
    );
    write(
        dir,
        "packages/math/test/ambient.test.ts",
        "test(\"ambient\", () => { const s: Shape = { a: 1 }; expect(s.a).toBe(1); });\n",
    );
    commit(dir);
    write(
        dir,
        "packages/math/types/global.d.ts",
        "interface Shape { a: string }\n",
    );

    assert!(
        !dropped(dir, "math#test", &[])
            .iter()
            .any(|file| file == "packages/math/test/ambient.test.ts")
    );
}

/// `esbuild.jsxInject` of a vite configuration is put in front of every
/// `.tsx` file: an import of a file of the package is an input of every
/// such test.
#[test]
#[ignore = "selection gap, tracked separately: the plugin keeps every file when a string of the \
            configuration imports a file"]
fn a_changed_file_that_the_jsx_injection_imports_runs_the_tests_of_vitest() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/colors/vitest.config.ts",
        "import { turboTrace } from \"@turbo/trace/vitest\";\nimport { defineConfig } from \
         \"vitest/config\";\nexport default defineConfig({ plugins: [turboTrace()], esbuild: { \
         jsxInject: `import \"../src/shim\"` }, test: { include: [\"test/**/*.test.tsx\"] } });\n",
    );
    write(
        dir,
        "packages/colors/src/shim.ts",
        "(globalThis as any).MODE = \"good\";\n",
    );
    write(
        dir,
        "packages/colors/test/flag.test.tsx",
        "import { expect, test } from \"vitest\";\ntest(\"flag\", () => { expect((globalThis as \
         any).MODE).not.toBe(\"bad\"); });\n",
    );
    commit(dir);
    write(
        dir,
        "packages/colors/src/shim.ts",
        "(globalThis as any).MODE = \"bad\";\n",
    );

    assert!(
        !dropped(dir, "colors#test", &[])
            .iter()
            .any(|file| file == "packages/colors/test/flag.test.tsx")
    );
}

/// A helper of an installed package reads a fixture next to the test by a
/// name it computes (`<dir>/__testfixtures__/<name>.input.js`, as the test
/// helpers of codemod tools do). The fixture has the extension of source
/// code and no importer; the test runs for a change of it.
#[test]
#[ignore = "selection gap, tracked separately"]
fn a_changed_fixture_that_an_installed_helper_reads_runs_the_test() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/math/test/__testfixtures__/t.input.js",
        "good\n",
    );
    flag_test(dir, "require(\"fixread\")(__dirname, \"t\")");
    commit(dir);
    write(
        dir,
        "packages/math/test/__testfixtures__/t.input.js",
        "bad\n",
    );

    assert!(!drops_the_flag_test(dir));
}

/// A transformer of the package that reads every file of the directory its
/// options name, and puts what it read into the code of each test file.
const TRANSFORMER_THAT_READS_A_DIRECTORY: &str = "const fs = require(\"node:fs\");\nconst path = \
                                                  require(\"node:path\");\nmodule.exports = {\n  \
                                                  process(src, filename, options) {\n    const \
                                                  dir = options.transformerConfig.dir;\n    let \
                                                  read = \"\";\n    for (const file of \
                                                  fs.readdirSync(dir)) read += \
                                                  fs.readFileSync(path.join(dir, file), \
                                                  \"utf8\").trim();\n    return { code: \
                                                  src.replace(/__READ__/g, read) };\n  },\n};\n";

/// Whether the runner of `math#test` drops the flag test in a run whose
/// transformer `transformer` is handed options that name `directory`. The
/// plugin accepts such a directory when the document lists it, or when it
/// is in the package of the task and the document lists no changed path
/// at or below it and none that holds it (`changed`); the transformer
/// itself must be listed. The tests of `@turbo/trace` show that with the
/// real runner.
fn drops_the_flag_test_with_transformer_options(
    dir: &Path,
    transformer: &str,
    directory: &str,
) -> bool {
    if !drops_the_flag_test(dir) {
        return false;
    }
    let (inputs, directories, _) = reading(dir, "math#test", "jest", &[]).expect("a document");
    let document = task_document(dir, "math#test", &[]).expect("a document");
    // A document that does not say what changed accepts no directory.
    let Some(changed) = document["assumptions"]["jest"]["changed"].as_array() else {
        return directories.iter().any(|listed| listed == directory)
            && inputs.iter().any(|listed| listed == transformer);
    };
    let changed: Vec<&str> = changed.iter().map(|path| path.as_str().unwrap()).collect();
    let below = format!("{directory}/");
    let unchanged_in_the_package = directory.starts_with("packages/math/")
        && !changed.iter().any(|path| {
            *path == directory
                || path.starts_with(&below)
                || directory.starts_with(&format!("{path}/"))
        });
    inputs.iter().any(|listed| listed == transformer)
        && (unchanged_in_the_package || directories.iter().any(|listed| listed == directory))
}

/// The options of a transformer of the package name a directory of source
/// files in the package, and the transformer reads each file of it for
/// every test file it compiles. A change of one of them runs the tests.
#[test]
fn a_changed_source_file_of_a_directory_in_a_transformers_options_runs_the_tests() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/math/jest.config.js",
        &jest_config(
            "transform: { \"\\\\.js$\": [path.join(__dirname, \"tools/transform.js\"), { dir: \
             path.join(__dirname, \"macros\") }] }",
        ),
    );
    write(
        dir,
        "packages/math/tools/transform.js",
        TRANSFORMER_THAT_READS_A_DIRECTORY,
    );
    write(dir, "packages/math/macros/m.js", "// good\n");
    flag_test(dir, "\"__READ__\"");
    commit(dir);
    write(dir, "packages/math/macros/m.js", "// bad\n");

    assert!(!drops_the_flag_test_with_transformer_options(
        dir,
        "packages/math/tools/transform.js",
        "packages/math/macros"
    ));

    // A change of the package outside that directory: what the transformer
    // reads there is what it read before, and the test is left out.
    write(dir, "packages/math/macros/m.js", "// good\n");
    edit(dir, "packages/math/src/add.js");
    assert!(drops_the_flag_test_with_transformer_options(
        dir,
        "packages/math/tools/transform.js",
        "packages/math/macros"
    ));
    // A file that is deleted there, and a new one, are changes.
    fs::remove_file(dir.join("packages/math/macros/m.js")).unwrap();
    assert!(!drops_the_flag_test_with_transformer_options(
        dir,
        "packages/math/tools/transform.js",
        "packages/math/macros"
    ));
    write(dir, "packages/math/macros/m.js", "// good\n");
    write(dir, "packages/math/macros/new.js", "// new\n");
    assert!(!drops_the_flag_test_with_transformer_options(
        dir,
        "packages/math/tools/transform.js",
        "packages/math/macros"
    ));
}

/// A submodule in `packages/math/vendor` with the file `macros/m.js`, added
/// and committed.
fn submodule_of_math(dir: &Path) -> tempfile::TempDir {
    let other = tempfile::tempdir().unwrap();
    write(other.path(), "macros/m.js", "// good\n");
    setup::setup_git(other.path()).unwrap();
    git(
        dir,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "--quiet",
            "add",
            other.path().to_str().unwrap(),
            "packages/math/vendor",
        ],
    );
    for (key, value) in [
        ("user.email", "turbo-test@example.com"),
        ("user.name", "Turbo Test"),
    ] {
        git(&dir.join("packages/math/vendor"), &["config", key, value]);
    }
    other
}

/// The directory that the options of the transformer name is inside a
/// submodule of the package. Git lists a submodule with another commit by
/// its own path, and one with a file that is not committed not at all:
/// the document lists the submodule as changed whatever it holds, and the
/// plugin keeps every test file for a changed path that holds the
/// directory.
#[cfg(unix)]
#[test]
fn a_directory_inside_a_submodule_in_a_transformers_options_runs_the_tests() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/math/jest.config.js",
        &jest_config(
            "transform: { \"\\\\.js$\": [path.join(__dirname, \"tools/transform.js\"), { dir: \
             path.join(__dirname, \"vendor/macros\") }] }",
        ),
    );
    write(
        dir,
        "packages/math/tools/transform.js",
        TRANSFORMER_THAT_READS_A_DIRECTORY,
    );
    flag_test(dir, "\"__READ__\"");
    let _other = submodule_of_math(dir);
    commit(dir);
    let changed = |dir: &Path| -> Vec<String> {
        let document = task_document(dir, "math#test", &[]).expect("a document");
        document["assumptions"]["jest"]["changed"]
            .as_array()
            .expect("the changed paths of the package")
            .iter()
            .map(|path| path.as_str().unwrap().to_owned())
            .collect()
    };
    let names = |dir: &Path| {
        drops_the_flag_test_with_transformer_options(
            dir,
            "packages/math/tools/transform.js",
            "packages/math/vendor/macros",
        )
    };

    // A change of the package outside the submodule, which is as it was.
    edit(dir, "packages/math/src/add.js");
    assert_eq!(
        changed(dir),
        ["packages/math/src/add.js", "packages/math/vendor"]
    );
    assert!(!names(dir));
    // A file of the submodule that is not committed.
    write(dir, "packages/math/vendor/macros/m.js", "// bad\n");
    assert_eq!(
        changed(dir),
        ["packages/math/src/add.js", "packages/math/vendor"]
    );
    assert!(!names(dir));
    // Another commit of the submodule.
    let vendor = dir.join("packages/math/vendor");
    git(&vendor, &["add", "."]);
    git(&vendor, &["commit", "--quiet", "-m", "Changes"]);
    assert_eq!(
        changed(dir),
        ["packages/math/src/add.js", "packages/math/vendor"]
    );
    assert!(!names(dir));
    // A directory of the package outside the submodule is accepted as before.
    assert!(drops_the_flag_test_with_transformer_options(
        dir,
        "packages/math/tools/transform.js",
        "packages/math/tools"
    ));
}

/// The same with a directory of data files outside the package, at the top
/// of the repository.
#[test]
fn a_changed_file_of_a_directory_outside_the_package_in_a_transformers_options_runs_the_tests() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/math/jest.config.js",
        &jest_config(
            "transform: { \"\\\\.js$\": [path.join(__dirname, \"tools/transform.js\"), { dir: \
             path.join(__dirname, \"../../schema\") }] }",
        ),
    );
    write(
        dir,
        "packages/math/tools/transform.js",
        TRANSFORMER_THAT_READS_A_DIRECTORY,
    );
    write(dir, "schema/a.graphql", "good\n");
    flag_test(dir, "\"__READ__\"");
    commit(dir);
    write(dir, "schema/a.graphql", "bad\n");

    assert!(!drops_the_flag_test_with_transformer_options(
        dir,
        "packages/math/tools/transform.js",
        "schema"
    ));
}

/// A test that starts a formatter on the sources of its package, as tests
/// of generated code do. The formatter finds its configuration by name, in
/// the package or above it; the test runs for a change of that file.
fn formatter_test(dir: &Path) {
    write(
        dir,
        "packages/math/test/flag.test.js",
        "const { execFileSync } = require(\"node:child_process\");\nconst path = \
         require(\"node:path\");\ntest(\"flag\", () => {\n  execFileSync(process.execPath, \
         [require.resolve(\"prettier/bin/prettier.cjs\"), \"--check\", \"src\"], { cwd: \
         path.join(__dirname, \"..\") });\n});\n",
    );
}

#[test]
#[ignore = "stated assumption: tools outside test runs"]
fn a_changed_formatter_configuration_runs_the_test_that_starts_the_formatter() {
    for file in ["packages/math/.prettierrc", ".prettierrc"] {
        let fixture = fixture();
        let dir = fixture.path();
        formatter_test(dir);
        write(dir, file, "{}\n");
        commit(dir);
        write(dir, file, "{ \"semi\": false }\n");

        assert!(!drops_the_flag_test(dir), "{file}");
    }
}

/// The formatter also reads `.editorconfig`, which the reference lists with
/// the formatters: the line of the run names it.
#[test]
#[ignore = "stated assumption: tools outside test runs"]
fn a_changed_editorconfig_runs_the_test_that_starts_the_formatter() {
    let fixture = fixture();
    let dir = fixture.path();
    formatter_test(dir);
    commit(dir);
    write(
        dir,
        ".editorconfig",
        "root = true\n[*]\nindent_style = tab\n",
    );

    assert!(!drops_the_flag_test(dir));
}

/// A package of the workspace has a `main` and a `browser` field and no
/// `exports`. The vite configuration takes `browser` first
/// (`resolve.mainFields`) and compiles the package itself
/// (`server.deps.inline`), so the test loads `browser.js`. It runs for a
/// change of that file.
#[test]
fn a_changed_file_behind_a_main_field_of_the_vite_configuration_runs_the_test() {
    let fixture = fixture();
    let dir = fixture.path();
    write(
        dir,
        "packages/palette/package.json",
        "{ \"name\": \"@acme/palette\", \"version\": \"1.0.0\", \"private\": true, \"main\": \
         \"./main.cjs\", \"browser\": \"./browser.js\" }\n",
    );
    write(
        dir,
        "packages/palette/main.cjs",
        "module.exports = { v: \"good\" };\n",
    );
    write(
        dir,
        "packages/palette/browser.js",
        "export const v = \"good\";\n",
    );
    replace(
        dir,
        "packages/colors/package.json",
        "\"test-tools\": \"*\"",
        "\"@acme/palette\": \"*\",\n    \"test-tools\": \"*\"",
    );
    write(
        dir,
        "packages/colors/vitest.config.ts",
        "import { turboTrace } from \"@turbo/trace/vitest\";\nimport { defineConfig } from \
         \"vitest/config\";\nconst mainFields = [\"browser\", \"module\", \"main\"];\nexport \
         default defineConfig({ resolve: { mainFields }, ssr: { resolve: { mainFields } }, \
         plugins: [turboTrace()], test: { include: [\"test/**/*.test.ts\"], server: { deps: { \
         inline: [/@acme/] } } } });\n",
    );
    write(
        dir,
        "packages/colors/test/flag.test.ts",
        "import { expect, test } from \"vitest\";\nimport * as palette from \
         \"@acme/palette\";\ntest(\"flag\", () => { expect(String((palette as \
         any).v)).not.toBe(\"bad\"); });\n",
    );
    // The workspace is installed: the package manager's link to the package.
    fs::create_dir_all(dir.join("node_modules/@acme")).unwrap();
    std::os::unix::fs::symlink(
        "../../packages/palette",
        dir.join("node_modules/@acme/palette"),
    )
    .unwrap();
    commit(dir);
    write(
        dir,
        "packages/palette/browser.js",
        "export const v = \"bad\";\n",
    );

    assert!(
        !dropped(dir, "colors#test", &[])
            .iter()
            .any(|file| file == "packages/colors/test/flag.test.ts")
    );
}
