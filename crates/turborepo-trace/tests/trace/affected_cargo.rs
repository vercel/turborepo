#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    process::Command,
};

use turbopath::AbsoluteSystemPathBuf;
use turborepo_repository::toolchain::ProbeEnv;
use turborepo_scm::SCM;
use turborepo_trace::{
    AffectedRequest, CargoSelection, CargoTests, Changes, Framework, Packages, Repo, affected,
    affected_cargo_packages,
};

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-C", root.to_str().unwrap()])
        .args(["-c", "user.email=test@example.com", "-c", "user.name=test"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn cargo(root: &Path, args: &[&str]) {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new("cargo")
        .current_dir(root)
        .env("CARGO_HOME", home.path())
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "cargo {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn members(root: &Path, env: &ProbeEnv) -> HashMap<String, String> {
    let out = env
        .command("cargo", root)
        .current_dir(root)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "cargo metadata: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let ids: Vec<&str> = v["workspace_members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect();
    v["packages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| ids.contains(&p["id"].as_str().unwrap()))
        .map(|p| {
            (
                p["id"].as_str().unwrap().to_owned(),
                p["name"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn selected(root: &Path) -> Option<BTreeMap<String, CargoTests>> {
    let home = tempfile::tempdir().unwrap();
    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        home.path().to_str().unwrap().to_owned(),
    )]);
    selected_with_probe(root, &env)
}

fn selected_with_probe(root: &Path, env: &ProbeEnv) -> Option<BTreeMap<String, CargoTests>> {
    selection(root, env).map(|selection| selection.packages)
}

fn selection(root: &Path, env: &ProbeEnv) -> Option<CargoSelection> {
    let abs = AbsoluteSystemPathBuf::try_from(root).unwrap();
    let scm = SCM::new(&abs);
    let packages = Packages::default();
    let turbo_json = abs.join_component("turbo.json");
    let cache = abs.join_components(&[".turbo", "cache"]);
    let repo = Repo {
        root: &abs,
        cwd: &abs,
        packages: &packages,
        scm: &scm,
        root_turbo_json: &turbo_json,
        cache_dir: &cache,
    };
    affected_cargo_packages(
        &repo,
        &members(root, env),
        &[],
        Some("HEAD".to_owned()),
        None,
        env,
    )
    .unwrap()
}

fn workspace(root: &Path, lib_a_toml: &str) {
    write(root, "turbo.json", "{\"tasks\":{\"test\":{}}}\n");
    write(
        root,
        ".config/nextest.toml",
        "[profile.default]\nfail-fast = false\n",
    );
    write(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/app\", \"crates/lib-a\"]\nresolver = \"2\"\n",
    );
    write(
        root,
        "crates/app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\nlib-a = { path = \"../lib-a\" }\n",
    );
    write(
        root,
        "crates/app/src/main.rs",
        "fn main() {\n    let _ = lib_a::greeting();\n}\n",
    );
    write(root, "crates/lib-a/Cargo.toml", lib_a_toml);
    git(root, &["init", "-q"]);
}

fn commit(root: &Path, message: &str) {
    cargo(root, &["generate-lockfile", "--offline"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", message]);
}

fn change(root: &Path, rel: &str, text: &str) {
    let before = std::fs::read_to_string(root.join(rel)).unwrap();
    write(root, rel, &format!("{before}{text}"));
}

fn temp_repo() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    (tmp, root)
}

fn sibling_path(root: &Path, rel: &str, absolute: bool) -> String {
    if absolute {
        root.join("crates")
            .join(rel)
            .display()
            .to_string()
            .replace('\\', "\\\\")
    } else {
        format!("../{rel}")
    }
}

#[test]
fn in_package_targets_still_narrow() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        "pub fn greeting() -> &'static str {\n    \"hello\"\n}\n",
    );
    commit(&root, "base");
    change(
        &root,
        "crates/lib-a/src/lib.rs",
        "pub fn farewell() -> &'static str {\n    \"bye\"\n}\n",
    );
    assert_eq!(
        selected(&root),
        Some(BTreeMap::from([
            ("app".to_owned(), CargoTests::Package),
            ("lib-a".to_owned(), CargoTests::Package),
        ])),
        "a change to lib-a selects it and the app that links it"
    );
}

#[test]
fn workspace_path_entries_affect_consumers_and_explicit_readers() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(&root, "crates/lib-a/src/lib.rs", "pub fn greeting() {}\n");
    write(
        &root,
        "crates/app/tests/manifest.rs",
        "#[test] fn manifest() { assert!(!include_str!(\"../../../Cargo.toml\").is_empty()); }\n",
    );
    commit(&root, "base");
    change(
        &root,
        "Cargo.toml",
        "\n[workspace.dependencies]\nlib-a = { path = 'crates/lib-a' }\n",
    );
    assert_eq!(
        selected(&root),
        Some(BTreeMap::from([(
            "app".to_owned(),
            CargoTests::Integration(["manifest".to_owned()].into())
        )]))
    );
    write(
        &root,
        "crates/app/Cargo.toml",
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = \
         '2021'\n[dependencies]\nlib-a.workspace = true\n",
    );
    assert_eq!(
        selected(&root),
        Some(BTreeMap::from([("app".to_owned(), CargoTests::Package)]))
    );
    change(&root, "Cargo.toml", "\n[profile.test]\nopt-level = 1\n");
    assert_eq!(selected(&root).unwrap().len(), 2);
}

#[test]
fn adopting_a_workspace_dependency_can_enable_tests_in_an_unchanged_member() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n[features]\nextra = []\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        "pub fn greeting() {}\n#[test] fn defaults() { assert!(!cfg!(feature = \"extra\")); }\n",
    );
    commit(&root, "base");
    change(
        &root,
        "Cargo.toml",
        "\n[workspace.dependencies]\nlib-a = { path = 'crates/lib-a' }\n",
    );
    write(
        &root,
        "crates/app/Cargo.toml",
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n[dependencies]\nlib-a = { \
         workspace = true, features = ['extra'] }\n",
    );
    assert_eq!(selected(&root).unwrap().len(), 2);
}

#[test]
fn changing_a_members_features_also_selects_other_consumers() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n[features]\nextra=[]\n",
    );
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers=['crates/*']\nresolver='2'\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        "pub fn greeting() -> bool { cfg!(feature = \"extra\") }\n",
    );
    for name in ["consumer", "unrelated"] {
        write(
            &root,
            &format!("crates/{name}/Cargo.toml"),
            &format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n"),
        );
        write(
            &root,
            &format!("crates/{name}/src/lib.rs"),
            "pub fn f() {}\n",
        );
    }
    change(
        &root,
        "crates/consumer/Cargo.toml",
        "[dependencies]\nlib-a={path='../lib-a'}\n",
    );
    write(
        &root,
        "crates/consumer/src/lib.rs",
        "#[test] fn check() { assert!(!lib_a::greeting()); }\n",
    );
    commit(&root, "baseline");
    write(
        &root,
        "crates/app/Cargo.toml",
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nlib-a={path='../\
         lib-a', features=['extra']}\n",
    );
    assert_eq!(
        selected(&root).unwrap().into_keys().collect::<Vec<_>>(),
        ["app", "consumer", "lib-a"]
    );
}

