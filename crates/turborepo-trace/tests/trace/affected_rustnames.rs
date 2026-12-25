//! `affected` and Rust reads with a computed path:
//! `std::fs::read_to_string(path)` on a parameter is bounded by the path-like
//! strings of the code loaded with it, like the same reads in JS and Go,
//! instead of selecting the test on every change. All under the default policy.
//!
//! The repository is `fixtures/rust/names`, a made-up workspace of two crates:
//!
//! | Crate | Shape |
//! |---|---|
//! | `loader` | a function that reads its `path` parameter, and one that reads `schemas/job.json` below the working directory; its unit tests read a fixture found from `CARGO_MANIFEST_DIR` (outside the crate) and a file below the package directory |
//! | `report` | calls `loader` with a directory it is given; its unit test passes `templates`, its integration test a directory found from `CARGO_MANIFEST_DIR` |
// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use crate::support;

const LOADER: &str = "crates/loader/src/lib.rs";
const REPORT: &str = "crates/report/src/lib.rs";
const RENDER: &str = "crates/report/tests/render.rs";

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if e.file_type().unwrap().is_dir() {
            copy_dir(&src, &dst);
        } else {
            std::fs::copy(&src, &dst).unwrap();
        }
    }
}

struct Repo {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

/// A copy of the fixture with its graph built.
fn repo() -> Repo {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap().join("repo");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures/rust/names");
    copy_dir(&fixture, &root);
    let r = Repo { _tmp: tmp, root };
    r.run(&["graph", "build"], &[]);
    r
}

impl Repo {
    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> String {
        let o = Command::new(support::harness())
            .args(args)
            .current_dir(&self.root)
            .env("CARGO_HOME", self.root.join("../cargo-home"))
            .env_remove("TURBO_TRACE_DEBUG_NAMES")
            .envs(env.iter().copied())
            .output()
            .expect("run the harness");
        assert!(
            o.status.success(),
            "harness {args:?} failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8(o.stdout).unwrap()
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    /// The Rust tests a change of `path` selects, default policy.
    fn affected(&self, path: &str) -> Vec<String> {
        self.run(
            &["affected", "--tests", "cargo-test", "--changed", path],
            &[],
        )
        .lines()
        .map(str::to_owned)
        .collect()
    }

    /// The tasks matching `glob` that a change of `path` selects, default
    /// policy.
    fn affected_tasks(&self, glob: &str, path: &str) -> Vec<String> {
        self.run(&["affected", "--tasks", glob, "--changed", path], &[])
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

#[test]
fn computed_reads_in_rust_leave_no_floor() {
    let r = repo();
    let floor = r.run(&["floor", "--tests", "cargo-test"], &[]);
    assert!(
        floor.starts_with("uncertainty floor: 0 of 3 entries"),
        "{floor}"
    );
    // Without the names the read is open and every test that reaches it is on the
    // floor.
    let open = r.run(
        &["floor", "--tests", "cargo-test"],
        &[("TURBO_TRACE_DEBUG_NAMES", "0")],
    );
    assert!(
        open.starts_with("uncertainty floor: 3 of 3 entries"),
        "{open}"
    );
    // An unrelated edit selects nothing.
    assert_eq!(r.affected("docs/notes.md"), [""; 0]);
    // Code still selects through the modules and the crates that link it.
    assert_eq!(r.affected(LOADER), [LOADER, REPORT, RENDER]);
    assert_eq!(r.affected(REPORT), [REPORT, RENDER]);
}

#[test]
fn a_file_the_code_of_a_crate_names_selects_what_links_the_crate() {
    let r = repo();
    // `schemas/job.json` is a string of `loader`'s own code, which `report` is
    // built with: a file of that shape in `loader` selects the tests of both.
    assert_eq!(
        r.affected("crates/loader/schemas/job.json"),
        [LOADER, REPORT, RENDER]
    );
    // The same shape in a package neither runs for names nothing.
    assert_eq!(r.affected("docs/schemas/job.json"), [""; 0]);
}

#[test]
fn what_the_tests_of_a_crate_name_selects_only_them() {
    let r = repo();
    // `loader`'s unit tests find this directory from `CARGO_MANIFEST_DIR`. A crate
    // that depends on `loader` is built without its tests: `report` is not
    // selected, though it links the file and reaches the same read.
    assert_eq!(r.affected("fixtures/loader/one.txt"), [LOADER]);
    // A file added there too: the tests take the name from an argument.
    r.write("fixtures/loader/added.txt", "added\n");
    assert_eq!(r.affected("fixtures/loader/added.txt"), [LOADER]);
    // Another directory of that name is not the one the location leads to.
    assert_eq!(r.affected("docs/fixtures/loader/one.txt"), [""; 0]);
    // A string of the tests, and the package directory they run in.
    assert_eq!(r.affected("crates/loader/testdata/local.txt"), [LOADER]);
    assert_eq!(r.affected("crates/loader/notes.txt"), [LOADER]);
}

#[test]
fn reading_the_same_parent_twice_does_not_select_sibling_directories() {
    let r = repo();
    r.write(LOADER, "pub fn load() {}");
    r.write(REPORT, "pub fn report() {}");
    r.write(
        RENDER,
        r#"#[test] fn render() {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../data/cases");
            let files = vec![root];
            for file in &files {
                let first = file.parent().unwrap();
                let second = file.parent().unwrap();
                assert_eq!(first, second);
                let text = std::fs::read_to_string(first.join("result.txt")).unwrap();
                assert!(!text.starts_with("../"));
            }
        }"#,
    );
    r.write("crates/data/cases/input.txt", "input");
    r.write("crates/data/result.txt", "ok");
    r.write("crates/other/file.txt", "unrelated");
    r.run(&["graph", "build"], &[]);
    assert_eq!(r.affected("crates/other/file.txt"), [""; 0]);
    assert_eq!(r.affected("crates/data/result.txt"), [RENDER]);
}

#[test]
fn reading_a_fresh_temporary_file_does_not_select_sibling_tests() {
    let r = repo();
    r.write(LOADER, "pub fn load() {}");
    r.write(REPORT, "pub fn report() {}");
    r.write(
        RENDER,
        r#"#[test] fn render() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.txt");
        std::fs::read_to_string(path).unwrap();
        std::fs::read_to_string("fixtures/data.txt").unwrap();
    }"#,
    );
    r.write("crates/report/tests/sibling.rs", "#[test] fn sibling() {}");
    r.write("crates/report/fixtures/data.txt", "input");
    r.run(&["graph", "build"], &[]);
    assert_eq!(
        r.affected("crates/report/tests/sibling.rs"),
        ["crates/report/tests/sibling.rs"]
    );
    assert_eq!(r.affected("crates/report/fixtures/data.txt"), [RENDER]);
}

#[test]
fn copying_a_fixture_into_a_temporary_directory_still_selects_the_test() {
    let r = repo();
    r.write(LOADER, "pub fn load() {}");
    r.write(REPORT, "pub fn report() {}");
    r.write(
        RENDER,
        r#"#[test] fn render() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("data.txt");
        std::fs::copy("fixtures/data.txt", &dst).unwrap();
        std::fs::read_to_string(&dst).unwrap();
    }"#,
    );
    r.write("crates/report/fixtures/data.txt", "input");
    r.run(&["graph", "build"], &[]);
    assert_eq!(r.affected("crates/report/fixtures/data.txt"), [RENDER]);
}

#[test]
fn a_formatted_fixture_path_does_not_select_sibling_directories() {
    let r = repo();
    r.write(
        RENDER,
        r#"#[test]
fn render() { load("one"); }
fn load(case: &str) {
    let path = format!("{}/../../fixtures/render/{case}.txt", env!("CARGO_MANIFEST_DIR"));
    read(&path);
}
fn read(path: &str) { std::fs::read_to_string(path).unwrap(); }"#,
    );
    r.write("fixtures/render/one.txt", "sample");
    r.run(&["graph", "build"], &[]);
    assert_eq!(r.affected("fixtures/render/one.txt"), [RENDER]);
    assert_eq!(r.affected("docs/notes.md"), [""; 0]);
}

#[test]
fn a_canonical_fixture_directory_does_not_include_a_sibling_with_the_same_prefix() {
    let r = repo();
    r.write(
        RENDER,
        r#"#[test]
fn render() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/render").canonicalize().unwrap();
    std::fs::read_to_string(dir.join("one.txt")).unwrap();
}"#,
    );
    r.write("fixtures/render/one.txt", "sample");
    r.write("fixtures/render-other/one.txt", "unrelated");
    r.run(&["graph", "build"], &[]);
    assert_eq!(r.affected("fixtures/render/one.txt"), [RENDER]);
    assert_eq!(r.affected("fixtures/render-other/one.txt"), [""; 0]);
}

#[cfg(unix)]
#[test]
fn canonical_parent_follows_the_link_before_climbing() {
    let r = repo();
    r.write(
        RENDER,
        r#"#[test]
fn render() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/alias").canonicalize().unwrap();
    std::fs::read(dir.parent().unwrap().join("value.txt")).unwrap();
}"#,
    );
    r.write("other/project/input.txt", "sample");
    r.write("other/value.txt", "parent");
    std::os::unix::fs::symlink("../other/project", r.root.join("fixtures/alias")).unwrap();
    r.run(&["graph", "build"], &[]);
    assert_eq!(r.affected("other/value.txt"), [RENDER]);
    assert_eq!(r.affected("fixtures/alias"), [RENDER]);
    assert_eq!(r.affected("docs/notes.md"), [""; 0]);
}

