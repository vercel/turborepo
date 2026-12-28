#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use crate::support;

const APP: &str = "crates/app/src/lib.rs";
const PARSER: &str = "crates/parser/src/lib.rs";
const PARSER_API: &str = "crates/parser/tests/api.rs";
const TESTKIT: &str = "crates/testkit/src/lib.rs";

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
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures/rust/testcode");
    copy_dir(&fixture, &root);
    let r = Repo { _tmp: tmp, root };
    r.run(&["graph", "build"]);
    r
}

impl Repo {
    fn run(&self, args: &[&str]) -> String {
        let o = Command::new(support::harness())
            .args(args)
            .current_dir(&self.root)
            .env("CARGO_HOME", self.root.join("../cargo-home"))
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
        self.run(&["affected", "--tests", "cargo-test", "--changed", path])
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

#[test]
fn what_every_build_of_a_library_has_selects_what_links_it() {
    let r = repo();
    assert_eq!(r.affected("docs/notes.md"), [""; 0]);
    assert_eq!(
        r.affected("crates/parser/src/grammar.rs"),
        [APP, PARSER, PARSER_API]
    );
    assert_eq!(
        r.affected("crates/parser/src/keywords.txt"),
        [APP, PARSER, PARSER_API]
    );
}

#[test]
fn what_only_the_tests_of_a_library_have_selects_only_them() {
    let r = repo();
    assert_eq!(r.affected("crates/parser/cases/one.txt"), [PARSER]);
    assert_eq!(r.affected("crates/parser/cases/two.txt"), [PARSER]);
    assert_eq!(r.affected("crates/parser/src/grammar/tests.rs"), [PARSER]);
    assert_eq!(r.affected(TESTKIT), [PARSER, PARSER_API, TESTKIT]);
}

#[test]
fn a_large_lockfile_is_an_input_not_a_reason_to_run_on_every_change() {
    let r = repo();
    let lock = "crates/parser/pnpm-lock.yaml";
    r.write(
        lock,
        &format!("{}version: 1\n", "# dependency\n".repeat(24_000)),
    );
    let original = std::fs::read_to_string(r.root.join(PARSER)).unwrap()
        + "\npub fn read(p: &str) { let _ = std::fs::read(p); }\n";
    r.write(
        PARSER,
        &format!(
            "{original}\n#[test] fn lock() {{ let _ = include_str!(\"../pnpm-lock.yaml\"); }}\n"
        ),
    );
    assert!(r.affected("docs/notes.md").is_empty());
    assert!(r.affected(lock).iter().any(|path| path == PARSER));
}

#[test]
fn large_manifest_budget_applies_on_cache_hits_and_recovers_after_a_shrink() {
    let r = repo();
    let original = std::fs::read_to_string(r.root.join(PARSER)).unwrap()
        + "\npub fn read(p: &str) { let _ = std::fs::read(p); }\n";
    r.write(
        PARSER,
        &format!(
            r#"{original}
        #[test] fn locks() {{
            let _ = include_str!("../a/pnpm-lock.yaml");
            let _ = include_str!("../b/pnpm-lock.yaml");
        }}"#
        ),
    );
    let padding = format!("#{}\n", "x".repeat(4094));
    let half = padding.repeat(turbopath::MAX_CONFIG_FILE_BYTES as usize / 2 / padding.len() + 1);
    let first = "crates/parser/a/pnpm-lock.yaml";
    r.write(first, &half);
    r.write("crates/parser/b/pnpm-lock.yaml", &half);
    assert_eq!(r.affected("docs/notes.md"), [PARSER]);
    assert_eq!(r.affected("docs/notes.md"), [PARSER]);
    r.write(first, "version: 1\n");
    assert!(r.affected("docs/notes.md").is_empty());
}

#[test]
fn an_oversized_manifest_read_only_in_unit_tests_does_not_reach_consumers() {
    let r = repo();
    r.write("crates/parser/pnpm-lock.yaml", &"x".repeat(300_000));
    let original = std::fs::read_to_string(r.root.join(PARSER)).unwrap()
        + "\npub fn read(p: &str) { let _ = std::fs::read(p); }\n";
    r.write(
        PARSER,
        &format!(
            "{original}\n#[cfg(test)] mod check {{ const LOCK: &str = \
             include_str!(\"../pnpm-lock.yaml\"); }}\n"
        ),
    );
    assert_eq!(r.affected("docs/notes.md"), [PARSER]);
    r.write(
        PARSER,
        &format!("{original}\npub const LOCK: &str = include_str!(\"../pnpm-lock.yaml\");\n"),
    );
    assert_eq!(r.affected("docs/notes.md"), [APP, PARSER, PARSER_API]);
}

#[test]
fn the_toolchain_and_the_configuration_of_the_runner_select_every_test() {
    let r = repo();
    let all = [APP, PARSER, PARSER_API, TESTKIT];
    assert_eq!(r.affected(".config/nextest.toml"), all);
    assert_eq!(r.affected("Cargo.lock"), all);
    r.write("rust-toolchain.toml", "[toolchain]\nchannel = \"1.80.0\"\n");
    assert_eq!(r.affected("rust-toolchain.toml"), all);
    r.run(&["graph", "build"]);
    r.write("rust-toolchain.toml", "[toolchain]\nchannel = \"1.81.0\"\n");
    assert_eq!(r.affected("rust-toolchain.toml"), all);
}