#[test]
fn caller_locations_in_another_module_keep_the_call_site_live() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n",
    );
    let source = "mod helper; pub fn greeting() -> u32 { helper::here() }\n";
    write(&root, "crates/lib-a/src/lib.rs", source);
    write(
        &root,
        "crates/lib-a/src/helper.rs",
        "#[track_caller] pub fn here() -> u32 { std::panic::Location::caller().line() }\n",
    );
    commit(&root, "base");
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        &format!("// shift the call\n{source}"),
    );
    assert_eq!(
        selected(&root).unwrap().into_keys().collect::<Vec<_>>(),
        ["app", "lib-a"]
    );
}

#[test]
fn a_dependency_can_observe_the_callers_position() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nhelper={path='.\
         ./helper'}\n",
    );
    write(
        &root,
        "crates/helper/Cargo.toml",
        "[package]\nname='helper'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        &root,
        "crates/helper/src/lib.rs",
        "mod inner; pub use inner::here;\n",
    );
    write(
        &root,
        "crates/helper/src/inner.rs",
        "#[track_caller] pub const fn here() -> u32 { std::panic::Location::caller().line() }\n",
    );
    let source = "pub fn greeting() -> u32 { helper::here() }\n";
    write(&root, "crates/lib-a/src/lib.rs", source);
    write(
        &root,
        "crates/app/src/main.rs",
        "fn main() {} #[test] fn line() { assert_eq!(lib_a::greeting(), 1); }\n",
    );
    commit(&root, "base");
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        &format!("// shift\n{source}"),
    );
    assert!(selected(&root).unwrap().contains_key("app"));
}

#[test]
fn a_sibling_module_can_install_the_consumers_panic_hook() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n",
    );
    let source = "pub fn div(a: u32, b: u32) -> u32 { a / b }\n";
    write(&root, "crates/lib-a/src/lib.rs", source);
    write(
        &root,
        "crates/app/src/main.rs",
        r#"mod hooks; fn main() {}
        #[test] fn check() { assert_eq!(hooks::line(|| lib_a::div(1, 0)), 1); }"#,
    );
    write(
        &root,
        "crates/app/src/hooks.rs",
        r#"use std::panic as p; pub fn line(f: fn() -> u32) -> u32 {
        let (tx, rx) = std::sync::mpsc::channel();
        let old = std::panic::take_hook();
        p::set_hook(Box::new(move |info| tx.send(info.location().unwrap().line()).unwrap()));
        let _ = std::panic::catch_unwind(f);
        p::set_hook(old);
        rx.try_recv().unwrap()
    }"#,
    );
    commit(&root, "base");
    write(&root, "crates/lib-a/src/lib.rs", &format!("\n{source}"));
    assert!(selected(&root).unwrap().contains_key("app"));
}

#[test]
fn computed_source_readers_see_test_scoped_paths_and_directories() {
    for body in [
        r#"fn bytes(p: &str) -> String { std::fs::read_to_string(p).unwrap() }
        #[test] fn check() { assert!(!bytes("src/lib.rs").contains("FORBIDDEN")); }"#,
        r#"fn check_dir(dir: &str) {
            for file in std::fs::read_dir(dir).unwrap() {
                let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
                assert!(!text.contains("FORBIDDEN"));
            }
        }
        #[test] fn check() { check_dir("src"); }"#,
    ] {
        let (_tmp, root) = temp_repo();
        workspace(
            &root,
            "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n",
        );
        write(&root, "crates/lib-a/src/lib.rs", "pub fn greeting() {}\n");
        write(&root, "crates/lib-a/tests/reader.rs", body);
        commit(&root, "base");
        change(&root, "crates/lib-a/src/lib.rs", "// FORBIDDEN\n");
        assert!(selected(&root).unwrap().contains_key("lib-a"), "{body}");
    }
}

#[test]
fn computed_directory_reads_in_a_library_keep_its_integration_test() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        r#"pub fn greeting() { check_dir("src"); }
        fn check_dir(dir: &str) {
            for file in std::fs::read_dir(dir).unwrap() {
                let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
                assert!(!text.contains("FORBIDDEN"));
            }
        }"#,
    );
    write(
        &root,
        "crates/lib-a/tests/check.rs",
        "#[test] fn check() { lib_a::greeting(); }",
    );
    commit(&root, "base");
    change(&root, "crates/lib-a/src/lib.rs", "\n// FORBIDDEN\n");
    assert!(selected(&root).unwrap().contains_key("lib-a"));
}

#[test]
fn a_workspace_macro_can_override_a_familiar_derive_name() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nserde={path='..\
         /derive'}\n",
    );
    write(
        &root,
        "crates/derive/Cargo.toml",
        "[package]\nname='serde'\nversion='0.1.0'\nedition='2021'\n[lib]\nproc-macro=true\n",
    );
    write(
        &root,
        "crates/derive/src/lib.rs",
        r#"extern crate proc_macro;
        use proc_macro::TokenStream;
        #[proc_macro_derive(Serialize)]
        pub fn derive(input: TokenStream) -> TokenStream {
            format!("impl Value {{ pub const DOC: bool = {}; }}", input.to_string().contains("old")).parse().unwrap()
        }"#,
    );
    let code = "use serde::Serialize;\n/// old\n#[derive(Serialize)] pub struct Value;\npub fn \
                greeting() -> bool { Value::DOC }\n";
    write(&root, "crates/lib-a/src/lib.rs", code);
    write(
        &root,
        "crates/app/src/main.rs",
        "fn main() {} #[test] fn docs() { assert!(lib_a::greeting()); }\n",
    );
    commit(&root, "base");
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        &code.replace("old", "new"),
    );
    assert!(selected(&root).unwrap().contains_key("app"));
}

#[test]
fn cargo_documentation_lints_keep_removed_docs() {
    for (manifest, workspace_lints) in [
        ("[lints.rust]\nmissing_docs='deny'\n", ""),
        (
            "[lints]\nworkspace=true\n",
            "[workspace.lints.rust]\nmissing_docs={level='forbid'}\n",
        ),
    ] {
        let (_tmp, root) = temp_repo();
        workspace(
            &root,
            &format!("[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n{manifest}"),
        );
        change(&root, "Cargo.toml", workspace_lints);
        let code =
            "//! Crate docs.\n/// API docs\npub fn greeting() { helper(); } fn helper() {}\n";
        write(&root, "crates/lib-a/src/lib.rs", code);
        commit(&root, "base");
        write(
            &root,
            "crates/lib-a/src/lib.rs",
            &code.replace("/// API docs\n", ""),
        );
        assert!(selected(&root).unwrap().contains_key("lib-a"), "{manifest}");
    }
}

#[test]
fn cargo_home_and_parent_configs_can_deny_docs() {
    let (_tmp, parent) = temp_repo();
    let root = parent.join("workspace");
    let home = parent.join("cargo-home");
    std::fs::create_dir_all(&home).unwrap();
    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        home.to_str().unwrap().to_owned(),
    )]);
    workspace(
        &root,
        "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        "//! Crate.\nmod api; pub use api::greeting;\n",
    );
    let code = "pub fn greeting() { helper(); } fn helper() {}\n";
    write(
        &root,
        "crates/lib-a/src/api.rs",
        &format!("/// API docs\n{code}"),
    );
    commit(&root, "base");
    write(&root, "crates/lib-a/src/api.rs", code);
    assert_eq!(selected_with_probe(&root, &env), Some(BTreeMap::new()));
    for path in ["cargo-home/config.toml", ".cargo/config"] {
        write(&parent, path, "[build]\nrustflags=['-D', 'missing-docs']\n");
        assert!(
            selected_with_probe(&root, &env)
                .unwrap()
                .contains_key("lib-a"),
            "{path}"
        );
        std::fs::remove_file(parent.join(path)).unwrap();
    }
}