#[cfg(unix)]
#[test]
fn canonical_parent_refreshes_when_a_directory_becomes_a_link() {
    let r = repo();
    r.write(
        LOADER,
        "pub fn load(_: &std::path::Path) -> String { String::new() }",
    );
    r.write(
        RENDER,
        r#"#[test]
fn render() {
    std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/alias").canonicalize().unwrap()
        .parent().unwrap().join("value.txt")).unwrap();
}"#,
    );
    let alias = r.root.join("fixtures/alias");
    std::fs::create_dir(&alias).unwrap();
    r.write("other/project/input.txt", "sample");
    r.write("other/value.txt", "new");
    r.write("fixtures/value.txt", "old");
    r.run(&["graph", "build"], &[]);
    assert_eq!(r.affected("fixtures/value.txt"), [RENDER]);
    assert!(r.affected("other/value.txt").is_empty());

    std::fs::remove_dir(&alias).unwrap();
    std::os::unix::fs::symlink("../other/project", &alias).unwrap();
    r.run(&["graph", "build"], &[]);
    r.write("other/value.txt", "changed");
    r.write("changes.txt", "M\tother/value.txt\n");
    let strict = r.run(
        &[
            "affected",
            "--no-refresh",
            "--strict",
            "--tests",
            "cargo-test",
            "--changed-from",
            "changes.txt",
        ],
        &[],
    );
    assert!(strict.lines().any(|path| path == RENDER), "{strict}");
    assert_eq!(r.affected("other/value.txt"), [RENDER]);
    assert!(r.affected("fixtures/value.txt").is_empty());

    std::fs::remove_file(&alias).unwrap();
    std::fs::create_dir(&alias).unwrap();
    r.run(&["graph", "build"], &[]);
    assert_eq!(r.affected("fixtures/value.txt"), [RENDER]);
    assert!(r.affected("other/value.txt").is_empty());
}

