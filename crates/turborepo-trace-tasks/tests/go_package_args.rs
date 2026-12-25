//! Recognizing a `go test` line costs one pass over its arguments: a command
//! line of a hundred thousand package arguments is analysed in a fraction of a
//! second, so a committed script cannot monopolize a machine's CPU. A script is
//! analysed whether or not anything runs it.

// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

use turborepo_trace_tasks::{
    registry::{Budget, Recognition, RecognizeCx, registry},
    shell,
    spec::{TaskSpec, TestRun},
};

fn test_fs() -> &'static turborepo_trace_core::Fsx {
    Box::leak(Box::new(turborepo_trace_core::Fsx::default()))
}

/// Package arguments: about a megabyte of script.
const PACKAGES: usize = 100_000;

/// Ceiling for recognizing them: one pass takes a fraction of a second, a scan
/// of the command line per positional takes minutes.
const BUDGET: Duration = Duration::from_secs(10);

/// Where the recognized command resolves its paths. Nothing is written, so any
/// absolute directory will do.
const REPO: &str = "/r/pkg";

/// Recognizes `script` as the command line of a package script.
fn recognize(script: &str) -> (Recognition, TaskSpec) {
    let dir = PathBuf::from(REPO);
    let env = BTreeMap::new();
    let cmd = shell::parse(script, &dir, &env).commands.remove(0);
    let __ws_37 = turborepo_trace_tasks::sources::Workspace::from_roots(&dir, Vec::<String>::new());
    let cx = RecognizeCx {
        workspace: &__ws_37,
        repo_root: &dir,
        package_root: &dir,
        env: &env,
        task_name: None,
        scripts: &[],
        depth: 0,
        budget: &Budget::default(),
        fs: test_fs(),
    };
    let mut out = TaskSpec::default();
    let rep = registry().recognize(&cmd, &cx, &mut out);
    out.normalize();
    (rep.recognition, out)
}

/// [`recognize`] on a thread of its own, so that a regression fails at
/// [`BUDGET`] instead of running for minutes.
fn recognize_within_budget(script: &str) -> (Recognition, TaskSpec) {
    let (tx, rx) = mpsc::channel();
    let owned = script.to_string();
    std::thread::spawn(move || {
        let _ = tx.send(recognize(&owned));
    });
    rx.recv_timeout(BUDGET)
        .unwrap_or_else(|_| panic!("{PACKAGES} package arguments did not finish within {BUDGET:?}"))
}

#[test]
fn many_package_arguments_are_recognized_in_one_pass() {
    let packages: Vec<String> = (0..PACKAGES).map(|i| format!("./pkg{i}")).collect();
    let (recognition, out) = recognize_within_budget(&format!("go test {}", packages.join(" ")));
    assert_eq!(recognition, Recognition::Full, "{:?}", out.uncertainties);
    assert_eq!(out.entries.len(), PACKAGES);
    assert_eq!(out.runs.len(), PACKAGES);
}

#[test]
fn a_computed_word_does_not_scan_the_command_line_per_package() {
    // The `..` packages are only known to stay inside when no word computes
    // anything.
    let packages: Vec<String> = (0..PACKAGES).map(|i| format!("../pkg{i}")).collect();
    let script = format!("go test {} -run \"$name\"", packages.join(" "));
    let (recognition, out) = recognize_within_budget(&script);
    // A computed word leaves the command line partly unknown.
    assert_eq!(recognition, Recognition::Partial);
    assert_eq!(out.entries.len(), PACKAGES);
    // An unknown package of the repository: the whole repository is where they run.
    assert!(
        out.runs.iter().all(|r| matches!(
            r,
            TestRun::Tests { framework, dir }
                if framework == "gotest" && dir == Path::new(REPO)
        )),
        "a command line that computes a word makes `..` packages unknown"
    );
}