#[test]
fn cargo_rustflags_can_deny_missing_docs() {
    for (path, config) in [
        (
            ".cargo/config.toml",
            r#"[build]
rustflags = ["-D", "missing-docs"]"#,
        ),
        (
            ".cargo/config",
            r#"[target.'cfg(unix)']
rustflags = "--deny=missing_docs""#,
        ),
    ] {
        let (_tmp, root) = temp_repo();
        workspace(
            &root,
            "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n",
        );
        write(&root, path, config);
        write(
            &root,
            "crates/lib-a/src/lib.rs",
            "//! Crate.\nmod api; pub use api::greeting;\n",
        );
        let code = "pub fn greeting() { helper(); } fn helper() {}\n";
        write(
            &root,
            "crates/lib-a/src/api.rs",
            &format!("/// API docs\n{code}"),
        );
        commit(&root, "base");
        write(&root, "crates/lib-a/src/api.rs", code);
        assert!(selected(&root).unwrap().contains_key("lib-a"), "{config}");
    }
}

#[test]
fn cargo_and_source_lint_levels_apply_together() {
    for (manifest, source) in [
        ("missing_docs='warn'", "#![deny(warnings)]"),
        ("warnings='forbid'", "#![warn(missing_docs)]"),
    ] {
        let (_tmp, root) = temp_repo();
        workspace(
            &root,
            "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n",
        );
        change(
            &root,
            "crates/lib-a/Cargo.toml",
            &format!("[lints.rust]\n{manifest}\n"),
        );
        write(
            &root,
            "crates/lib-a/src/lib.rs",
            &format!("//! Crate.\n{source}\nmod api; pub use api::greeting;\n"),
        );
        let code = "pub fn greeting() { helper(); } fn helper() {}\n";
        write(
            &root,
            "crates/lib-a/src/api.rs",
            &format!("/// API docs\n{code}"),
        );
        commit(&root, "base");
        write(&root, "crates/lib-a/src/api.rs", code);
        assert!(
            selected(&root).unwrap().contains_key("lib-a"),
            "{manifest}: {source}"
        );
    }
}

#[test]
fn public_wrapper_forwards_caller_location_to_restricted_helper() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nhelper={path='.\
         ./helper'}\n",
    );
    write(
        &root,
        "crates/helper/Cargo.toml",
        "[package]\nname='helper'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        &root,
        "crates/helper/src/lib.rs",
        "mod inner; #[track_caller] pub fn here() -> u32 { inner::here() }\n",
    );
    write(
        &root,
        "crates/helper/src/inner.rs",
        "#[track_caller] pub(super) fn here() -> u32 { std::panic::Location::caller().line() }\n",
    );
    let source = "pub fn greeting() -> u32 { helper::here() }\n";
    write(&root, "crates/lib-a/src/lib.rs", source);
    commit(&root, "base");
    write(&root, "crates/lib-a/src/lib.rs", &format!("\n{source}"));
    assert!(selected(&root).unwrap().contains_key("app"));
}

#[test]
fn remapped_sibling_does_not_prove_a_derive_is_builtin() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        r#"#[path="other.rs"] mod names;
        #[path="names.rs"] mod other;
        mod item; pub fn greeting() {}"#,
    );
    write(&root, "crates/lib-a/src/names.rs", "pub enum Debug { A }\n");
    write(
        &root,
        "crates/lib-a/src/other.rs",
        "pub use custom::Debug;\n",
    );
    let code = "use super::names::Debug;\n/// old\n#[derive(Debug)] pub struct Value;\n";
    write(&root, "crates/lib-a/src/item.rs", code);
    commit(&root, "base");
    write(
        &root,
        "crates/lib-a/src/item.rs",
        &code.replace("old", "new"),
    );
    assert!(selected(&root).unwrap().contains_key("lib-a"));
}

#[test]
fn missing_docs_in_a_submodule_can_break_the_build() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        "//! Crate.\n#![deny(missing_docs)]\nmod api; pub use api::greeting;\n",
    );
    let code = "pub fn greeting() { helper(); } fn helper() {}\n";
    write(
        &root,
        "crates/lib-a/src/api.rs",
        &format!("/// API docs\n{code}"),
    );
    commit(&root, "base");
    write(&root, "crates/lib-a/src/api.rs", code);
    assert!(selected(&root).unwrap().contains_key("lib-a"));
}

#[test]
fn directory_names_and_test_membership_are_not_source_byte_reads() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(&root, "crates/lib-a/src/lib.rs", "pub fn greeting() {}\n");
    let target = "crates/lib-a/tests/store/main.rs";
    let test = "#[test] fn example() { assert_eq!(format!(\"{}\", 42), \"42\"); }\n";
    write(&root, target, &format!("//! A store test.\n{test}"));
    write(
        &root,
        "crates/app/src/main.rs",
        r#"fn main() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let _ = std::fs::read_to_string(root.join(std::env::var("SETTINGS").unwrap()));
    }"#,
    );
    commit(&root, "base");
    write(&root, target, test);
    assert_eq!(selected(&root), Some(BTreeMap::new()));
    write(&root, target, &test.replace("42", "43"));
    assert!(selected(&root).unwrap().contains_key("lib-a"));
}

#[test]
fn source_text_edits_reach_byte_readers_but_not_linkers() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n",
    );
    let lib = "crates/lib-a/src/lib.rs";
    let app = "crates/app/src/main.rs";
    write(&root, lib, "pub fn greeting() -> u32 { 1 }\n");
    commit(&root, "base");
    change(&root, lib, "// prose\n");
    assert_eq!(selected(&root), Some(BTreeMap::new()));
    change(
        &root,
        app,
        "#[test] fn value() { assert_eq!(lib_a::greeting(), 1); }\n",
    );
    let app_only = Some(BTreeMap::from([("app".to_owned(), CargoTests::Package)]));
    assert_eq!(selected(&root), app_only);
    change(
        &root,
        app,
        r#"const INPUT: &str = include_str!("../../lib-a/src/lib.rs");"#,
    );
    commit(&root, "read the source as data");
    change(&root, lib, "// more prose\n");
    assert_eq!(selected(&root), app_only);
    write(&root, lib, "pub fn greeting() -> u32 { 2 }\n");
    assert_eq!(
        selected(&root).unwrap().into_keys().collect::<Vec<_>>(),
        ["app", "lib-a"]
    );
}

#[test]
fn a_moved_division_keeps_the_consumer_that_observes_panics() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n",
    );
    let lib = "crates/lib-a/src/lib.rs";
    let source = "pub fn div(a: u32, b: u32) -> u32 { a / b }\n";
    write(&root, lib, source);
    write(
        &root,
        "crates/app/src/main.rs",
        r#"fn main() {}
        #[test] fn location() {
            let (send, recv) = std::sync::mpsc::channel();
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                send.send(info.location().unwrap().line()).unwrap();
            }));
            let result = std::panic::catch_unwind(|| lib_a::div(1, 0));
            std::panic::set_hook(previous);
            assert!(result.is_err());
            assert_eq!(recv.try_recv().unwrap(), 1);
        }"#,
    );
    commit(&root, "base");
    write(&root, lib, &format!("\n{source}"));
    assert!(selected(&root).unwrap().contains_key("app"));
}

