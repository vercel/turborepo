#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{path::PathBuf, process::Command};

use crate::support;

struct Repo {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Repo {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        Self { _tmp: tmp, root }
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    fn build(&self) {
        self.run(&["graph", "build"], &[]);
    }

    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> String {
        let o = Command::new(support::harness())
            .args(args)
            .current_dir(&self.root)
            .env("CARGO_HOME", self.root.join("../cargo-home"))
            .env_remove("TURBO_TRACE_DEBUG_NAMES")
            .env_remove("TURBO_TRACE_DEBUG_ROOT_READS")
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

    fn affected(&self, path: &str) -> Vec<String> {
        self.run(
            &["affected", "--tests", "cargo-test", "--changed", path],
            &[],
        )
        .lines()
        .map(str::to_owned)
        .collect()
    }

    fn affected_with_env(&self, path: &str, env: &[(&str, &str)]) -> Vec<String> {
        self.run(
            &["affected", "--tests", "cargo-test", "--changed", path],
            env,
        )
        .lines()
        .map(str::to_owned)
        .collect()
    }
}

fn write_testkit(r: &Repo) {
    r.write(
        "crates/testkit/Cargo.toml",
        "[package]\nname = \"testkit\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    r.write(
        "crates/testkit/src/lib.rs",
        "pub mod setup;\npub use setup::workspace_root;\n",
    );
    r.write(
        "crates/testkit/src/setup.rs",
        r#"use std::path::{Path, PathBuf};

pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn fixtures_dir() -> PathBuf {
    workspace_root().join("fixtures")
}

pub fn read_fixture(name: &str) -> String {
    std::fs::read_to_string(fixtures_dir().join(name)).unwrap()
}
"#,
    );
}

#[test]
fn bounded_root_helper_skips_license_and_keeps_fixture_source_and_manifest() {
    let r = Repo::new();
    r.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/testkit\", \"crates/app\", \
         \"crates/downstream\"]\nresolver = \"2\"\n",
    );
    r.write("LICENSE", "MIT\n");
    r.write("docs/notes.md", "notes\n");
    r.write("fixtures/alpha.json", "{}\n");
    r.write("fixtures/beta.json", "{}\n");
    write_testkit(&r);
    r.write(
        "crates/app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\ntestkit = { path = \"../testkit\" }\n",
    );
    r.write("crates/app/src/lib.rs", "pub fn answer() -> u32 { 42 }\n");
    r.write(
        "crates/app/tests/bounded.rs",
        r#"use testkit::workspace_root;

#[test]
fn reads_alpha() {
    let path = workspace_root().join("fixtures/alpha.json");
    let _ = std::fs::read_to_string(path).unwrap();
    let _ = app::answer();
}
"#,
    );
    r.write(
        "crates/downstream/Cargo.toml",
        "[package]\nname = \"downstream\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\napp = { path = \"../app\" }\n",
    );
    r.write(
        "crates/downstream/src/lib.rs",
        "pub fn doubled() -> u32 { app::answer() * 2 }\n",
    );
    r.build();

    let on_license = r.affected("LICENSE");
    assert!(
        on_license.is_empty(),
        "LICENSE must not select bounded root-helper consumers: {on_license:?}"
    );

    let on_alpha = r.affected("fixtures/alpha.json");
    assert!(
        on_alpha.contains(&"crates/app/tests/bounded.rs".to_string()),
        "positive fixture must select bounded consumer: {on_alpha:?}"
    );
    assert!(
        !on_alpha.contains(&"crates/downstream/src/lib.rs".to_string()),
        "dev-dependency testkit must not leak into downstream consumers of app: {on_alpha:?}"
    );

    let on_docs = r.affected("docs/notes.md");
    assert!(
        on_docs.is_empty(),
        "unrelated file outside fixtures/ must not select bounded consumer: {on_docs:?}"
    );

    let on_beta = r.affected("fixtures/beta.json");
    assert!(
        on_beta.contains(&"crates/app/tests/bounded.rs".to_string())
            && !on_beta.contains(&"crates/downstream/src/lib.rs".to_string()),
        "testkit::setup::read_fixture bounds fixtures/ to app, not downstream: {on_beta:?}"
    );

    let on_src = r.affected("crates/app/src/lib.rs");
    assert!(
        on_src.contains(&"crates/app/src/lib.rs".to_string())
            && on_src.contains(&"crates/app/tests/bounded.rs".to_string())
            && on_src.contains(&"crates/downstream/src/lib.rs".to_string()),
        "positive source change must select crate and downstream tests: {on_src:?}"
    );

