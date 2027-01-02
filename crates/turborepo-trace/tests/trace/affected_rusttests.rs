#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use turborepo_trace::{
    ExitCode,
    commands::{AffectedCmd, BuildCmd, BuildOpts, GraphLoc, LangArgs, affected, graph_build},
};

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
    r.build();
    r
}

fn temp_repo(files: &[(&str, &str)]) -> Repo {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let r = Repo { _tmp: tmp, root };
    for (rel, text) in files {
        r.write(rel, text);
    }
    r
}

impl Repo {
    fn loc(&self) -> GraphLoc {
        GraphLoc {
            root: Some(self.root.clone()),
            cwd: Some(self.root.clone()),
            ..Default::default()
        }
    }

    fn build(&self) {
        self.build_with(BuildOpts::default());
    }

    fn build_with(&self, opts: BuildOpts) {
        let mut out = Vec::new();
        let code = graph_build(
            BuildCmd {
                loc: self.loc(),
                opts,
                json: false,
            },
            &mut out,
        )
        .expect("build graph");
        assert_eq!(code, ExitCode::SUCCESS);
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    fn affected(&self, path: &str) -> Vec<String> {
        let mut out = Vec::new();
        let code = affected(
            AffectedCmd {
                tests: vec!["cargo-test".to_owned()],
                changed: vec![path.to_owned()],
                loc: self.loc(),
                ..Default::default()
            },
            &(),
            &mut out,
        )
        .expect("run affected");
        assert_eq!(code, ExitCode::SUCCESS);
        String::from_utf8(out)
            .unwrap()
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
    r.build();
    r.write("rust-toolchain.toml", "[toolchain]\nchannel = \"1.81.0\"\n");
    assert_eq!(r.affected("rust-toolchain.toml"), all);
}

#[test]
fn rust_cfg_options_select_expected_test_ids() {
    let r = temp_repo(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\n  \"crates/app\",\n  \"crates/linux_dep\",\n  \
             \"crates/win_dep\",\n  \"crates/default_dep\",\n  \"crates/extra_dep\",\n  \
             \"crates/unrelated\",\n]\nresolver = \"2\"\n",
        ),
        (
            "crates/app/Cargo.toml",
            r#"[package]
name = "app"
version = "0.1.0"
edition = "2021"

[features]
default = ["dep:default_dep"]
extra = ["dep:extra_dep"]

[dependencies]
default_dep = { path = "../default_dep", optional = true }
extra_dep = { path = "../extra_dep", optional = true }

[target.'cfg(target_os = "linux")'.dependencies]
linux_dep = { path = "../linux_dep" }

[target.'cfg(windows)'.dependencies]
win_dep = { path = "../win_dep" }
"#,
        ),
        (
            "crates/app/src/lib.rs",
            r#"#[cfg(target_os = "linux")]
mod linux_impl;
#[cfg(windows)]
mod win_impl;
#[cfg(target_os = "macos")]
mod mac_impl;

pub fn api() -> u32 { 1 }
#[test] fn app_unit() { assert_eq!(api(), 1); }
"#,
        ),
        (
            "crates/app/src/linux_impl.rs",
            "pub fn os() -> &'static str { \"linux\" }\n",
        ),
        (
            "crates/app/src/win_impl.rs",
            "pub fn os() -> &'static str { \"windows\" }\n",
        ),
        (
            "crates/app/src/mac_impl.rs",
            "pub fn os() -> &'static str { \"macos\" }\n",
        ),
        (
            "crates/app/tests/platform.rs",
            "#[test] fn checks_platform() { assert_eq!(app::api(), 1); }\n",
        ),
        (
            "crates/linux_dep/Cargo.toml",
            "[package]\nname = \"linux_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "crates/linux_dep/src/lib.rs",
            "pub fn tag() -> u32 { 1 }\n#[test] fn linux_dep_unit() {}\n",
        ),
        (
            "crates/win_dep/Cargo.toml",
            "[package]\nname = \"win_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "crates/win_dep/src/lib.rs",
            "pub fn tag() -> u32 { 2 }\n#[test] fn win_dep_unit() {}\n",
        ),
        (
            "crates/default_dep/Cargo.toml",
            "[package]\nname = \"default_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "crates/default_dep/src/lib.rs",
            "pub fn tag() -> u32 { 3 }\n#[test] fn default_dep_unit() {}\n",
        ),
        (
            "crates/extra_dep/Cargo.toml",
            "[package]\nname = \"extra_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "crates/extra_dep/src/lib.rs",
            "pub fn tag() -> u32 { 4 }\n#[test] fn extra_dep_unit() {}\n",
        ),
        (
            "crates/unrelated/Cargo.toml",
            "[package]\nname = \"unrelated\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "crates/unrelated/src/lib.rs",
            "pub fn stay() -> u32 { 0 }\n#[test] fn unrelated_unit() {}\n",
        ),
    ]);