#[test]
fn an_example_does_not_disable_narrowing() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        "pub fn greeting() -> &'static str {\n    \"hello\"\n}\n",
    );
    write(&root, "crates/lib-a/examples/demo.rs", "fn main() {}\n");
    commit(&root, "base");
    change(&root, "crates/lib-a/src/lib.rs", "const _: () = ();\n");
    assert_eq!(
        selected(&root),
        Some(BTreeMap::from([
            ("app".to_owned(), CargoTests::Package),
            ("lib-a".to_owned(), CargoTests::Package),
        ])),
        "an example Cargo compiles but does not test leaves narrowing in place"
    );
}

#[test]
fn a_test_body_edit_does_not_change_the_library_that_consumers_link() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    let file = "crates/lib-a/src/lib.rs";
    let original = "pub fn greeting() -> u32 { 1 }\n#[cfg(test)]\nmod tests { #[test] fn check() \
                    { assert_eq!(super::greeting(), 1); } }\n";
    write(&root, file, original);
    commit(&root, "base");
    let broken = original.replace(", 1);", ", 2);");
    write(&root, file, &broken);
    assert_eq!(
        selected(&root),
        Some(BTreeMap::from([("lib-a".to_owned(), CargoTests::Package)]))
    );
    write(&root, file, &broken.replace("{ 1 }", "{ 2 }"));
    assert_eq!(selected(&root).unwrap().len(), 2);
}

#[test]
fn editing_tests_in_a_submodule_still_runs_the_owning_crate() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    let file = "crates/lib-a/src/helpers.rs";
    let original = "pub fn greeting() {}\n#[cfg(test)] mod checks { fn old() {} }\n";
    write(&root, file, original);
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        "mod helpers; pub use helpers::greeting;\n",
    );
    commit(&root, "base");
    write(&root, file, &original.replace("old", "new"));
    assert_eq!(
        selected(&root),
        Some(BTreeMap::from([("lib-a".to_owned(), CargoTests::Package)]))
    );
    change(&root, "crates/lib-a/src/lib.rs", "pub fn production() {}\n");
    assert_eq!(selected(&root).unwrap().len(), 2);
}

#[test]
fn a_test_only_edit_is_still_a_change_to_embedded_source_bytes() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    let file = "crates/lib-a/src/lib.rs";
    let original = "pub fn greeting() {}\n#[cfg(test)] mod checks { fn old() {} }\n";
    write(&root, file, original);
    write(
        &root,
        "crates/app/src/main.rs",
        "fn main() { println!(\"{}\", include_str!(\"../../lib-a/src/lib.rs\")); }\n",
    );
    commit(&root, "base");
    write(&root, file, &original.replace("old", "new"));
    assert_eq!(selected(&root).unwrap().len(), 2);
}

#[test]
fn an_integration_test_can_read_the_library_source_it_links() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n",
    );
    let file = "crates/lib-a/src/lib.rs";
    let original = "pub fn greeting() {}\n#[cfg(test)] mod checks { fn old() {} }\n";
    write(&root, file, original);
    write(
        &root,
        "crates/lib-a/tests/source.rs",
        r#"#[test] fn source() { assert!(include_str!("../src/lib.rs").contains("old")); }"#,
    );
    commit(&root, "base");
    write(&root, file, &original.replace("old", "new"));
    assert_eq!(selected(&root).unwrap()["lib-a"], CargoTests::Package);
}

#[test]
fn test_only_source_readers_do_not_reach_their_consumers() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers=['crates/*']\nresolver='2'\n",
    );
    write(
        &root,
        "crates/other/Cargo.toml",
        "[package]\nname='other'\nversion='0.1.0'\nedition='2021'\n",
    );
    let file = "crates/other/src/lib.rs";
    let original = "#[cfg(test)] mod checks { fn old() {} }\n";
    write(&root, file, original);
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        r#"pub fn greeting() {}
        #[cfg(test)] mod tests {
            const SOURCE: &str = include_str!("../../other/src/lib.rs");
        }"#,
    );
    commit(&root, "base");
    write(&root, file, &original.replace("old", "new"));
    assert_eq!(
        selected(&root).unwrap().into_keys().collect::<Vec<_>>(),
        ["lib-a", "other"]
    );
}

#[test]
fn comment_only_test_module_edits_keep_test_only_byte_readers_in_test_builds() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname='lib-a'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers=['crates/*']\nresolver='2'\n",
    );
    write(
        &root,
        "crates/other/Cargo.toml",
        "[package]\nname='other'\nversion='0.1.0'\nedition='2021'\n",
    );
    let file = "crates/other/src/lib.rs";
    let original = "#[cfg(test)] mod checks { fn old() {} }\n";
    write(&root, file, original);
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        r#"pub fn greeting() {}
        #[cfg(test)] mod tests {
            const SOURCE: &str = include_str!("../../other/src/lib.rs");
        }"#,
    );
    commit(&root, "base");
    write(
        &root,
        file,
        "#[cfg(test)] mod checks { fn old() { /* prose */ } }\n",
    );
    assert_eq!(
        selected(&root).unwrap().into_keys().collect::<Vec<_>>(),
        ["lib-a", "other"],
        "a byte reader in a test build must not seed production consumers"
    );
}

#[test]
fn a_library_without_a_test_harness_still_narrows_its_doctests() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\ntest = \
         false\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        "pub fn greeting() -> &'static str {\n    \"hello\"\n}\n",
    );
    commit(&root, "base");
    change(&root, "crates/lib-a/src/lib.rs", "const _: () = ();\n");
    assert_eq!(
        selected(&root),
        Some(BTreeMap::from([
            ("app".to_owned(), CargoTests::Package),
            ("lib-a".to_owned(), CargoTests::Package),
        ])),
        "a library whose doctests run keeps narrowing"
    );
}

#[test]
fn a_non_doctestable_library_is_not_a_test_root() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\ntest = \
         false\ncrate-type = [\"cdylib\"]\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        "pub fn greeting() -> &'static str {\n    \"hello\"\n}\n",
    );
    commit(&root, "base");
    change(&root, "crates/lib-a/src/lib.rs", "const _: () = ();\n");
    assert_eq!(
        selected(&root),
        Some(BTreeMap::from([("app".to_owned(), CargoTests::Package)])),
        "a cdylib with no test harness and no doctests is not a test root"
    );
}

#[test]
fn a_proc_macro_library_keeps_its_doctests() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\ntest = \
         false\nproc-macro = true\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        "pub fn greeting() -> &'static str {\n    \"hello\"\n}\n",
    );
    commit(&root, "base");
    change(&root, "crates/lib-a/src/lib.rs", "const _: () = ();\n");
    assert_eq!(
        selected(&root),
        Some(BTreeMap::from([
            ("app".to_owned(), CargoTests::Package),
            ("lib-a".to_owned(), CargoTests::Package),
        ])),
        "a proc-macro library's doctests still run"
    );
}

#[test]
fn a_shared_target_outside_its_package_fails_open() {
    let (_tmp, root) = temp_repo();
    write(&root, "turbo.json", "{\"tasks\":{\"test\":{}}}\n");
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\nresolver = \"2\"\n",
    );
    write(
        &root,
        "crates/a/Cargo.toml",
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \
         \"../b/src/lib.rs\"\n",
    );
    write(&root, "crates/a/fixture.txt", "a fixture\n");
    write(
        &root,
        "crates/b/Cargo.toml",
        "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &root,
        "crates/b/src/lib.rs",
        "pub fn f() {}\n#[test]\nfn reads() {\n    let _ = \
         std::fs::read_to_string(\"../a/fixture.txt\");\n}\n",
    );
    git(&root, &["init", "-q"]);
    commit(&root, "base");
    change(&root, "crates/a/fixture.txt", "changed\n");
    assert_eq!(
        selected(&root),
        None,
        "a package whose test root lies outside its directory must run the whole workspace test"
    );
}