#[cfg(unix)]
#[test]
fn canonical_parent_removes_later_joins_lexically() {
    let r = repo();
    r.write(
        RENDER,
        r#"#[test]
fn render() {
    std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures").canonicalize().unwrap().join("alias")
        .parent().unwrap().join("value.txt")).unwrap();
}"#,
    );
    r.write("other/project/input.txt", "sample");
    r.write("other/value.txt", "unrelated");
    r.write("fixtures/value.txt", "actual");
    std::os::unix::fs::symlink("../other/project", r.root.join("fixtures/alias")).unwrap();
    r.run(&["graph", "build"], &[]);
    assert_eq!(r.affected("fixtures/value.txt"), [RENDER]);
    assert!(r.affected("other/value.txt").is_empty());
}

#[cfg(unix)]
#[test]
fn canonical_parent_preserves_a_dynamic_filename() {
    let r = repo();
    // Isolate the pattern from the shared loader's unrelated computed read.
    r.write(
        LOADER,
        "pub fn load(_: &std::path::Path) -> String { String::new() }",
    );
    r.write(
        RENDER,
        r#"fn render(case: &str) {
    std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/alias").canonicalize().unwrap()
        .parent().unwrap().join(format!("{case}.txt"))).unwrap();
}
#[test] fn example() { render("value"); }"#,
    );
    r.write("other/project/input.txt", "sample");
    r.write("other/value.txt", "actual");
    r.write("fixtures/value.txt", "unrelated");
    std::os::unix::fs::symlink("../other/project", r.root.join("fixtures/alias")).unwrap();
    r.run(&["graph", "build"], &[]);
    assert_eq!(r.affected("other/value.txt"), [RENDER]);
    assert!(r.affected("fixtures/value.txt").is_empty());
    assert!(r.affected("docs/notes.md").is_empty());
}

