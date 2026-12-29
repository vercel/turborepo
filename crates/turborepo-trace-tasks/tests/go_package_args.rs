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

const PACKAGES: usize = 100_000;

const BUDGET: Duration = Duration::from_secs(10);

const REPO: &str = "/r/pkg";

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
    let packages: Vec<String> = (0..PACKAGES).map(|i| format!("../pkg{i}")).collect();
    let script = format!("go test {} -run \"$name\"", packages.join(" "));
    let (recognition, out) = recognize_within_budget(&script);
    assert_eq!(recognition, Recognition::Partial);
    assert_eq!(out.entries.len(), PACKAGES);
    assert!(
        out.runs.iter().all(|r| matches!(
            r,
            TestRun::Tests { framework, dir }
                if framework == "gotest" && dir == Path::new(REPO)
        )),
        "a command line that computes a word makes `..` packages unknown"
    );
}