    let on_manifest = r.affected("crates/app/Cargo.toml");
    assert!(
        on_manifest.contains(&"crates/app/tests/bounded.rs".to_string()),
        "positive manifest change must select crate tests: {on_manifest:?}"
    );
}

#[test]
fn unknown_path_repo_scan_and_fn_pointer_stay_conservative() {
    let r = Repo::new();
    r.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\n  \"crates/testkit\",\n  \"crates/scanner\",\n  \
         \"crates/dynamic\",\n  \"crates/escape\",\n  \"crates/bounded\",\n]\nresolver = \"2\"\n",
    );
    r.write("LICENSE", "MIT\n");
    r.write("fixtures/only.txt", "ok\n");
    write_testkit(&r);

    for (name, body) in [
        (
            "scanner",
            r#"use testkit::workspace_root;
#[test]
fn scans_whole_repo() {
    let root = workspace_root();
    let _ = std::fs::read_dir(&root).unwrap();
}
"#,
        ),
        (
            "dynamic",
            r#"use testkit::workspace_root;
#[test]
fn reads_unknown_path() {
    let target = std::env::var("TARGET").unwrap();
    let _ = std::fs::read_to_string(workspace_root().join(target)).unwrap();
}
"#,
        ),
        (
            "escape",
            r#"use std::path::PathBuf;
use testkit::workspace_root;
#[test]
fn escapes_as_fn_pointer() {
    let get_root: fn() -> PathBuf = workspace_root;
    let _ = std::fs::read_to_string(get_root().join("LICENSE")).unwrap();
}
"#,
        ),
        (
            "bounded",
            r#"use testkit::workspace_root;
#[test]
fn reads_only_one_fixture() {
    let _ = std::fs::read_to_string(workspace_root().join("fixtures/only.txt")).unwrap();
}
"#,
        ),
    ] {
        r.write(
            &format!("crates/{name}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \
                 \"2021\"\n\n[dev-dependencies]\ntestkit = {{ path = \"../testkit\" }}\n"
            ),
        );
        r.write(&format!("crates/{name}/src/lib.rs"), "");
        r.write(&format!("crates/{name}/tests/check.rs"), body);
    }
    r.build();

    let on_license = r.affected("LICENSE");
    for conservative in [
        "crates/scanner/tests/check.rs",
        "crates/dynamic/tests/check.rs",
        "crates/escape/tests/check.rs",
    ] {
        assert!(
            on_license.contains(&conservative.to_string()),
            "{conservative} must stay conservative on LICENSE: {on_license:?}"
        );
    }
    assert!(
        !on_license.contains(&"crates/bounded/tests/check.rs".to_string()),
        "bounded consumer must stay unaffected by LICENSE: {on_license:?}"
    );
}

#[test]
fn source_byte_reader_loop_bounds_scanned_directories_and_skips_license() {
    let r = Repo::new();
    r.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/testkit\", \"crates/audit\"]\nresolver = \"2\"\n",
    );
    r.write("LICENSE", "MIT\n");
    r.write("packages/web/index.js", "export const x = 1;\n");
    write_testkit(&r);
    r.write(
        "crates/audit/Cargo.toml",
        "[package]\nname = \"audit\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\ntestkit = { path = \"../testkit\" }\n",
    );
    r.write("crates/audit/src/lib.rs", "");
    r.write(
        "crates/audit/tests/source_scan.rs",
        r#"use testkit::workspace_root;

#[test]
fn checks_source_bytes_in_crates_and_packages() {
    let root = workspace_root();
    for dir in ["crates", "packages"] {
        let p = root.join(dir);
        let _ = std::fs::read_dir(&p).unwrap();
    }
}
"#,
    );
    r.build();

    let on_license = r.affected("LICENSE");
    assert!(
        !on_license.contains(&"crates/audit/tests/source_scan.rs".to_string()),
        "source-byte reader over [crates, packages] must skip LICENSE: {on_license:?}"
    );

    let on_pkg = r.affected("packages/web/index.js");
    assert!(
        on_pkg.contains(&"crates/audit/tests/source_scan.rs".to_string()),
        "edit under packages/ must select source-byte reader: {on_pkg:?}"
    );

    let on_crate = r.affected("crates/testkit/src/setup.rs");
    assert!(
        on_crate.contains(&"crates/audit/tests/source_scan.rs".to_string()),
        "edit under crates/ must select source-byte reader: {on_crate:?}"
    );
}