#[test]
fn strict_selection_keeps_the_fixture_prefix_of_a_canonicalized_pattern() {
    let r = repo();
    // Strict mode would otherwise select every caller of the fixture loader.
    r.write(
        LOADER,
        "pub fn load(_: &std::path::Path) -> String { String::new() }",
    );
    r.write(
        RENDER,
        r#"fn render(case: &str) {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures").join(case).canonicalize().unwrap();
    std::fs::read(dir.join("leaf").parent().unwrap().join("data.json")).unwrap();
}
#[test] fn example() { render("one"); }"#,
    );
    let input = "crates/report/fixtures/one/data.json";
    r.write(input, "before");
    r.run(&["graph", "build"], &[]);
    r.write(input, "after");
    let selected = |file: &str| {
        r.write("changes.txt", &format!("M\t{file}\n"));
        r.run(
            &[
                "affected",
                "--strict",
                "--tests",
                "cargo-test",
                "--changed-from",
                "changes.txt",
            ],
            &[],
        )
        .lines()
        .any(|path| path == RENDER)
    };
    assert!(selected(input));
    assert!(!selected("docs/notes.md"));
}

#[test]
fn a_shadowed_dynamic_directory_still_selects_its_fixture() {
    let r = repo();
    r.write(
        LOADER,
        "pub fn load(_: &std::path::Path) -> String { String::new() }",
    );
    r.write(
        RENDER,
        r#"fn render(case: &str) {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = dir.join(case).canonicalize().unwrap();
    std::fs::read(dir.join("data.json")).unwrap();
}
#[test] fn example() { render("fixtures/one"); }"#,
    );
    let input = "crates/report/fixtures/one/data.json";
    r.write(input, "before");
    r.write("crates/report/data.json", "other");
    r.run(&["graph", "build"], &[]);
    r.write(input, "after");
    r.write("changes.txt", &format!("M\t{input}\n"));
    for strict in [false, true] {
        let mut args = vec![
            "affected",
            "--tests",
            "cargo-test",
            "--changed-from",
            "changes.txt",
        ];
        if strict {
            args.push("--strict");
        }
        let result = r.run(&args, &[]);
        assert!(
            result.lines().any(|line| line == RENDER),
            "strict={strict}: {result}"
        );
    }
}