#[test]
fn a_sibling_lib_root_runs_the_whole_workspace_test() {
    for absolute in [false, true] {
        for test_harness in [true, false] {
            let (_tmp, root) = temp_repo();
            let lib_path = sibling_path(&root, "shared/src/lib.rs", absolute);
            let harness = if test_harness { "" } else { "test = false\n" };
            workspace(
                &root,
                &format!(
                    "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\nedition = \
                     \"2021\"\n\n[lib]\npath = \"{lib_path}\"\n{harness}"
                ),
            );
            write(
                &root,
                "crates/shared/src/lib.rs",
                "pub mod helper;\n\npub fn greeting() -> &'static str {\n    \
                 helper::greeting()\n}\n",
            );
            write(
                &root,
                "crates/shared/src/helper.rs",
                "pub fn greeting() -> &'static str {\n    \"hello\"\n}\n",
            );
            write(&root, "crates/lib-a/build.rs", "fn main() {}\n");
            commit(&root, "base");
            for (rel, text) in [
                (".config/nextest.toml", "# changed\n"),
                ("crates/shared/src/helper.rs", "const _: () = ();\n"),
            ] {
                change(&root, rel, text);
                assert_eq!(
                    selected(&root),
                    None,
                    "sibling lib root (absolute={absolute}, test_harness={test_harness}), changed \
                     {rel}"
                );
                git(&root, &["checkout", "--", rel]);
            }
        }
    }
}

#[test]
fn a_sibling_test_root_runs_the_whole_workspace_test() {
    for absolute in [false, true] {
        let (_tmp, root) = temp_repo();
        let test_path = sibling_path(&root, "shared/tests/it.rs", absolute);
        workspace(
            &root,
            &format!(
                "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\nedition = \
                 \"2021\"\n\n[lib]\ntest = false\ndoctest = false\n\n[[test]]\nname = \
                 \"it\"\npath = \"{test_path}\"\n"
            ),
        );
        write(
            &root,
            "crates/lib-a/src/lib.rs",
            "pub fn greeting() -> &'static str {\n    \"hello\"\n}\n",
        );
        write(
            &root,
            "crates/shared/tests/it.rs",
            "mod common;\n\n#[test]\nfn it() {\n    assert_eq!(common::expected(), 1);\n}\n",
        );
        write(
            &root,
            "crates/shared/tests/common/mod.rs",
            "pub fn expected() -> u32 {\n    1\n}\n",
        );
        commit(&root, "base");
        for (rel, text) in [
            (".config/nextest.toml", "# changed\n"),
            ("crates/shared/tests/common/mod.rs", "const _: () = ();\n"),
            ("crates/lib-a/src/lib.rs", "const _: () = ();\n"),
        ] {
            change(&root, rel, text);
            assert_eq!(
                selected(&root),
                None,
                "sibling test root (absolute={absolute}), changed {rel}"
            );
            git(&root, &["checkout", "--", rel]);
        }
    }
}

#[test]
fn function_filters_follow_modules_and_cross_crate_aliases() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        "mod words; pub use words::greeting as hello;\n",
    );
    let words = "crates/lib-a/src/words.rs";
    write(&root, words, "pub fn greeting() -> u32 { 1 }\n");
    write(
        &root,
        "crates/app/src/main.rs",
        "fn main() { lib_a::hello(); }\n",
    );
    write(
        &root,
        "crates/app/tests/check.rs",
        r#"
        use lib_a::hello as message;
        #[test] fn changed() { message(); }
        #[test] fn unrelated() { 4; }
    "#,
    );
    commit(&root, "base");
    write(&root, words, "pub fn greeting() -> u32 { 2 }\n");
    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        _tmp.path().to_str().unwrap().to_owned(),
    )]);
    let plan = selection(&root, &env).unwrap();
    assert_eq!(plan.skip_exact, ["unrelated".to_owned()].into(), "{plan:?}");
    write(&root, words, "pub fn greeting() -> u64 { 2 }\n");
    assert!(selection(&root, &env).unwrap().skip_exact.is_empty());
}

#[test]
fn out_of_line_cfg_test_inherent_methods_do_not_skip_downstream_consumers() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    let library = r#"pub trait Make {
    fn make(&self) -> Db;
}
pub struct Db;
pub struct Other;
impl Make for Db {
    fn make(&self) -> Db { Db }
}
impl Db {
    pub fn check(&self) -> u32 { 1 }
}
#[cfg(test)] mod tests;
"#;
    write(&root, "crates/lib-a/src/lib.rs", library);
    write(
        &root,
        "crates/lib-a/src/tests.rs",
        r#"use super::{Db, Other};
impl Db {
    pub fn make(_db: &Db) -> Other { Other }
}
impl Other {
    pub fn check(&self) -> u32 { 0 }
}
"#,
    );
    let path = "crates/app/tests/usage.rs";
    write(
        &root,
        path,
        r#"use lib_a::{Db, Make};
#[test] fn direct() { Db.check(); }
#[test] fn affected() { Db::make(&Db).check(); }
#[test] fn unrelated() { 4; }
"#,
    );
    commit(&root, "base");
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        &library.replace("{ 1 }", "{ 2 }"),
    );
    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        _tmp.path().to_str().unwrap().to_owned(),
    )]);
    let plan = selection(&root, &env).expect("expected exact selection");
    assert!(
        !plan.skip_exact.contains("affected"),
        "downstream test must not follow a cfg(test) inherent method: {plan:?}"
    );
    assert!(
        !plan.skip_exact.contains("direct"),
        "direct test reaches the edited method: {plan:?}"
    );
    assert!(plan.skip_exact.contains("unrelated"), "{plan:?}");
}