#[test]
fn symlink_alias_and_directory_addition_remain_selected() {
    let r = Repo::new();
    r.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/testkit\", \"crates/scan\"]\nresolver = \"2\"\n",
    );
    r.write("LICENSE", "MIT\n");
    r.write("fixtures/a/data.json", "{}\n");
    r.write("shared/target.txt", "v1\n");
    #[cfg(unix)]
    std::os::unix::fs::symlink("../shared/target.txt", r.root.join("fixtures/linked.txt")).unwrap();
    write_testkit(&r);
    r.write(
        "crates/scan/Cargo.toml",
        "[package]\nname = \"scan\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\ntestkit = { path = \"../testkit\" }\n",
    );
    r.write("crates/scan/src/lib.rs", "");
    r.write(
        "crates/scan/tests/dir_scan.rs",
        r#"use testkit::workspace_root;

#[test]
fn lists_fixtures_tree() {
    let dir = workspace_root().join("fixtures");
    let _ = std::fs::read_dir(&dir).unwrap();
}
"#,
    );
    r.build();

    let on_license = r.affected("LICENSE");
    assert!(
        !on_license.contains(&"crates/scan/tests/dir_scan.rs".to_string()),
        "LICENSE must not select fixtures directory reader: {on_license:?}"
    );

    #[cfg(unix)]
    {
        let on_target = r.affected("shared/target.txt");
        assert!(
            on_target.contains(&"crates/scan/tests/dir_scan.rs".to_string()),
            "symlink alias target outside fixtures/ must select directory reader: {on_target:?}"
        );
    }

    r.write("fixtures/added_dir/new.json", "{\"added\": true}\n");
    let on_added = r.affected("fixtures/added_dir/new.json");
    assert!(
        on_added.contains(&"crates/scan/tests/dir_scan.rs".to_string()),
        "directory addition under fixtures/ must select directory reader: {on_added:?}"
    );
}

#[test]
fn spawned_cargo_keeps_manifest_lockfile_config_and_transitive_crates() {
    let r = Repo::new();
    r.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\n  \"crates/core\",\n  \"crates/cli\",\n  \
         \"crates/unrelated\",\n  \"crates/testkit\",\n  \"crates/runner\",\n  \
         \"crates/unscoped\",\n]\nresolver = \"2\"\n",
    );
    r.write("Cargo.lock", "# lockfile\n");
    r.write(".cargo/config.toml", "[build]\n");
    r.write("LICENSE", "MIT\n");

    r.write(
        "crates/core/Cargo.toml",
        "[package]\nname = \"corelib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    r.write("crates/core/src/lib.rs", "pub fn version() -> u32 { 1 }\n");

    r.write(
        "crates/cli/Cargo.toml",
        "[package]\nname = \"cli\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\ncorelib = { path = \"../core\" }\n",
    );
    r.write(
        "crates/cli/src/main.rs",
        "fn main() { println!(\"{}\", corelib::version()); }\n",
    );

    r.write(
        "crates/unrelated/Cargo.toml",
        "[package]\nname = \"unrelated\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    r.write("crates/unrelated/src/lib.rs", "pub fn other() {}\n");

    write_testkit(&r);
    r.write(
        "crates/testkit/src/lib.rs",
        "pub mod command;\npub mod setup;\npub use setup::workspace_root;\n",
    );
    r.write(
        "crates/testkit/src/command.rs",
        r#"use std::process::Command;
use crate::setup::workspace_root;

pub fn build_cli() {
    let root = workspace_root();
    let _ = Command::new("cargo")
        .args(["build", "--package", "cli", "--bin", "cli"])
        .current_dir(&root)
        .status();
}
"#,
    );

    r.write(
        "crates/runner/Cargo.toml",
        "[package]\nname = \"runner\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\ntestkit = { path = \"../testkit\" }\n",
    );
    r.write("crates/runner/src/lib.rs", "");
    r.write(
        "crates/runner/tests/run_cli.rs",
        "#[test]\nfn runs_built_cli() { testkit::command::build_cli(); }\n",
    );

    r.write(
        "crates/unscoped/Cargo.toml",
        "[package]\nname = \"unscoped\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\ntestkit = { path = \"../testkit\" }\n",
    );
    r.write("crates/unscoped/src/lib.rs", "");
    r.write(
        "crates/unscoped/tests/all.rs",
        r#"use std::process::Command;
use testkit::workspace_root;

#[test]
fn runs_unscoped_cargo() {
    let _ = Command::new("cargo")
        .arg("test")
        .current_dir(workspace_root())
        .status();
}
"#,
    );
    r.build();

    let on_license = r.affected("LICENSE");
    assert!(
        !on_license.contains(&"crates/runner/tests/run_cli.rs".to_string()),
        "scoped cargo build must not select on LICENSE: {on_license:?}"
    );
    assert!(
        on_license.contains(&"crates/unscoped/tests/all.rs".to_string()),
        "unscoped cargo invocation must stay conservative on LICENSE: {on_license:?}"
    );

    for cargo_input in [
        "Cargo.toml",
        "Cargo.lock",
        ".cargo/config.toml",
        "crates/cli/src/main.rs",
        "crates/core/src/lib.rs",
    ] {
        let sel = r.affected(cargo_input);
        assert!(
            sel.contains(&"crates/runner/tests/run_cli.rs".to_string()),
            "spawned cargo input {cargo_input} must select runner test: {sel:?}"
        );
    }

    let on_unrelated = r.affected("crates/unrelated/src/lib.rs");
    assert!(
        !on_unrelated.contains(&"crates/runner/tests/run_cli.rs".to_string()),
        "unrelated crate outside cli build deps must not select runner test: {on_unrelated:?}"
    );
}

#[test]
fn second_independent_dependency_preserves_selection() {
    let r = Repo::new();
    r.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/testkit\", \"crates/dual\"]\nresolver = \"2\"\n",
    );
    r.write("LICENSE", "MIT\n");
    r.write("fixtures/alpha.json", "{}\n");
    write_testkit(&r);
    r.write(
        "crates/dual/Cargo.toml",
        "[package]\nname = \"dual\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\ntestkit = { path = \"../testkit\" }\n",
    );
    r.write("crates/dual/src/lib.rs", "");
    r.write(
        "crates/dual/tests/dual.rs",
        r#"use std::path::Path;
use testkit::workspace_root;

#[test]
fn reads_fixture_and_license() {
    let _ = std::fs::read_to_string(workspace_root().join("fixtures/alpha.json")).unwrap();
    let _ = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../LICENSE")).unwrap();
}
"#,
    );
    r.build();

    let on_license = r.affected("LICENSE");
    assert!(
        on_license.contains(&"crates/dual/tests/dual.rs".to_string()),
        "reader with second independent dependency on LICENSE must stay selected: {on_license:?}"
    );
}