#[test]
fn canonical_pattern_parent_selects_edits_to_the_actual_input() {
    let r = repo();
    r.write(
        LOADER,
        "pub fn load(_: &std::path::Path) -> String { String::new() }",
    );
    r.write(
        RENDER,
        r#"fn render(case: &str) {
    std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures").canonicalize().unwrap()
        .join(format!("{case}/leaf/")).parent().unwrap().join("input.txt")).unwrap();
}
#[test] fn example() { render("render"); }"#,
    );
    r.write("fixtures/render/input.txt", "before");
    r.run(&["graph", "build"], &[]);
    r.write("fixtures/render/input.txt", "after");
    r.write("changes.txt", "M\tfixtures/render/input.txt\n");
    let doc: serde_json::Value = serde_json::from_str(&r.run(
        &[
            "affected",
            "--tests",
            "cargo-test",
            "--changed-from",
            "changes.txt",
            "--format",
            "selection",
            "--mode",
            "enforce",
        ],
        &[],
    ))
    .unwrap();
    let selected: Vec<_> = doc["packages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|pkg| pkg["selected"].as_array().unwrap())
        .map(|item| item["path"].as_str().unwrap())
        .collect();
    assert_eq!(selected, [RENDER]);
    assert!(r.affected("docs/notes.md").is_empty());
}

#[test]
fn unit_test_names_do_not_reach_an_integration_test_linking_the_library() {
    let r = repo();
    let original = std::fs::read_to_string(r.root.join(REPORT)).unwrap();
    r.write("shared/fixture.txt", "data");
    let helper = r#"pub fn fixture() -> String {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shared/fixture.txt");
        loader::load(&p)
    }"#;
    r.write(REPORT, &format!("{original}\n#[cfg(test)]\n{helper}"));
    assert_eq!(r.affected("shared/fixture.txt"), [REPORT]);
    r.write(REPORT, &format!("{original}\n{helper}"));
    assert_eq!(r.affected("shared/fixture.txt"), [REPORT, RENDER]);

    // A module's nearest Cargo.toml need not own the test that compiles it.
    r.write("crates/loader/src/shared.rs", helper);
    r.write(
        REPORT,
        &format!(
            "{original}\n#[cfg(test)]\n#[path = \"../../loader/src/shared.rs\"] mod shared;\n"
        ),
    );
    assert_eq!(r.affected("shared/fixture.txt"), [REPORT]);
}