#[test]
fn isolated_test_body_edits_do_not_skip_module_imported_source_readers() {
    for (import, validator) in [
        (
            "use std::fs::read;",
            r#"let source = read("tests/prices.rs").unwrap();
    assert!(String::from_utf8(source).unwrap().contains("BASE"));"#,
        ),
        (
            "use std::fs::read as read_source;",
            r#"let source = read_source("tests/prices.rs").unwrap();
    assert!(String::from_utf8(source).unwrap().contains("BASE"));"#,
        ),
        (
            "use std::fs::OpenOptions; use std::io::Read;",
            r#"let mut source = Vec::new();
    OpenOptions::new()
        .read(true)
        .open("tests/prices.rs")
        .unwrap()
        .read_to_end(&mut source)
        .unwrap();
    assert!(String::from_utf8(source).unwrap().contains("BASE"));"#,
        ),
        (
            "use std::{fs::File, io::Read};",
            r#"let mut source = Vec::new();
    File::open("tests/prices.rs")
        .unwrap()
        .read_to_end(&mut source)
        .unwrap();
    assert!(String::from_utf8(source).unwrap().contains("BASE"));"#,
        ),
        (
            "type Source = std::fs::File; use std::io::Read;",
            r#"let mut source = Vec::new();
    Source::open("tests/prices.rs")
        .unwrap()
        .read_to_end(&mut source)
        .unwrap();
    assert!(String::from_utf8(source).unwrap().contains("BASE"));"#,
        ),
        (
            "use std::fs::File as FileAlias; type Source = FileAlias; use std::io::Read;",
            r#"let mut source = Vec::new();
    Source::open("tests/prices.rs")
        .unwrap()
        .read_to_end(&mut source)
        .unwrap();
    assert!(String::from_utf8(source).unwrap().contains("BASE"));"#,
        ),
        (
            "use std::fs::read_dir; const DIR: &str = \"tests\";",
            r#"let entries = read_dir(DIR).unwrap();
    assert!(entries.count() > 0);"#,
        ),
        (
            "use std::fs as f; use f::OpenOptions as Options; use std::io::Read;",
            r#"let mut source = Vec::new();
    Options::new()
        .read(true)
        .open("tests/prices.rs")
        .unwrap()
        .read_to_end(&mut source)
        .unwrap();
    assert!(String::from_utf8(source).unwrap().contains("BASE"));"#,
        ),
    ] {
        let (tmp, root) = temp_repo();
        workspace(
            &root,
            "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
        );
        write(&root, "crates/lib-a/src/lib.rs", "pub fn greeting() {}\n");
        write(
            &root,
            "crates/app/src/lib.rs",
            "//! Documentation.\n#[derive(Debug)] pub struct Item;\n",
        );
        let path = "crates/app/tests/prices.rs";
        let source = format!(
            r#"{import}
const BASE: &str = "abc";
#[test] fn changed() {{ assert_eq!(BASE.len(), 3); }}
#[test] fn validates_source() {{
    {validator}
}}
#[test] fn unrelated() {{ 4; }}
#[test] fn also_affected() {{ changed(); }}
"#
        );
        write(&root, path, &source);
        commit(&root, "integration suite");
        write(&root, path, &source.replace("len(), 3", "len(), 4"));
        let env = ProbeEnv::from_managed_overrides([(
            "CARGO_HOME".to_owned(),
            tmp.path().to_str().unwrap().to_owned(),
        )]);
        let plan = selection(&root, &env).unwrap();
        assert_eq!(
            plan.packages,
            BTreeMap::from([(
                "app".into(),
                CargoTests::Integration(["prices".to_owned()].into())
            )]),
            "{import}"
        );
        assert_eq!(
            plan.skip_exact,
            ["unrelated".to_owned()].into(),
            "{import}: {plan:?}"
        );
        assert!(plan.harness_names.is_some(), "{import}");
    }
}

#[test]
fn isolated_test_body_edits_preserve_imported_source_validators() {
    let (tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        r#"pub fn greeting() {}
pub fn check_source() {
    let _ = std::fs::read_to_string(std::env::var("SOURCE_FILE").unwrap());
}
"#,
    );
    write(
        &root,
        "crates/app/src/lib.rs",
        "//! Documentation.\n#[derive(Debug)] pub struct Item;\n",
    );
    let path = "crates/app/tests/prices.rs";
    let source = r#"use lib_a::check_source;
const BASE: &str = "abc";
#[test] fn changed() { assert_eq!(1, 1); }
#[test] fn validates() { check_source(); }
#[test] fn unrelated() { 4; }
"#;
    write(&root, path, source);
    commit(&root, "imported source validator");
    write(&root, path, &source.replace("1, 1", "1, 2"));
    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        tmp.path().to_str().unwrap().to_owned(),
    )]);
    let plan = selection(&root, &env).unwrap();
    assert_eq!(
        plan.packages,
        BTreeMap::from([(
            "app".into(),
            CargoTests::Integration(["prices".to_owned()].into())
        )]),
        "{plan:?}"
    );
    assert_eq!(
        plan.skip_exact,
        ["unrelated".to_owned()].into(),
        "imported validator must stay selected: {plan:?}"
    );
    assert!(plan.harness_names.is_some());
}

#[test]
fn integration_test_edits_do_not_require_parsing_uninvoked_library_harnesses() {
    let (tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(&root, "crates/lib-a/src/lib.rs", "pub fn greeting() {}\n");
    write(
        &root,
        "crates/app/src/lib.rs",
        "//! Documentation.\n#[derive(Debug)] pub struct Item;\n",
    );
    let path = "crates/app/tests/prices.rs";
    let source = r#"const BASE: &str = "abc";
#[test] fn changed() { assert_eq!(BASE.len(), 3); }
#[test] fn unrelated() { 4; }
#[test] fn also_affected() { changed(); }
"#;
    write(&root, path, source);
    commit(&root, "integration suite");
    write(&root, path, &source.replace("len(), 3", "len(), 4"));
    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        tmp.path().to_str().unwrap().to_owned(),
    )]);
    let plan = selection(&root, &env).unwrap();
    assert_eq!(
        plan.packages,
        BTreeMap::from([(
            "app".into(),
            CargoTests::Integration(["prices".to_owned()].into())
        )])
    );
    assert_eq!(plan.skip_exact, ["unrelated".to_owned()].into(), "{plan:?}");
    assert!(plan.harness_names.is_some());
}

#[test]
fn integration_test_body_edits_still_select_source_readers() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(&root, "crates/lib-a/src/lib.rs", "pub fn greeting() {}\n");
    let path = "crates/lib-a/tests/prices.rs";
    let source = "#[test] fn price() { assert_eq!(1, 1); }\n";
    write(&root, path, source);
    write(
        &root,
        "crates/app/tests/reader.rs",
        r#"#[test] fn reads() { assert!(include_str!("../../lib-a/tests/prices.rs").contains("1, 1")); }"#,
    );
    commit(&root, "test source reader");
    write(&root, path, &source.replace("1, 1", "2, 2"));
    let selected = selected(&root).unwrap();
    assert!(selected.contains_key("lib-a"), "{selected:?}");
    assert!(selected.contains_key("app"), "{selected:?}");
}

#[test]
fn module_imported_read_aliases_disable_fixture_exemptions() {
    let (tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(&root, "crates/lib-a/src/lib.rs", "pub fn greeting() {}\n");
    write(&root, "crates/lib-a/fixture.txt", "data\n");
    let path = "crates/lib-a/tests/reads.rs";
    let source = r#"use std::fs::read as read_file;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn aliased_source_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let _ = read_file(&source).unwrap();
}
#[test] fn unrelated() {}
"#;
    write(&root, path, source);
    commit(&root, "fixture alias suite");
    write(&root, path, &source.replace("1, 1", "2, 1"));
    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        tmp.path().to_str().unwrap().to_owned(),
    )]);
    let plan = selection(&root, &env).expect("expected exact selection");
    assert!(
        !plan.skip_exact.contains("aliased_source_reader"),
        "{plan:?}"
    );
    assert!(plan.skip_exact.contains("fixture_reader"), "{plan:?}");
    assert!(plan.skip_exact.contains("unrelated"), "{plan:?}");
}

#[test]
fn child_module_read_alias_disables_fixture_exemptions() {
    let (tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(&root, "crates/lib-a/src/lib.rs", "pub fn greeting() {}\n");
    write(&root, "crates/lib-a/fixture.txt", "data\n");
    write(
        &root,
        "crates/lib-a/tests/child.rs",
        "pub use std::fs::read_to_string as load;\n",
    );
    let path = "crates/lib-a/tests/reads.rs";
    let source = r#"mod child;
use child::load;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn child_source_validator() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let _ = load(&source).unwrap();
}
#[test] fn unrelated() {}
"#;
    write(&root, path, source);
    commit(&root, "child fixture alias suite");
    write(&root, path, &source.replace("1, 1", "2, 1"));
    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        tmp.path().to_str().unwrap().to_owned(),
    )]);
    let plan = selection(&root, &env).expect("expected exact selection");
    assert!(
        !plan.skip_exact.contains("child_source_validator"),
        "{plan:?}"
    );
    assert!(plan.skip_exact.contains("fixture_reader"), "{plan:?}");
    assert!(plan.skip_exact.contains("unrelated"), "{plan:?}");
}