#[test]
fn tuple_array_fixture_loop_bounds_manifest_dir_reads() {
    let r = Repo::new();
    r.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/lockfiles\"]\nresolver = \"2\"\n",
    );
    r.write("LICENSE", "MIT\n");
    r.write("examples/with-berry/yarn.lock", "v1\n");
    r.write("crates/lockfiles/examples/local.lock", "v2\n");
    r.write(
        "crates/lockfiles/Cargo.toml",
        "[package]\nname = \"lockfiles\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    r.write(
        "crates/lockfiles/src/lib.rs",
        r#"#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn parses_fixtures() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let cases = [
            ("../../examples/with-berry/yarn.lock", 1usize),
            ("examples/local.lock", 2usize),
        ];
        for (relative, _expected) in cases {
            let _ = std::fs::read(root.join(relative)).unwrap();
        }
    }
}
"#,
    );
    r.build();

    let on_license = r.affected("LICENSE");
    assert!(
        !on_license.contains(&"crates/lockfiles/src/lib.rs".to_string()),
        "bounded tuple-array fixture loop must skip LICENSE: {on_license:?}"
    );

    for fixture in [
        "examples/with-berry/yarn.lock",
        "crates/lockfiles/examples/local.lock",
    ] {
        let sel = r.affected(fixture);
        assert!(
            sel.contains(&"crates/lockfiles/src/lib.rs".to_string()),
            "listed fixture {fixture} must select lockfiles test: {sel:?}"
        );
    }

    // Shadow toggle is active when built with debug-knobs; verify env plumbing
    // never errors even without debug-knobs.
    let _ = r.affected_with_env("LICENSE", &[("TURBO_TRACE_DEBUG_ROOT_READS", "0")]);
}

