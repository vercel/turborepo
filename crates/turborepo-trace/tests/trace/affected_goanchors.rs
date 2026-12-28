#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use crate::support;

const HARNESS: &str = "e2e/harness_test.go";
const SMOKE: &str = "e2e/smoke_test.go";
const AUDIT: &str = "tools/audit/owners_test.go";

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
    env: Vec<(&'static str, &'static str)>,
}

fn repo(env: &[(&'static str, &'static str)]) -> Repo {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap().join("repo");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures/go/anchors");
    copy_dir(&fixture, &root);
    let r = Repo {
        _tmp: tmp,
        root,
        env: env.to_vec(),
    };
    r.run(&["graph", "build"]);
    r
}

impl Repo {
    fn run(&self, args: &[&str]) -> String {
        let o = Command::new(support::harness())
            .args(args)
            .current_dir(&self.root)
            .env("GOMODCACHE", self.root.join("../modcache"))
            .env_remove("GOFLAGS")
            .env_remove("GOWORK")
            .env_remove("TURBO_TRACE_DEBUG_NAMES")
            .env_remove("TURBO_TRACE_DEBUG_ANCHORS")
            .envs(self.env.iter().copied())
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
        let mut out: Vec<String> = self
            .run(&["affected", "--tests", "gotest", "--changed", path])
            .lines()
            .map(str::to_owned)
            .collect();
        out.sort();
        out
    }
}

#[test]
fn a_root_joined_with_a_literal_segment_names_that_subtree() {
    let r = repo(&[]);
    assert_eq!(
        r.affected("services/svc-a/config.json"),
        [HARNESS, SMOKE, AUDIT]
    );
    r.write("services/svc-a/data/added.bin", "x\n");
    assert_eq!(
        r.affected("services/svc-a/data/added.bin"),
        [HARNESS, SMOKE, AUDIT]
    );
    let why = r.run(&[
        "affected",
        "--tests",
        "gotest",
        "--changed",
        "services/svc-a/config.json",
        "--explain",
        SMOKE,
    ]);
    assert!(why.contains("e2e/harness_test.go:39"), "{why}");
    assert_eq!(r.affected("services/web/settings.yaml"), [AUDIT]);
    assert_eq!(r.affected("docs/notes.md"), [""; 0]);
    r.write("services.txt", "x\n");
    assert_eq!(r.affected("services.txt"), [""; 0]);
}

#[test]
fn without_following_the_location_names_everything_below_the_root() {
    let r = repo(&[("TURBO_TRACE_DEBUG_ANCHORS", "0")]);
    assert_eq!(r.affected("docs/notes.md"), [HARNESS, SMOKE, AUDIT]);
    assert_eq!(
        r.affected("services/web/settings.yaml"),
        [HARNESS, SMOKE, AUDIT]
    );
}