#[test]
fn child_module_allowlisted_join_reexport_disables_fixture_exemptions() {
    let (tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        "pub fn check_source() {\n    let _ = \
         std::fs::read_to_string(std::env::var(\"SOURCE_FILE\").unwrap());\n}\n",
    );
    write(&root, "crates/lib-a/fixture.txt", "data\n");
    write(
        &root,
        "crates/lib-a/tests/child.rs",
        "pub use lib_a::check_source as join;\n",
    );
    let path = "crates/lib-a/tests/reads.rs";
    let source = r#"mod child;
use child::join;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn child_source_validator() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let _ = join();
}
#[test] fn unrelated() {}
"#;
    write(&root, path, source);
    commit(&root, "child allowlisted reexport suite");
    write(&root, path, &source.replace("1, 1", "2, 1"));
    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        tmp.path().to_str().unwrap().to_owned(),
    )]);
    let plan = selection(&root, &env).expect("expected exact selection");
    assert!(
        !plan.skip_exact.contains("child_source_validator"),
        "{plan:?}"
    );
    assert!(plan.skip_exact.contains("fixture_reader"), "{plan:?}");
    assert!(plan.skip_exact.contains("unrelated"), "{plan:?}");
}

#[test]
fn child_module_constructor_reexport_disables_fixture_exemptions() {
    let (tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        "pub fn check_source() {\n    let _ = \
         std::fs::read_to_string(std::env::var(\"SOURCE_FILE\").unwrap());\n}\n",
    );
    write(&root, "crates/lib-a/fixture.txt", "data\n");
    write(
        &root,
        "crates/lib-a/tests/child.rs",
        "pub mod path { pub mod Path { pub use lib_a::check_source as from; } }\n",
    );
    let path = "crates/lib-a/tests/reads.rs";
    let source = r#"mod child;
use child::path;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn child_source_validator() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let _ = path::Path::from(&source);
}
#[test] fn unrelated() {}
"#;
    write(&root, path, source);
    commit(&root, "constructor reexport suite");
    write(&root, path, &source.replace("1, 1", "2, 1"));
    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        tmp.path().to_str().unwrap().to_owned(),
    )]);
    let plan = selection(&root, &env).expect("expected exact selection");
    assert!(
        !plan.skip_exact.contains("child_source_validator"),
        "{plan:?}"
    );
    assert!(plan.skip_exact.contains("fixture_reader"), "{plan:?}");
    assert!(plan.skip_exact.contains("unrelated"), "{plan:?}");
}

#[test]
fn integration_test_body_edits_preserve_constant_directory_readers() {
    let (_tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(&root, "crates/lib-a/src/lib.rs", "pub fn greeting() {}\n");
    let path = "crates/lib-a/tests/prices.rs";
    let source = "#[test] fn price() { assert_eq!(1, 1); }\n";
    write(&root, path, source);
    write(
        &root,
        "crates/app/tests/reader.rs",
        r#"const DIR: &str = "../lib-a/tests";
#[test] fn reads() {
    for file in std::fs::read_dir(DIR).unwrap() {
        let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
        assert!(!text.is_empty());
    }
}
"#,
    );
    commit(&root, "test directory reader");
    write(&root, path, &source.replace("1, 1", "2, 2"));
    let selected = selected(&root).unwrap();
    assert!(selected.contains_key("lib-a"), "{selected:?}");
    assert!(
        selected.contains_key("app"),
        "directory reader with a constant path must not be skipped: {selected:?}"
    );
}

fn affected_cargo_functions(root: &Path) -> BTreeMap<String, Option<Vec<String>>> {
    let abs = AbsoluteSystemPathBuf::try_from(root).unwrap();
    let scm = SCM::new(&abs);
    let packages = Packages::default();
    let turbo_json = abs.join_component("turbo.json");
    let cache = abs.join_components(&[".turbo", "cache"]);
    let repo = Repo {
        root: &abs,
        cwd: &abs,
        packages: &packages,
        scm: &scm,
        root_turbo_json: &turbo_json,
        cache_dir: &cache,
    };
    let result = affected(
        &repo,
        &AffectedRequest {
            changes: Changes::Scm {
                base: Some("HEAD".to_owned()),
                head: None,
            },
            tests: vec![Framework::CargoTest],
            strict: false,
            packages: None,
        },
    )
    .unwrap();
    assert!(!result.run_all, "expected narrowed selection: {result:?}");
    result
        .items
        .into_iter()
        .map(|item| (item.path, item.functions))
        .collect()
}

#[test]
fn disjoint_opaque_target_does_not_force_workspace_wide_fallback() {
    let (tmp, root) = temp_repo();
    write(&root, "turbo.json", "{\"tasks\":{\"test\":{}}}\n");
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/clean\", \"crates/opaque\"]\nresolver = \"2\"\n",
    );
    write(
        &root,
        "crates/clean/Cargo.toml",
        "[package]\nname = \"clean\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &root,
        "crates/clean/src/lib.rs",
        r#"pub fn helper() -> u32 { 1 }
#[test] fn caller() { helper(); }
#[test] fn unrelated() { 4; }
"#,
    );
    write(
        &root,
        "crates/opaque/Cargo.toml",
        "[package]\nname = \"opaque\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&root, "crates/opaque/build.rs", "fn main() {}\n");
    write(
        &root,
        "crates/opaque/src/lib.rs",
        r#"pub fn value() -> u32 { 1 }
#[test] fn opaque_caller() { value(); }
#[test] fn unrelated() { value(); }
"#,
    );
    git(&root, &["init", "-q"]);
    commit(&root, "base");

    write(
        &root,
        "crates/clean/src/lib.rs",
        r#"pub fn helper() -> u32 { 2 }
#[test] fn caller() { helper(); }
#[test] fn unrelated() { 4; }
"#,
    );
    write(
        &root,
        "crates/opaque/src/lib.rs",
        r#"pub fn value() -> u32 { 2 }
#[test] fn opaque_caller() { value(); }
#[test] fn unrelated() { value(); }
"#,
    );

    let per_target = affected_cargo_functions(&root);
    assert_eq!(
        per_target.get("crates/clean/src/lib.rs"),
        Some(&Some(vec!["caller".to_owned()])),
        "disjoint opaque crate must not force workspace-wide fallback: {per_target:?}"
    );
    assert_eq!(
        per_target.get("crates/opaque/src/lib.rs"),
        Some(&None),
        "opaque target must preserve fallback: {per_target:?}"
    );

    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        tmp.path().to_str().unwrap().to_owned(),
    )]);
    let cargo_plan = selection(&root, &env).expect("expected workspace cargo selection");
    assert!(cargo_plan.packages.contains_key("clean"), "{cargo_plan:?}");
    assert!(cargo_plan.packages.contains_key("opaque"), "{cargo_plan:?}");
    assert!(
        cargo_plan.skip_exact.is_empty(),
        "shared Cargo invocation must not emit --skip while opaque target shares it: \
         {cargo_plan:?}"
    );
    assert!(
        cargo_plan.harness_names.is_none(),
        "shared Cargo invocation must not claim complete harness names with an opaque target: \
         {cargo_plan:?}"
    );
}