#[test]
fn exact_file_consumer_skips_sibling_fixture() {
    let r = Repo::new();
    r.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/rootkit\", \"crates/consumer\"]\nresolver = \"2\"\n",
    );
    r.write("LICENSE", "MIT\n");
    r.write("fixtures/alpha.json", "{}\n");
    r.write("fixtures/beta.json", "{}\n");
    r.write(
        "crates/rootkit/Cargo.toml",
        "[package]\nname = \"rootkit\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    r.write(
        "crates/rootkit/src/lib.rs",
        r#"use std::path::{Path, PathBuf};

pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}
"#,
    );
    r.write(
        "crates/consumer/Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\nrootkit = { path = \"../rootkit\" }\n",
    );
    r.write("crates/consumer/src/lib.rs", "");
    r.write(
        "crates/consumer/tests/exact.rs",
        r#"use rootkit::workspace_root;

#[test]
fn reads_only_alpha() {
    let _ = std::fs::read_to_string(workspace_root().join("fixtures/alpha.json")).unwrap();
}
"#,
    );
    r.build();

    assert!(r.affected("LICENSE").is_empty());
    assert!(
        r.affected("fixtures/alpha.json")
            .contains(&"crates/consumer/tests/exact.rs".to_string())
    );
    assert!(
        !r.affected("fixtures/beta.json")
            .contains(&"crates/consumer/tests/exact.rs".to_string())
    );
}

#[test]
fn newline_separated_aliased_reexport_propagates_to_downstream_consumer() {
    let r = Repo::new();
    r.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/rootkit\", \"crates/consumer\"]\nresolver = \"2\"\n",
    );
    r.write("LICENSE", "MIT\n");
    r.write("fixtures/alpha.json", "{}\n");
    r.write(
        "crates/rootkit/Cargo.toml",
        "[package]\nname = \"rootkit\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    r.write(
        "crates/rootkit/src/setup.rs",
        r#"use std::path::{Path, PathBuf};

pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}
"#,
    );
    // Whitespace-separated `pub\nuse\n...` with no `"pub "` or `"use "` substring.
    r.write(
        "crates/rootkit/src/lib.rs",
        "pub mod setup;\npub\nuse\nsetup::workspace_root as ws_root;\n",
    );
    r.write(
        "crates/consumer/Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\nrootkit = { path = \"../rootkit\" }\n",
    );
    r.write("crates/consumer/src/lib.rs", "");
    r.write(
        "crates/consumer/tests/aliased.rs",
        r#"#[test]
fn reads_alpha_via_alias() {
    let _ = std::fs::read_to_string(rootkit::ws_root().join("fixtures/alpha.json")).unwrap();
}
"#,
    );
    r.build();

    assert!(r.affected("LICENSE").is_empty());
    assert!(
        r.affected("fixtures/alpha.json")
            .contains(&"crates/consumer/tests/aliased.rs".to_string()),
        "newline-separated aliased pub use must propagate to downstream consumers"
    );
}

#[test]
fn deeply_nested_use_group_retains_conservative_producer_fallback() {
    let r = Repo::new();
    r.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/rootkit\", \"crates/consumer\"]\nresolver = \"2\"\n",
    );
    r.write("LICENSE", "MIT\n");
    r.write(
        "crates/rootkit/Cargo.toml",
        "[package]\nname = \"rootkit\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    r.write(
        "crates/rootkit/src/lib.rs",
        r#"use std::path::{Path, PathBuf};

pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}
"#,
    );
    r.write(
        "crates/consumer/Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\nrootkit = { path = \"../rootkit\" }\n",
    );
    let nested_use = format!(
        "use rootkit::{}workspace_root{};\n",
        "{".repeat(200),
        "}".repeat(200)
    );
    r.write("crates/consumer/src/lib.rs", &nested_use);
    r.write(
        "crates/consumer/tests/nested.rs",
        r#"#[test]
fn smoke() {
    let _ = std::fs::read(rootkit::workspace_root().join("fixtures/alpha.json"));
}
"#,
    );
    r.build();

    let on_license = r.affected("LICENSE");
    assert!(
        on_license.contains(&"crates/consumer/tests/nested.rs".to_string()),
        "incomplete use parsing must preserve conservative root fallback: {on_license:?}"
    );
}