    let app_tests = ["crates/app/src/lib.rs", "crates/app/tests/platform.rs"];

    // Linux target, default features.
    r.build_with(BuildOpts {
        target: Some("x86_64-unknown-linux-gnu".to_owned()),
        ..Default::default()
    });
    assert_eq!(r.affected("crates/app/src/linux_impl.rs"), app_tests);
    assert_eq!(
        r.affected("crates/linux_dep/src/lib.rs"),
        [
            "crates/app/src/lib.rs",
            "crates/app/tests/platform.rs",
            "crates/linux_dep/src/lib.rs",
        ]
    );
    assert_eq!(r.affected("crates/app/src/win_impl.rs"), [""; 0]);
    assert_eq!(r.affected("crates/app/src/mac_impl.rs"), [""; 0]);
    assert_eq!(
        r.affected("crates/win_dep/src/lib.rs"),
        ["crates/win_dep/src/lib.rs"]
    );
    assert_eq!(
        r.affected("crates/default_dep/src/lib.rs"),
        [
            "crates/app/src/lib.rs",
            "crates/app/tests/platform.rs",
            "crates/default_dep/src/lib.rs",
        ]
    );
    assert_eq!(
        r.affected("crates/extra_dep/src/lib.rs"),
        ["crates/extra_dep/src/lib.rs"]
    );

    // Windows target.
    r.build_with(BuildOpts {
        target: Some("x86_64-pc-windows-msvc".to_owned()),
        ..Default::default()
    });
    assert_eq!(r.affected("crates/app/src/win_impl.rs"), app_tests);
    assert_eq!(
        r.affected("crates/win_dep/src/lib.rs"),
        [
            "crates/app/src/lib.rs",
            "crates/app/tests/platform.rs",
            "crates/win_dep/src/lib.rs",
        ]
    );
    assert_eq!(r.affected("crates/app/src/linux_impl.rs"), [""; 0]);
    assert_eq!(
        r.affected("crates/linux_dep/src/lib.rs"),
        ["crates/linux_dep/src/lib.rs"]
    );

    // --all-targets keeps every target branch and target-gated dependency.
    r.build_with(BuildOpts {
        target: Some("x86_64-unknown-linux-gnu".to_owned()),
        all_targets: true,
        ..Default::default()
    });
    assert_eq!(r.affected("crates/app/src/linux_impl.rs"), app_tests);
    assert_eq!(r.affected("crates/app/src/win_impl.rs"), app_tests);
    assert_eq!(r.affected("crates/app/src/mac_impl.rs"), app_tests);
    assert_eq!(
        r.affected("crates/win_dep/src/lib.rs"),
        [
            "crates/app/src/lib.rs",
            "crates/app/tests/platform.rs",
            "crates/win_dep/src/lib.rs",
        ]
    );

    // --no-default-features disables default_dep.
    r.build_with(BuildOpts {
        target: Some("x86_64-unknown-linux-gnu".to_owned()),
        lang: LangArgs {
            no_default_features: true,
            ..Default::default()
        },
        ..Default::default()
    });
    assert_eq!(
        r.affected("crates/default_dep/src/lib.rs"),
        ["crates/default_dep/src/lib.rs"]
    );
    assert_eq!(
        r.affected("crates/extra_dep/src/lib.rs"),
        ["crates/extra_dep/src/lib.rs"]
    );

    // --no-default-features --features extra enables only extra_dep.
    r.build_with(BuildOpts {
        target: Some("x86_64-unknown-linux-gnu".to_owned()),
        lang: LangArgs {
            features: vec!["extra".to_owned()],
            no_default_features: true,
            ..Default::default()
        },
        ..Default::default()
    });
    assert_eq!(
        r.affected("crates/default_dep/src/lib.rs"),
        ["crates/default_dep/src/lib.rs"]
    );
    assert_eq!(
        r.affected("crates/extra_dep/src/lib.rs"),
        [
            "crates/app/src/lib.rs",
            "crates/app/tests/platform.rs",
            "crates/extra_dep/src/lib.rs",
        ]
    );

    // --all-features enables both default_dep and extra_dep without leaking to
    // unrelated.
    r.build_with(BuildOpts {
        target: Some("x86_64-unknown-linux-gnu".to_owned()),
        lang: LangArgs {
            all_features: true,
            ..Default::default()
        },
        ..Default::default()
    });
    assert_eq!(
        r.affected("crates/default_dep/src/lib.rs"),
        [
            "crates/app/src/lib.rs",
            "crates/app/tests/platform.rs",
            "crates/default_dep/src/lib.rs",
        ]
    );
    assert_eq!(
        r.affected("crates/extra_dep/src/lib.rs"),
        [
            "crates/app/src/lib.rs",
            "crates/app/tests/platform.rs",
            "crates/extra_dep/src/lib.rs",
        ]
    );
}
