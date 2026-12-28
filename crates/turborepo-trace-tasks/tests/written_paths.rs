//! Absolute paths written by a task command: each is taken from the command's
//! own source, recorded once, and bounded in number instead of costing a scan
//! of the growing path list or the command text per argument.

// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, Instant},
};

use turborepo_trace_tasks::{
    registry::{Budget, Recognition, RecognizeCx, registry},
    shell,
    spec::TaskSpec,
};

fn test_fs() -> &'static turborepo_trace_core::Fsx {
    Box::leak(Box::new(turborepo_trace_core::Fsx::default()))
}

fn recognize_with(
    script: &str,
    env: BTreeMap<String, String>,
) -> (Recognition, TaskSpec, Duration) {
    let dir = std::env::temp_dir();
    let cmd = shell::parse(script, &dir, &env).commands.remove(0);
    let __ws_25 = turborepo_trace_tasks::sources::Workspace::from_roots(&dir, Vec::<String>::new());
    let cx = RecognizeCx {
        workspace: &__ws_25,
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
    let start = Instant::now();
    let rep = registry().recognize(&cmd, &cx, &mut out);
    let elapsed = start.elapsed();
    out.normalize();
    (rep.recognition, out, elapsed)
}

fn recognize(script: &str) -> (Recognition, TaskSpec, Duration) {
    recognize_with(script, BTreeMap::new())
}

/// A script with tens of thousands of distinct absolute arguments must stay
/// linear in its text: the command text is not scanned per argument and the
/// written paths are not searched linearly per argument.
#[test]
fn many_absolute_arguments_stay_bounded() {
    const ARGS: usize = 30_000;
    let mut script = String::from("echo");
    for i in 0..ARGS {
        script.push_str(&format!(" /outside/p{i}"));
    }
    let (recognition, out, elapsed) = recognize(&script);
    assert!(
        elapsed < Duration::from_secs(2),
        "{ARGS} absolute arguments took {elapsed:?}"
    );
    assert!(
        out.written.len() < ARGS,
        "recorded every one of {ARGS} written paths"
    );
    assert_eq!(recognition, Recognition::Partial);
    assert!(
        out.uncertainties
            .iter()
            .any(|u| u.detail.contains("absolute paths written")),
        "{:?}",
        out.uncertainties
    );
    assert!(
        out.memberships
            .iter()
            .any(|m| m.dir == std::env::temp_dir() && m.pattern == "**"),
        "{:?}",
        out.memberships
    );
}

/// Paths past the written-path bound may be files of any package: the fallback
/// covers the repository, not just the task's own package.
#[test]
fn exhausted_written_paths_cover_the_whole_repository() {
    let repo = Path::new("/repo");
    let app = repo.join("packages/app");
    let env = BTreeMap::new();
    let mut script = String::from("cat");
    for i in 0..=1024 {
        script.push_str(&format!(" /outside/p{i}"));
    }
    script.push_str(" /app/packages/shared/data.json");
    let cmd = shell::parse(&script, &app, &env).commands.remove(0);
    let __ws_95 = turborepo_trace_tasks::sources::Workspace::from_roots(repo, Vec::<String>::new());
    let cx = RecognizeCx {
        workspace: &__ws_95,
        repo_root: repo,
        package_root: &app,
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
    assert_eq!(rep.recognition, Recognition::Partial);
    assert!(
        out.memberships
            .iter()
            .any(|m| m.dir == repo && m.pattern == "**"),
        "the fallback is the whole repository: {:?}",
        out.memberships
    );
    assert!(
        out.uncertainties
            .iter()
            .any(|u| u.detail.contains("absolute paths written")),
        "{:?}",
        out.uncertainties
    );
}

/// The same path written several ways by one command is recorded once; a path
/// the command did not spell out, but produced by expanding a variable or
/// tilde, is not recorded as written.
#[test]
fn written_paths_are_deduplicated_and_explicit() {
    let (_, out, _) = recognize("cat /outside/a /outside/a --out=/outside/a");
    assert_eq!(out.written.len(), 1, "{:?}", out.written);
    assert!(out.written.contains(Path::new("/outside/a")));

    let mut env = BTreeMap::new();
    env.insert("ROOT".to_string(), "/outside".to_string());
    env.insert("HOME".to_string(), "/home/u".to_string());
    let (_, out, _) = recognize_with("cat $ROOT/a ~/b /outside/c", env);
    assert_eq!(out.written.len(), 1, "{:?}", out.written);
    assert!(out.written.contains(Path::new("/outside/c")));
}