#[test]
fn oversized_use_prefix_retains_conservative_producer_fallback() {
    let r = Repo::new();
    r.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/rootkit\", \"crates/consumer\"]\nresolver = \"2\"\n",
    );
    r.write("LICENSE", "MIT\n");
    r.write(
        "crates/rootkit/Cargo.toml",
        "[package]\nname = \"rootkit\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    r.write(
        "crates/rootkit/src/lib.rs",
        r#"use std::path::{Path, PathBuf};

pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}
"#,
    );
    r.write(
        "crates/consumer/Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\nrootkit = { path = \"../rootkit\" }\n",
    );
    let items: String = (0..256).map(|i| format!("b as c{i},")).collect();
    let wide_use = format!("use {}::{{{items}}};\n", "a".repeat(4096));
    r.write("crates/consumer/src/lib.rs", &wide_use);
    r.write(
        "crates/consumer/tests/wide.rs",
        r#"#[test]
fn smoke() {
    let _ = std::fs::read(rootkit::workspace_root().join("fixtures/alpha.json"));
}
"#,
    );
    r.build();

    let on_license = r.affected("LICENSE");
    assert!(
        on_license.contains(&"crates/consumer/tests/wide.rs".to_string()),
        "an exhausted use byte budget must preserve conservative root fallback: {on_license:?}"
    );
}

#[test]
fn exhausted_cargo_budget_keeps_sibling_build_inputs() {
    let r = Repo::new();
    r.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/testkit\", \"crates/group/app\", \"crates/dep\", \
         \"crates/runner\"]\nresolver = \"2\"\n",
    );
    write_testkit(&r);
    for (dir, name, deps) in [
        (
            "group/app",
            "app",
            "[dependencies]\ndep = { path = \"../../dep\" }\n",
        ),
        ("dep", "dep", ""),
        (
            "runner",
            "runner",
            "[dev-dependencies]\ntestkit = { path = \"../testkit\" }\n",
        ),
    ] {
        r.write(
            &format!("crates/{dir}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{deps}"
            ),
        );
        r.write(&format!("crates/{dir}/src/lib.rs"), "");
    }
    // The helper's own root does not contain `crates/dep`.
    r.write(
        "crates/testkit/src/setup.rs",
        r#"use std::path::{Path, PathBuf};

pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../group")
}

pub fn read_fixture(name: &str) -> String {
    std::fs::read_to_string(name).unwrap()
}
"#,
    );
    for (file, extra) in [("within", 1), ("build", 300), ("zz_after", 1)] {
        let test_src = format!(
            "use std::process::Command;\n#[test]\nfn builds() {{\n    let _ = \
             Command::new(\"cargo\").current_dir(testkit::workspace_root()).args([\"build\", \
             \"-p\", \"app\"]){}.status();\n}}\n",
            ".arg(\"--locked\")".repeat(extra)
        );
        r.write(&format!("crates/runner/tests/{file}.rs"), &test_src);
    }
    r.build();

    let baseline = r.affected_with_env(
        "crates/dep/src/lib.rs",
        &[("TURBO_TRACE_DEBUG_ROOT_READS", "0")],
    );
    assert!(
        !baseline.contains(&"crates/runner/tests/within.rs".to_string()),
        "the producer fallback alone must not cover the dependency: {baseline:?}"
    );
    let on_dep = r.affected("crates/dep/src/lib.rs");
    for file in ["within", "build", "zz_after"] {
        assert!(
            on_dep.contains(&format!("crates/runner/tests/{file}.rs")),
            "an exhausted Cargo budget must keep sibling build inputs of {file}: {on_dep:?}"
        );
    }
}

#[test]
fn oversized_constant_join_retains_conservative_fallback() {
    let r = Repo::new();
    r.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/rootkit\", \"crates/consumer\"]\nresolver = \"2\"\n",
    );
    r.write("LICENSE", "MIT\n");
    r.write(
        "crates/rootkit/Cargo.toml",
        "[package]\nname = \"rootkit\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    r.write(
        "crates/rootkit/src/lib.rs",
        r#"use std::path::{Path, PathBuf};

pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}
"#,
    );
    r.write(
        "crates/consumer/Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\nrootkit = { path = \"../rootkit\" }\n",
    );
    r.write("crates/consumer/src/lib.rs", "");
    let seg = "a".repeat(512);
    let joins = ".join(BIG)".repeat(32);
    let test_src = format!(
        "use rootkit::workspace_root;\nconst BIG: &str = \"{seg}\";\n#[test]\nfn oversized_join() \
         {{\n    let _ = std::fs::read(workspace_root(){joins});\n}}\n"
    );
    r.write("crates/consumer/tests/oversized.rs", &test_src);
    r.build();

    let on_license = r.affected("LICENSE");
    assert!(
        on_license.contains(&"crates/consumer/tests/oversized.rs".to_string()),
        "oversized constant join must stay conservative: {on_license:?}"
    );
}
