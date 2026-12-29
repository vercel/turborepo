#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use crate::support;

const CONFIG: &str = "config/config_test.go";
const EXTRACT: &str = "extract/extract_test.go";
const SPEC: &str = "tools/spec/spec_test.go";
const LOADER: &str = "data/loader/loader_test.go";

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

fn repo() -> Repo {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap().join("repo");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../turborepo-trace-testkit/fixtures/go/names");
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
            .env("GOMODCACHE", self.root.join("../modcache"))
            .env_remove("GOFLAGS")
            .env_remove("GOWORK")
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

    fn affected(&self, path: &str) -> Vec<String> {
        self.run(&["affected", "--tests", "gotest", "--changed", path], &[])
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

#[test]
fn computed_reads_in_go_leave_no_floor() {
    let r = repo();
    let floor = r.run(&["floor", "--tests", "gotest"], &[]);
    assert!(
        floor.starts_with("uncertainty floor: 0 of 4 entries"),
        "{floor}"
    );
    let open = r.run(
        &["floor", "--tests", "gotest"],
        &[("TURBO_TRACE_DEBUG_NAMES", "0")],
    );
    assert!(
        open.starts_with("uncertainty floor: 4 of 4 entries"),
        "{open}"
    );
    assert_eq!(r.affected("docs/notes.md"), [""; 0]);
    assert_eq!(r.affected("config/config.go"), [CONFIG]);
}

#[test]
fn a_file_the_strings_of_a_test_name_selects_it() {
    let r = repo();
    let golden = "data/fixtures/golden.json";
    assert_eq!(r.affected(golden), [LOADER]);
    let why = r.run(
        &[
            "affected",
            "--tests",
            "gotest",
            "--changed",
            golden,
            "--explain",
            LOADER,
        ],
        &[],
    );
    assert!(why.contains("named by the string"), "{why}");
    r.write("data/fixtures/added.json", "{}\n");
    assert_eq!(r.affected("data/fixtures/added.json"), [LOADER]);
}

#[test]
fn a_literal_path_from_the_location_of_a_file_is_a_reference() {
    let r = repo();
    let schema = "tools/spec/specs/order.json";
    assert_eq!(r.affected(schema), [SPEC]);
    let deps = r.run(&["deps", SPEC], &[]);
    assert!(deps.lines().any(|l| l == schema), "{deps}");
    r.write("tools/other/notes.txt", "x\n");
    assert_eq!(r.affected("tools/other/notes.txt"), [""; 0]);
}

#[test]
fn a_file_written_below_a_temp_dir_names_no_repository_file() {
    let r = repo();
    assert_eq!(r.affected("defaults/settings.yaml"), [""; 0]);
    r.write("docs/stray.txt", "x\n");
    assert_eq!(r.affected("docs/stray.txt"), [""; 0]);
}

#[test]
fn a_test_with_a_computed_read_reads_below_its_package_directory() {
    let r = repo();
    r.write("config/nested/extra.txt", "x\n");
    assert_eq!(r.affected("config/nested/extra.txt"), [CONFIG]);
    r.write("extract/nested/extra.txt", "x\n");
    assert_eq!(r.affected("extract/nested/extra.txt"), [EXTRACT]);
    r.write("data/other/extra.txt", "x\n");
    assert_eq!(r.affected("data/other/extra.txt"), [LOADER]);
    r.write("tools/spec/extra/notes.txt", "x\n");
    assert_eq!(r.affected("tools/spec/extra/notes.txt"), [SPEC]);
}