#[test]
fn a_computed_read_must_be_compiled_into_the_test_target() {
    let r = repo();
    let fixture = "crates/report/templates/report.txt";
    r.write(LOADER, "pub fn noop() {}");
    r.write(RENDER, r#"#[test] fn renders() { report::render(); }"#);
    let lib = r#"pub fn render() {}
        #[test] fn unit() { read(std::path::Path::new("templates/report.txt")); }"#;
    let read = r#"fn read(path: &std::path::Path) { std::fs::read(path).unwrap(); }"#;
    r.write(REPORT, &format!("{lib}\n#[cfg(test)] {read}"));
    assert_eq!(r.affected(fixture), [REPORT]);

    r.write("crates/report/src/check.rs", &format!("pub(super) {read}"));
    r.write(
        REPORT,
        &format!("{lib}\n#[cfg(test)] mod check; #[cfg(test)] use check::read;"),
    );
    assert_eq!(r.affected(fixture), [REPORT]);

    // The library's test-only helper can be the first witness even when a
    // production module also reads the fixture. Retry with that module.
    r.write("crates/report/src/production.rs", &format!("pub {read}"));
    r.write(
        REPORT,
        &format!("{lib}\n#[cfg(test)] {read}\npub mod production;"),
    );
    r.write(
        RENDER,
        r#"#[test] fn renders() { report::production::read(std::path::Path::new("templates/report.txt")); }"#,
    );
    assert_eq!(r.affected(fixture), [REPORT, RENDER]);

    // Two reads in the same file, even on the same line, have distinct spans.
    r.write(
        REPORT,
        &format!("{lib}\n#[cfg(test)] {read} pub mod production {{ pub {read} }}"),
    );
    assert_eq!(r.affected(fixture), [REPORT, RENDER]);
}

#[test]
fn the_tests_of_a_crate_run_in_its_directory() {
    let r = repo();
    // The unit test passes `templates`, the integration test a directory below
    // `tests/`: both are tests of `report` and run in its directory, so a file
    // there selects them, and no test of `loader`.
    assert_eq!(
        r.affected("crates/report/templates/report.txt"),
        [REPORT, RENDER]
    );
    assert_eq!(
        r.affected("crates/report/tests/samples/report.txt"),
        [REPORT, RENDER]
    );
}

#[test]
fn tasks_running_cargo_tests_receive_their_scoped_names() {
    // 1. Native Cargo workspace tasks (`experimentalCargoWorkspaces`), where each
    //    crate has its own `test` and `build` tasks.
    let r = repo();
    r.write(
        "turbo.json",
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "futureFlags": { "experimentalCargoWorkspaces": true },
  "tasks": { "test": {}, "build": {} }
}
"#,
    );
    r.write(
        "crates/loader/src/lib.rs",
        r#"use std::path::Path;

pub fn load(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn extra() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extra")
    }

    #[test]
    fn loads_outside_conventional_dirs() {
        assert_eq!(load(&extra().join("one.txt")), "one\n");
    }
}
"#,
    );
    r.write("extra/one.txt", "one\n");
    r.write("crates/report/templates/other.txt", "other\n");
    r.run(&["graph", "build"], &[]);
    // `crates/report/templates/other.txt` is outside Cargo's conventional data
    // directories and is only named by `report`'s `#[cfg(test)]` code.
    assert_eq!(
        r.affected_tasks("**#test", "crates/report/templates/other.txt"),
        ["task:crates/report#test"]
    );
    assert_eq!(
        r.affected_tasks("**#build", "crates/report/templates/other.txt"),
        [""; 0]
    );
    // `extra/one.txt` is outside both the crate and Cargo's conventional data
    // directories, reached only via `loader`'s test-only `CARGO_MANIFEST_DIR`.
    assert_eq!(
        r.affected_tasks("**#test", "extra/one.txt"),
        ["task:crates/loader#test"]
    );
    assert_eq!(r.affected_tasks("**#build", "extra/one.txt"), [""; 0]);
    // `crates/loader/notes.txt` is below `loader`'s package directory (where its
    // tests run), not `report`'s.
    assert_eq!(
        r.affected_tasks("**#test", "crates/loader/notes.txt"),
        ["task:crates/loader#test"]
    );
    assert_eq!(
        r.affected_tasks("**#build", "crates/loader/notes.txt"),
        [""; 0]
    );
    // Unrelated edits select no task.
    assert_eq!(r.affected_tasks("**#test", "docs/notes.md"), [""; 0]);

    // 2. A root package script running `cargo test` for the whole workspace.
    let r = repo();
    r.write(
        "package.json",
        r#"{
  "name": "root",
  "scripts": {
    "test": "cargo test",
    "build": "cargo build"
  }
}
"#,
    );
    r.write("crates/report/templates/other.txt", "other\n");
    r.write(
        "crates/loader/src/lib.rs",
        r#"use std::path::Path;

pub fn load(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn extra() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extra")
    }

    #[test]
    fn loads_outside_conventional_dirs() {
        assert_eq!(load(&extra().join("one.txt")), "one\n");
    }
}
"#,
    );
    r.write("extra/one.txt", "one\n");
    r.run(&["graph", "build"], &[]);
    assert_eq!(
        r.affected_tasks(".#*", "crates/report/templates/other.txt"),
        ["task:.#test"]
    );
    assert_eq!(r.affected_tasks(".#*", "extra/one.txt"), ["task:.#test"]);
    assert_eq!(
        r.affected_tasks(".#*", "crates/loader/notes.txt"),
        ["task:.#test"]
    );
    assert_eq!(r.affected_tasks(".#*", "docs/notes.md"), [""; 0]);
}
