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

mod support;

use std::{
    path::{Path, PathBuf},
    process::Command,
};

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