#[test]
fn shared_opaque_dependency_preserves_fallback_for_clean_dependent() {
    for (label, with_build_rs, dep_before, dep_after) in [
        (
            "build.rs",
            true,
            "pub fn helper() -> u32 { 1 }\n",
            "pub fn helper() -> u32 { 2 }\n",
        ),
        (
            "opaque-ast",
            false,
            "pub fn r#gen() -> u32 { 1 }\n",
            "pub fn r#gen() -> u32 { 2 }\n",
        ),
    ] {
        let (tmp, root) = temp_repo();
        write(&root, "turbo.json", "{\"tasks\":{\"test\":{}}}\n");
        write(
            &root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/clean\", \"crates/opaque-dep\"]\nresolver = \"2\"\n",
        );
        write(
            &root,
            "crates/opaque-dep/Cargo.toml",
            "[package]\nname = \"opaque-dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        if with_build_rs {
            write(&root, "crates/opaque-dep/build.rs", "fn main() {}\n");
        }
        write(&root, "crates/opaque-dep/src/lib.rs", dep_before);
        write(
            &root,
            "crates/clean/Cargo.toml",
            "[package]\nname = \"clean\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[dependencies]\nopaque-dep = { path = \"../opaque-dep\" }\n",
        );
        let call = if with_build_rs {
            "opaque_dep::helper()"
        } else {
            "opaque_dep::r#gen()"
        };
        write(
            &root,
            "crates/clean/src/lib.rs",
            &format!("#[test] fn caller() {{ {call}; }}\n#[test] fn unrelated() {{ 4; }}\n"),
        );
        git(&root, &["init", "-q"]);
        commit(&root, "base");

        write(&root, "crates/opaque-dep/src/lib.rs", dep_after);

        let per_target = affected_cargo_functions(&root);
        assert_eq!(
            per_target.get("crates/clean/src/lib.rs"),
            Some(&None),
            "{label}: reachable opacity in shared dependency must preserve fallback: \
             {per_target:?}"
        );

        let env = ProbeEnv::from_managed_overrides([(
            "CARGO_HOME".to_owned(),
            tmp.path().to_str().unwrap().to_owned(),
        )]);
        let cargo_plan = selection(&root, &env).expect("expected workspace cargo selection");
        assert!(
            cargo_plan.packages.contains_key("clean"),
            "{label}: {cargo_plan:?}"
        );
        assert!(
            cargo_plan.skip_exact.is_empty(),
            "{label}: reachable opacity must not emit skips: {cargo_plan:?}"
        );
        assert!(
            cargo_plan.harness_names.is_none(),
            "{label}: reachable opacity must not emit harness names: {cargo_plan:?}"
        );
    }
}

#[test]
fn incomplete_dependency_graph_preserves_fallback_without_poisoning_disjoint_target() {
    let (_tmp, root) = temp_repo();
    write(&root, "turbo.json", "{\"tasks\":{\"test\":{}}}\n");
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/broken\", \"crates/clean\"]\nresolver = \"2\"\n",
    );
    write(
        &root,
        "crates/clean/Cargo.toml",
        "[package]\nname = \"clean\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &root,
        "crates/clean/src/lib.rs",
        r#"pub fn helper() -> u32 { 1 }
#[test] fn caller() { helper(); }
#[test] fn unrelated() { 4; }
"#,
    );
    write(
        &root,
        "crates/broken/Cargo.toml",
        "[package]\nname = \"broken\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\nmissing-dep = { path = \"../does-not-exist\" }\n",
    );
    write(
        &root,
        "crates/broken/src/lib.rs",
        r#"pub fn broken_fn() -> u32 { 1 }
#[test] fn broken_caller() { broken_fn(); }
#[test] fn broken_unrelated() { 4; }
"#,
    );
    git(&root, &["init", "-q"]);
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "base"]);

    write(
        &root,
        "crates/clean/src/lib.rs",
        r#"pub fn helper() -> u32 { 2 }
#[test] fn caller() { helper(); }
#[test] fn unrelated() { 4; }
"#,
    );
    write(
        &root,
        "crates/broken/src/lib.rs",
        r#"pub fn broken_fn() -> u32 { 2 }
#[test] fn broken_caller() { broken_fn(); }
#[test] fn broken_unrelated() { 4; }
"#,
    );

    let per_target = affected_cargo_functions(&root);
    assert_eq!(
        per_target.get("crates/broken/src/lib.rs"),
        Some(&None),
        "target with unresolved dependency edge must preserve fallback: {per_target:?}"
    );
    assert_eq!(
        per_target.get("crates/clean/src/lib.rs"),
        Some(&Some(vec!["caller".to_owned()])),
        "disjoint clean target must still refine when another target has an incomplete graph: \
         {per_target:?}"
    );
}

#[test]
fn disjoint_clean_targets_refine_and_guard_shared_invocation_name_collisions() {
    let (tmp, root) = temp_repo();
    write(&root, "turbo.json", "{\"tasks\":{\"test\":{}}}\n");
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/clean-a\", \"crates/clean-b\"]\nresolver = \"2\"\n",
    );
    write(
        &root,
        "crates/clean-a/Cargo.toml",
        "[package]\nname = \"clean-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &root,
        "crates/clean-a/src/lib.rs",
        r#"pub fn a() -> u32 { 1 }
#[test] fn hit_a() { a(); }
#[test] fn shared_name() { a(); }
#[test] fn only_a_unrelated() { 4; }
"#,
    );
    write(
        &root,
        "crates/clean-b/Cargo.toml",
        "[package]\nname = \"clean-b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &root,
        "crates/clean-b/src/lib.rs",
        r#"pub fn b() -> u32 { 1 }
#[test] fn hit_b() { b(); }
#[test] fn shared_name() { 4; }
#[test] fn only_b_unrelated() { 4; }
"#,
    );
    git(&root, &["init", "-q"]);
    commit(&root, "base");

    write(
        &root,
        "crates/clean-a/src/lib.rs",
        r#"pub fn a() -> u32 { 2 }
#[test] fn hit_a() { a(); }
#[test] fn shared_name() { a(); }
#[test] fn only_a_unrelated() { 4; }
"#,
    );
    write(
        &root,
        "crates/clean-b/src/lib.rs",
        r#"pub fn b() -> u32 { 2 }
#[test] fn hit_b() { b(); }
#[test] fn shared_name() { 4; }
#[test] fn only_b_unrelated() { 4; }
"#,
    );

    let per_target = affected_cargo_functions(&root);
    assert_eq!(
        per_target.get("crates/clean-a/src/lib.rs"),
        Some(&Some(vec!["hit_a".to_owned(), "shared_name".to_owned()])),
        "{per_target:?}"
    );
    assert_eq!(
        per_target.get("crates/clean-b/src/lib.rs"),
        Some(&Some(vec!["hit_b".to_owned()])),
        "{per_target:?}"
    );

    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        tmp.path().to_str().unwrap().to_owned(),
    )]);
    let cargo_plan = selection(&root, &env).expect("expected workspace cargo selection");
    assert_eq!(
        cargo_plan.skip_exact,
        ["only_a_unrelated".to_owned(), "only_b_unrelated".to_owned(),].into(),
        "shared_name is live in clean-a so it must not be skipped across the shared invocation: \
         {cargo_plan:?}"
    );
    assert_eq!(
        cargo_plan.harness_names,
        Some(
            [
                "hit_a".to_owned(),
                "hit_b".to_owned(),
                "only_a_unrelated".to_owned(),
                "only_b_unrelated".to_owned(),
                "shared_name".to_owned(),
            ]
            .into()
        ),
        "{cargo_plan:?}"
    );
}
