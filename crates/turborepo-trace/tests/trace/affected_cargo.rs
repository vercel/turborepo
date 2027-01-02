#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
    process::Command,
};

use turbopath::AbsoluteSystemPathBuf;
use turborepo_repository::toolchain::ProbeEnv;
use turborepo_scm::SCM;
use turborepo_trace::{CargoSelection, CargoTests, Packages, Repo, affected_cargo_packages};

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

#[test]
fn selection_report_records_roots_reasons_exclusions_and_graph_freshness() {
    let (tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        "pub fn greeting() -> &'static str { \"hi\" }\n#[test] fn unit() { assert_eq!(greeting(), \
         \"hi\"); }\n",
    );
    write(
        &root,
        "crates/app/src/lib.rs",
        "#[test] fn app_unit() { assert_eq!(lib_a::greeting(), \"hi\"); }\n",
    );
    commit(&root, "report fixture");
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        "pub fn greeting() -> &'static str { \"hello\" }\n#[test] fn unit() { \
         assert_eq!(greeting(), \"hello\"); }\n",
    );

    let report_path = tmp.path().join("selection-report.json");
    let env = ProbeEnv::from_managed_overrides([
        (
            "CARGO_HOME".to_owned(),
            tmp.path().to_str().unwrap().to_owned(),
        ),
        (
            "TURBO_TRACE_CARGO_SELECTION_REPORT".to_owned(),
            report_path.to_str().unwrap().to_owned(),
        ),
    ]);
    let abs = AbsoluteSystemPathBuf::try_from(root.as_path()).unwrap();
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
    let ws_members = members(&root, &env);
    let excluded = vec!["excluded-crate".to_owned()];

    let first = affected_cargo_packages(
        &repo,
        &ws_members,
        &excluded,
        Some("HEAD".to_owned()),
        None,
        &env,
    )
    .unwrap()
    .expect("expected narrowed selection");
    let first_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&report_path).unwrap()).unwrap();
    assert_eq!(first_json["schema"], "turbotrace-cargo-selection-report");
    assert_eq!(first_json["outcome"], "selected");
    assert!(first_json["fallback"].is_null());
    assert_eq!(
        first_json["configured_exclusions"],
        serde_json::json!(["excluded-crate"])
    );
    assert_eq!(first_json["graph_freshness"]["mode"], "cold_build");
    let roots = first_json["selected_roots"].as_array().unwrap();
    assert!(
        roots
            .iter()
            .any(|item| item["path"] == "crates/lib-a/src/lib.rs"
                && item["reason"]["__typename"].is_string()),
        "{first_json}"
    );
    assert!(first_json["selected_packages"]["lib-a"].is_object());

    let second = affected_cargo_packages(
        &repo,
        &ws_members,
        &excluded,
        Some("HEAD".to_owned()),
        None,
        &env,
    )
    .unwrap()
    .expect("expected repeat selection");
    assert_eq!(first.packages, second.packages);
    let second_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&report_path).unwrap()).unwrap();
    assert_eq!(second_json["graph_freshness"]["mode"], "reused");
}

#[test]
fn selection_report_records_fallback_cause_on_no_changes() {
    let (tmp, root) = temp_repo();
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(&root, "crates/lib-a/src/lib.rs", "pub fn ok() {}\n");
    commit(&root, "clean fixture");

    let report_path = tmp.path().join("fallback-report.json");
    let env = ProbeEnv::from_managed_overrides([
        (
            "CARGO_HOME".to_owned(),
            tmp.path().to_str().unwrap().to_owned(),
        ),
        (
            "TURBO_TRACE_CARGO_SELECTION_REPORT".to_owned(),
            report_path.to_str().unwrap().to_owned(),
        ),
    ]);
    let plan = selection(&root, &env);
    assert!(plan.is_none());
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&report_path).unwrap()).unwrap();
    assert_eq!(json["outcome"], "fallback");
    assert_eq!(json["fallback"]["kind"], "no_changes");
}

#[test]
fn selection_report_jsonl_appends_distinct_workspace_reports() {
    let (tmp_a, root_a) = temp_repo();
    let (_tmp_b, root_b) = temp_repo();
    workspace(
        &root_a,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(
        &root_a,
        "crates/lib-a/src/lib.rs",
        "pub fn greeting() -> &'static str { \"hi\" }\n#[test] fn unit() { assert_eq!(greeting(), \
         \"hi\"); }\n",
    );
    commit(&root_a, "ws a");
    write(
        &root_a,
        "crates/lib-a/src/lib.rs",
        "pub fn greeting() -> &'static str { \"hello\" }\n#[test] fn unit() { \
         assert_eq!(greeting(), \"hello\"); }\n",
    );

    write(&root_b, "turbo.json", "{\"tasks\":{\"test\":{}}}\n");
    write(
        &root_b,
        "Cargo.toml",
        "[workspace]\nmembers = ['crates/lib-b']\nresolver = '2'\n",
    );
    write(
        &root_b,
        "crates/lib-b/Cargo.toml",
        "[package]\nname = 'lib-b'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    write(
        &root_b,
        "crates/lib-b/src/lib.rs",
        "pub fn b() -> i32 { 2 }\n#[test] fn t_b() { assert_eq!(b(), 2); }\n",
    );
    git(&root_b, &["init", "-q"]);
    commit(&root_b, "ws b");

    let report_path = tmp_a.path().join("selection-report.jsonl");
    let env = ProbeEnv::from_managed_overrides([
        (
            "CARGO_HOME".to_owned(),
            tmp_a.path().to_str().unwrap().to_owned(),
        ),
        (
            "TURBO_TRACE_CARGO_SELECTION_REPORT".to_owned(),
            report_path.to_str().unwrap().to_owned(),
        ),
    ]);
    let ws_a = members(&root_a, &env);
    let ws_b = members(&root_b, &env);

    assert!(selection(&root_a, &env).is_some());
    assert!(selection(&root_b, &env).is_none());

    let text = std::fs::read_to_string(&report_path).unwrap();
    let lines: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert_eq!(
        lines[0]["workspace_members"],
        serde_json::json!(["app", "lib-a"])
    );
    let mut expected_ids_a: Vec<&String> = ws_a.keys().collect();
    expected_ids_a.sort();
    assert_eq!(
        lines[0]["workspace_member_ids"],
        serde_json::json!(expected_ids_a)
    );
    assert_eq!(lines[0]["outcome"], "selected");
    assert!(lines[0]["selected_packages"]["lib-a"].is_object());

    assert_eq!(lines[1]["workspace_members"], serde_json::json!(["lib-b"]));
    let mut expected_ids_b: Vec<&String> = ws_b.keys().collect();
    expected_ids_b.sort();
    assert_eq!(
        lines[1]["workspace_member_ids"],
        serde_json::json!(expected_ids_b)
    );
    assert_eq!(lines[1]["outcome"], "fallback");
    assert_eq!(lines[1]["fallback"]["kind"], "no_changes");
}

fn run_cargo_test(root: &Path, cargo_home: &Path, args: &[&str]) -> (bool, String, String) {
    std::fs::create_dir_all(cargo_home).unwrap();
    let out = Command::new("cargo")
        .current_dir(root)
        .env("CARGO_HOME", cargo_home)
        .args(args)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn canary_common(root: &Path) {
    write(
        root,
        "common/Cargo.toml",
        "[package]\nname = 'common'\nversion = '0.1.0'\nedition = '2021'\n\n[features]\nextra = \
         []\n",
    );
    write(
        root,
        "common/src/lib.rs",
        "pub fn scale() -> i32 {\n    if cfg!(feature = \"extra\") { 2 } else { 1 }\n}\n",
    );
}

fn canary_provider(root: &Path, extra_feature: bool) {
    let dep = if extra_feature {
        "common = { path = '../../common', features = ['extra'] }\n"
    } else {
        "common = { path = '../../common' }\n"
    };
    write(
        root,
        "crates/provider/Cargo.toml",
        &format!(
            "[package]\nname = 'provider'\nversion = '0.1.0'\nedition = \
             '2021'\n\n[dev-dependencies]\n{dep}"
        ),
    );
    write(
        root,
        "crates/provider/src/lib.rs",
        "#[test] fn provider_ok() { assert!(common::scale() >= 1); }\n",
    );
}

#[test]
fn feature_canary_direct_dev_dependency_keeps_full_build_and_detects_failure() {
    let (tmp, root) = temp_repo();
    write(&root, "turbo.json", "{\"tasks\":{\"test\":{}}}\n");
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = ['crates/client', 'crates/provider']\nexclude = \
         ['common']\nresolver = '2'\n",
    );
    canary_common(&root);
    canary_provider(&root, true);
    write(
        &root,
        "crates/client/Cargo.toml",
        "[package]\nname = 'client'\nversion = '0.1.0'\nedition = \
         '2021'\n\n[dependencies]\ncommon = { path = '../../common' }\n",
    );
    write(
        &root,
        "crates/client/src/lib.rs",
        "pub fn double(x: i32) -> i32 { x * common::scale() }\n#[test] fn double_scales() { \
         assert_eq!(double(3), 3 * common::scale()); }\n",
    );
    git(&root, &["init", "-q"]);
    commit(&root, "canary");

    // Deliberately bad edit: returns `x` instead of scaling by `common::scale()`.
    write(
        &root,
        "crates/client/src/lib.rs",
        "pub fn double(x: i32) -> i32 { x }\n#[test] fn double_scales() { assert_eq!(double(3), 3 \
         * common::scale()); }\n",
    );

    let cargo_home = tmp.path().join("cargo-home");
    let (ok, stdout, stderr) = run_cargo_test(
        &root,
        &cargo_home,
        &["test", "--workspace", "--locked", "--offline"],
    );
    assert!(
        !ok && stdout.contains("test double_scales ... FAILED"),
        "full workspace graph must detect the bug when common/extra is \
         unified\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let (ok, stdout, stderr) = run_cargo_test(
        &root,
        &cargo_home,
        &[
            "test",
            "--workspace",
            "--locked",
            "--offline",
            "--exclude",
            "provider",
        ],
    );
    assert!(
        ok && stdout.contains("test double_scales ... ok"),
        "naive --exclude provider drops common/extra and silently hides the \
         bug\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        cargo_home.to_str().unwrap().to_owned(),
    )]);
    let narrowed = selection(&root, &env);
    assert!(
        narrowed.is_none(),
        "parity mismatch must keep the full build instead of emitting unsafe exclusions: \
         {narrowed:?}"
    );
    let crates: std::collections::BTreeSet<String> = ["client", "provider"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let extra = narrowed
        .as_ref()
        .map(|s| s.cargo_args(&crates))
        .unwrap_or_default();
    let mut cmd = vec!["test", "--workspace", "--locked", "--offline"];
    cmd.extend(extra.iter().map(String::as_str));
    let (ok, stdout, stderr) = run_cargo_test(&root, &cargo_home, &cmd);
    assert!(
        !ok && stdout.contains("test double_scales ... FAILED"),
        "fixed selector path must still detect the bug\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn feature_canary_transitive_dependency_keeps_full_build_and_detects_failure() {
    let (tmp, root) = temp_repo();
    write(&root, "turbo.json", "{\"tasks\":{\"test\":{}}}\n");
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = ['crates/client', 'crates/mid', 'crates/provider']\nexclude = \
         ['common']\nresolver = '2'\n",
    );
    canary_common(&root);
    canary_provider(&root, true);
    write(
        &root,
        "crates/mid/Cargo.toml",
        "[package]\nname = 'mid'\nversion = '0.1.0'\nedition = '2021'\n\n[dependencies]\ncommon = \
         { path = '../../common' }\n",
    );
    write(
        &root,
        "crates/mid/src/lib.rs",
        "pub fn scale() -> i32 { common::scale() }\n",
    );
    write(
        &root,
        "crates/client/Cargo.toml",
        "[package]\nname = 'client'\nversion = '0.1.0'\nedition = '2021'\n\n[dependencies]\nmid = \
         { path = '../mid' }\n",
    );
    write(
        &root,
        "crates/client/src/lib.rs",
        "pub fn double(x: i32) -> i32 { x * mid::scale() }\n#[test] fn double_scales() { \
         assert_eq!(double(3), 3 * mid::scale()); }\n",
    );
    git(&root, &["init", "-q"]);
    commit(&root, "transitive canary");

    write(
        &root,
        "crates/client/src/lib.rs",
        "pub fn double(x: i32) -> i32 { x }\n#[test] fn double_scales() { assert_eq!(double(3), 3 \
         * mid::scale()); }\n",
    );

    let cargo_home = tmp.path().join("cargo-home");
    let (ok, stdout, stderr) = run_cargo_test(
        &root,
        &cargo_home,
        &["test", "--workspace", "--locked", "--offline"],
    );
    assert!(
        !ok && stdout.contains("test double_scales ... FAILED"),
        "full workspace graph must detect the transitive feature \
         bug\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let (ok, stdout, stderr) = run_cargo_test(
        &root,
        &cargo_home,
        &[
            "test",
            "--workspace",
            "--locked",
            "--offline",
            "--exclude",
            "mid",
            "--exclude",
            "provider",
        ],
    );
    assert!(
        ok && stdout.contains("test double_scales ... ok"),
        "naive exclusion drops transitive common/extra and hides the \
         bug\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        cargo_home.to_str().unwrap().to_owned(),
    )]);
    assert!(
        selection(&root, &env).is_none(),
        "transitive dependency feature loss must reject narrowing"
    );
}

#[test]
fn feature_canary_renamed_dependency_edge_keeps_full_build_and_detects_failure() {
    let (tmp, root) = temp_repo();
    write(&root, "turbo.json", "{\"tasks\":{\"test\":{}}}\n");
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = ['crates/client', 'crates/provider']\nexclude = \
         ['common']\nresolver = '2'\n",
    );
    canary_common(&root);
    canary_provider(&root, true);
    write(
        &root,
        "crates/client/Cargo.toml",
        "[package]\nname = 'client'\nversion = '0.1.0'\nedition = \
         '2021'\n\n[dependencies]\ncommon_alias = { package = 'common', path = '../../common' }\n",
    );
    write(
        &root,
        "crates/client/src/lib.rs",
        "pub fn double(x: i32) -> i32 { x * common_alias::scale() }\n#[test] fn double_scales() { \
         assert_eq!(double(3), 3 * common_alias::scale()); }\n",
    );
    git(&root, &["init", "-q"]);
    commit(&root, "renamed edge canary");

    write(
        &root,
        "crates/client/src/lib.rs",
        "pub fn double(x: i32) -> i32 { x }\n#[test] fn double_scales() { assert_eq!(double(3), 3 \
         * common_alias::scale()); }\n",
    );

    let cargo_home = tmp.path().join("cargo-home");
    let (ok, stdout, stderr) = run_cargo_test(
        &root,
        &cargo_home,
        &["test", "--workspace", "--locked", "--offline"],
    );
    assert!(
        !ok && stdout.contains("test double_scales ... FAILED"),
        "full workspace graph must detect the bug across a renamed \
         edge\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let (ok, stdout, stderr) = run_cargo_test(
        &root,
        &cargo_home,
        &[
            "test",
            "--workspace",
            "--locked",
            "--offline",
            "--exclude",
            "provider",
        ],
    );
    assert!(
        ok && stdout.contains("test double_scales ... ok"),
        "naive --exclude provider hides the bug across a renamed \
         edge\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        cargo_home.to_str().unwrap().to_owned(),
    )]);
    assert!(
        selection(&root, &env).is_none(),
        "renamed dependency edge feature loss must reject narrowing"
    );
}

#[test]
fn feature_equivalent_control_still_narrows_with_exclude() {
    let (tmp, root) = temp_repo();
    write(&root, "turbo.json", "{\"tasks\":{\"test\":{}}}\n");
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = ['crates/client', 'crates/provider']\nexclude = \
         ['common']\nresolver = '2'\n",
    );
    canary_common(&root);
    canary_provider(&root, false);
    write(
        &root,
        "crates/client/Cargo.toml",
        "[package]\nname = 'client'\nversion = '0.1.0'\nedition = \
         '2021'\n\n[dependencies]\ncommon = { path = '../../common' }\n",
    );
    write(
        &root,
        "crates/client/src/lib.rs",
        "pub fn double(x: i32) -> i32 { x * common::scale() }\n#[test] fn double_scales() { \
         assert_eq!(double(3), 3 * common::scale()); }\n",
    );
    git(&root, &["init", "-q"]);
    commit(&root, "feature-equivalent control");

    write(
        &root,
        "crates/client/src/lib.rs",
        "pub fn double(x: i32) -> i32 { x * common::scale() }\n#[test] fn double_scales() { \
         assert_eq!(double(4), 4 * common::scale()); }\n",
    );

    let cargo_home = tmp.path().join("cargo-home");
    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        cargo_home.to_str().unwrap().to_owned(),
    )]);
    let narrowed = selection(&root, &env).expect("feature-equivalent control must still narrow");
    assert_eq!(
        narrowed.packages,
        BTreeMap::from([("client".to_owned(), CargoTests::Package)])
    );
    let crates: std::collections::BTreeSet<String> = ["client", "provider"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(narrowed.cargo_args(&crates), ["--exclude", "provider"]);
}

#[cfg(unix)]
#[test]
fn unavailable_proposed_unit_graph_proof_keeps_full_build() {
    use std::os::unix::fs::PermissionsExt;

    let (tmp, root) = temp_repo();
    write(&root, "turbo.json", "{\"tasks\":{\"test\":{}}}\n");
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = ['crates/client', 'crates/provider']\nexclude = \
         ['common']\nresolver = '2'\n",
    );
    canary_common(&root);
    canary_provider(&root, false);
    write(
        &root,
        "crates/client/Cargo.toml",
        "[package]\nname = 'client'\nversion = '0.1.0'\nedition = \
         '2021'\n\n[dependencies]\ncommon = { path = '../../common' }\n",
    );
    write(
        &root,
        "crates/client/src/lib.rs",
        "pub fn double(x: i32) -> i32 { x * common::scale() }\n#[test] fn double_scales() { \
         assert_eq!(double(3), 3 * common::scale()); }\n",
    );
    git(&root, &["init", "-q"]);
    commit(&root, "unavailable proof control");

    write(
        &root,
        "crates/client/src/lib.rs",
        "pub fn double(x: i32) -> i32 { x * common::scale() }\n#[test] fn double_scales() { \
         assert_eq!(double(4), 4 * common::scale()); }\n",
    );

    let real_cargo =
        String::from_utf8(Command::new("which").arg("cargo").output().unwrap().stdout).unwrap();
    let real_cargo = real_cargo.trim();
    let bin_dir = tmp.path().join("fake-bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let shim = bin_dir.join("cargo");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\nhas_ug=0\nhas_ex=0\nfor a in \"$@\"; do\ncase \"$a\" in\n--unit-graph) \
             has_ug=1 ;;\n--exclude) has_ex=1 ;;\nesac\ndone\nif [ \"$has_ug\" = 1 ] && [ \
             \"$has_ex\" = 1 ]; then\necho 'simulated unavailable proposed unit-graph' >&2\nexit \
             1\nfi\nexec '{real_cargo}' \"$@\"\n"
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&shim).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&shim, perms).unwrap();

    let cargo_home = tmp.path().join("cargo-home");
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        ProbeEnv::default()
            .var_os("PATH")
            .and_then(|v| v.into_string().ok())
            .unwrap_or_default()
    );
    let env = ProbeEnv::from_managed_overrides([
        (
            "CARGO_HOME".to_owned(),
            cargo_home.to_str().unwrap().to_owned(),
        ),
        ("PATH".to_owned(), path_env),
    ]);
    assert!(
        selection(&root, &env).is_none(),
        "unavailable proposed unit-graph proof must keep the full build"
    );
}

#[track_caller]
fn selected_test_ids(plan: &CargoSelection) -> BTreeSet<String> {
    plan.harness_names
        .as_ref()
        .unwrap_or_else(|| panic!("expected exact harness test IDs: {plan:?}"))
        .difference(&plan.skip_exact)
        .cloned()
        .collect()
}

fn ids(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|&name| name.to_owned()).collect()
}

fn isolated_cargo_env() -> (tempfile::TempDir, ProbeEnv) {
    let home = tempfile::tempdir().unwrap();
    let env = ProbeEnv::from_managed_overrides([(
        "CARGO_HOME".to_owned(),
        home.path().to_str().unwrap().to_owned(),
    )]);
    (home, env)
}

#[test]
fn package_boundaries_narrow_packages_and_test_ids() {
    let (_tmp, root) = temp_repo();
    write(&root, ".gitignore", ".turbo/\n");
    write(&root, "turbo.json", "{\"tasks\":{\"test\":{}}}\n");
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = [\n  \"crates/lib-a\",\n  \"crates/lib-b\",\n  \
         \"crates/dev-only\",\n  \"crates/downstream\",\n  \"crates/unrelated\",\n]\nresolver = \
         \"2\"\n",
    );
    write(
        &root,
        "crates/lib-a/Cargo.toml",
        "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let lib_a = r#"pub fn alpha() -> u32 { 1 }
pub fn beta() -> u32 { 2 }
#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn unit_alpha() { alpha(); }
    #[test] fn unit_beta() { beta(); }
}
"#;
    write(&root, "crates/lib-a/src/lib.rs", lib_a);

    write(
        &root,
        "crates/lib-b/Cargo.toml",
        "[package]\nname = \"lib-b\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\nlib-a = { path = \"../lib-a\" }\n",
    );
    write(
        &root,
        "crates/lib-b/src/lib.rs",
        "use lib_a::alpha;\npub fn wrap_alpha() -> u32 { alpha() }\n",
    );
    write(
        &root,
        "crates/lib-b/tests/boundary.rs",
        r#"use lib_b::wrap_alpha;
#[test] fn calls_alpha() { wrap_alpha(); }
#[test] fn unrelated_b() { 4; }
"#,
    );

    write(
        &root,
        "crates/dev-only/Cargo.toml",
        "[package]\nname = \"dev-only\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dev-dependencies]\nlib-a = { path = \"../lib-a\" }\n",
    );
    write(
        &root,
        "crates/dev-only/src/lib.rs",
        r#"pub fn runtime_api() -> u32 { 9 }
#[cfg(test)]
mod tests {
    use super::*;
    use lib_a::alpha;
    #[test] fn dev_uses_alpha() { alpha(); }
    #[test] fn dev_unrelated() { runtime_api(); }
}
"#,
    );

    write(
        &root,
        "crates/downstream/Cargo.toml",
        "[package]\nname = \"downstream\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\ndev-only = { path = \"../dev-only\" }\n",
    );
    write(
        &root,
        "crates/downstream/src/lib.rs",
        "#[test] fn uses_dev_only() { assert_eq!(dev_only::runtime_api(), 9); }\n",
    );

    write(
        &root,
        "crates/unrelated/Cargo.toml",
        "[package]\nname = \"unrelated\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let unrelated = "pub fn value() -> u32 { 7 }\n#[test] fn stays_out() { value(); }\n#[test] fn \
                     unrelated_other() { 4; }\n";
    write(&root, "crates/unrelated/src/lib.rs", unrelated);

    git(&root, &["init", "-q"]);
    commit(&root, "base");

    let (_home, env) = isolated_cargo_env();

    // Editing a public function crosses normal and dev-dep boundaries, stops at
    // dev-only's own downstream consumer, and excludes unrelated packages.
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        &lib_a.replace("alpha() -> u32 { 1 }", "alpha() -> u32 { 10 }"),
    );
    let plan = selection(&root, &env).expect("expected exact selection for alpha");
    assert_eq!(
        plan.packages.keys().cloned().collect::<Vec<_>>(),
        ["dev-only", "lib-a", "lib-b"],
        "{plan:?}"
    );
    assert_eq!(
        selected_test_ids(&plan),
        ids(&["calls_alpha", "tests::dev_uses_alpha", "tests::unit_alpha"]),
        "{plan:?}"
    );
    assert_eq!(
        plan.skip_exact,
        ids(&["tests::dev_unrelated", "tests::unit_beta", "unrelated_b"]),
        "{plan:?}"
    );

    // Editing only a #[cfg(test)] test body stays inside lib-a's package boundary.
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        &lib_a.replace("unit_alpha() { alpha(); }", "unit_alpha() { alpha(); 1; }"),
    );
    let plan = selection(&root, &env).expect("expected exact selection for unit_alpha");
    assert_eq!(
        plan.packages,
        BTreeMap::from([("lib-a".to_owned(), CargoTests::Package)]),
        "{plan:?}"
    );
    assert_eq!(
        selected_test_ids(&plan),
        ids(&["tests::unit_alpha"]),
        "{plan:?}"
    );
    assert_eq!(plan.skip_exact, ids(&["tests::unit_beta"]), "{plan:?}");

    // Editing an unrelated crate stays inside unrelated.
    write(&root, "crates/lib-a/src/lib.rs", lib_a);
    write(
        &root,
        "crates/unrelated/src/lib.rs",
        &unrelated.replace("{ 7 }", "{ 8 }"),
    );
    let plan = selection(&root, &env).expect("expected exact selection for unrelated");
    assert_eq!(
        plan.packages,
        BTreeMap::from([("unrelated".to_owned(), CargoTests::Package)]),
        "{plan:?}"
    );
    assert_eq!(selected_test_ids(&plan), ids(&["stays_out"]), "{plan:?}");
    assert_eq!(plan.skip_exact, ids(&["unrelated_other"]), "{plan:?}");
}

#[test]
fn inherited_trait_methods_select_expected_test_ids() {
    let (_tmp, root) = temp_repo();
    write(&root, ".gitignore", ".turbo/\n");
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    let lib_source = r#"pub trait Base {
    fn value(&self) -> u32;
}
pub trait Store: Base {
    fn save(&self) -> u32 { 11 }
    fn check(&self) -> u32 { self.save() }
    fn load(&self) -> u32 { self.value() }
}
pub struct A;
pub struct B;
impl Base for A { fn value(&self) -> u32 { 21 } }
impl Base for B { fn value(&self) -> u32 { 22 } }
impl Store for A {}
impl Store for B { fn save(&self) -> u32 { 12 } }
pub fn persist<T: Store>(db: T) -> u32 { db.check() }

#[test] fn inherited() { assert_eq!(A.save(), 11); }
#[test] fn overridden() { assert_eq!(B.save(), 12); }
#[test] fn through_a() { assert_eq!(persist(A), 11); }
#[test] fn through_b() { assert_eq!(persist(B), 12); }
#[test] fn parent_a() { assert_eq!(A.load(), 21); }
#[test] fn parent_b() { assert_eq!(B.load(), 22); }
#[test] fn explicit() { assert_eq!(Store::save(&A), 11); }
#[test] fn qualified() { assert_eq!(<B as Store>::save(&B), 12); }
#[test] fn unrelated() { 4; }
"#;
    write(&root, "crates/lib-a/src/lib.rs", lib_source);
    write(
        &root,
        "crates/app/tests/dispatch.rs",
        r#"use lib_a::{A, B, Store, persist};
#[test] fn app_inherited() { assert_eq!(A.save(), 11); }
#[test] fn app_overridden() { assert_eq!(B.save(), 12); }
#[test] fn app_through_a() { assert_eq!(persist(A), 11); }
#[test] fn app_parent_a() { assert_eq!(A.load(), 21); }
#[test] fn app_unrelated() { 4; }
"#,
    );
    commit(&root, "base");

    let (_home, env) = isolated_cargo_env();

    let cases: &[(u32, &[&str])] = &[
        (
            11,
            &[
                "app_inherited",
                "app_through_a",
                "explicit",
                "inherited",
                "through_a",
            ],
        ),
        (
            12,
            &["app_overridden", "overridden", "qualified", "through_b"],
        ),
        (21, &["app_parent_a", "parent_a"]),
        (22, &["parent_b"]),
    ];

    let all_ids = ids(&[
        "app_inherited",
        "app_overridden",
        "app_parent_a",
        "app_through_a",
        "app_unrelated",
        "explicit",
        "inherited",
        "overridden",
        "parent_a",
        "parent_b",
        "qualified",
        "through_a",
        "through_b",
        "unrelated",
    ]);

    for &(value, expected) in cases {
        write(
            &root,
            "crates/lib-a/src/lib.rs",
            &lib_source.replace(&format!("{{ {value} }}"), "{ 0 }"),
        );
        let plan = selection(&root, &env)
            .unwrap_or_else(|| panic!("expected exact selection for edit {value}"));
        assert_eq!(
            plan.packages.keys().cloned().collect::<Vec<_>>(),
            ["app", "lib-a"],
            "edit {value}: {plan:?}"
        );
        let expected_set = ids(expected);
        let expected_skip: BTreeSet<String> = all_ids.difference(&expected_set).cloned().collect();
        assert!(
            plan.harness_names.is_some(),
            "edit {value} missing harness_names: {plan:?}"
        );
        assert_eq!(
            selected_test_ids(&plan),
            expected_set,
            "edit {value}: {plan:?}"
        );
        assert_eq!(plan.skip_exact, expected_skip, "edit {value}: {plan:?}");
    }

    // Supertrait receiver-mutability collision retains every receiver shape and
    // skips unrelated.
    let (_tmp_col, root_col) = temp_repo();
    write(&root_col, ".gitignore", ".turbo/\n");
    workspace(
        &root_col,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n",
    );
    let collision_source = r#"pub trait Parent { fn collide(&self) -> u32; }
pub trait Child: Parent { fn collide(&mut self) -> u32; }
pub struct C;
impl Parent for C { fn collide(&self) -> u32 { 31 } }
impl Child for C { fn collide(&mut self) -> u32 { 32 } }
pub fn via_ref<T: Child>(x: &T) -> u32 { x.collide() }
pub fn via_mut<T: Child>(x: &mut T) -> u32 { x.collide() }
pub fn via_dyn(x: &dyn Child) -> u32 { x.collide() }

#[test] fn collision_direct() { assert_eq!(Parent::collide(&C), 31); }
#[test] fn collision_ref() { assert_eq!(via_ref(&C), 31); }
#[test] fn collision_dyn() { assert_eq!(via_dyn(&C), 31); }
#[test] fn collision_mut() { let mut c = C; assert_eq!(via_mut(&mut c), 32); }
#[test] fn collision_unrelated() { 4; }
"#;
    write(&root_col, "crates/lib-a/src/lib.rs", collision_source);
    write(
        &root_col,
        "crates/app/tests/dispatch.rs",
        r#"use lib_a::{C, via_ref};
#[test] fn app_collision_ref() { assert_eq!(via_ref(&C), 31); }
#[test] fn app_collision_unrelated() { 4; }
"#,
    );
    commit(&root_col, "base");
    let (_home_col, env_col) = isolated_cargo_env();
    write(
        &root_col,
        "crates/lib-a/src/lib.rs",
        &collision_source.replace("{ 31 }", "{ 0 }"),
    );
    let plan =
        selection(&root_col, &env_col).expect("expected exact selection for supertrait collision");
    assert_eq!(
        selected_test_ids(&plan),
        ids(&[
            "app_collision_ref",
            "collision_direct",
            "collision_dyn",
            "collision_mut",
            "collision_ref",
        ]),
        "{plan:?}"
    );
    assert_eq!(
        plan.skip_exact,
        ids(&["app_collision_unrelated", "collision_unrelated"]),
        "{plan:?}"
    );
}

#[test]
fn cfg_gated_modules_and_tests_select_expected_packages() {
    let (_tmp, root) = temp_repo();
    write(&root, ".gitignore", ".turbo/\n");
    workspace(
        &root,
        "[package]\nname = 'lib-a'\nversion = '0.1.0'\nedition = '2021'\n\n[features]\nextra = \
         []\n",
    );
    write(
        &root,
        "crates/lib-a/src/lib.rs",
        r#"#[cfg(not(target_os = "none"))]
mod active_mod;
#[cfg(target_os = "none")]
mod inactive_mod;
#[cfg(feature = "extra")]
pub mod feat_mod;

pub fn active_api() -> u32 { active_mod::value() }
pub fn other_api() -> u32 { 2 }
"#,
    );
    write(
        &root,
        "crates/lib-a/src/active_mod.rs",
        "pub fn value() -> u32 { 1 }\n",
    );
    write(
        &root,
        "crates/lib-a/src/inactive_mod.rs",
        "pub fn value() -> u32 { 99 }\n",
    );
    write(
        &root,
        "crates/lib-a/src/feat_mod.rs",
        "pub fn flag() -> u32 { 5 }\n",
    );
    write(
        &root,
        "crates/app/tests/cfg_ids.rs",
        r#"#[test] fn calls_active() { assert_eq!(lib_a::active_api(), 1); }
#[test] fn calls_other() { assert_eq!(lib_a::other_api(), 2); }
#[test] fn unrelated() { 4; }
"#,
    );
    commit(&root, "base");

    let (_home, env) = isolated_cargo_env();

    // Inactive target module is dropped by cfg evaluation and selects nothing.
    write(
        &root,
        "crates/lib-a/src/inactive_mod.rs",
        "pub fn value() -> u32 { 100 }\n",
    );
    assert_eq!(selected_with_probe(&root, &env), Some(BTreeMap::new()));
    write(
        &root,
        "crates/lib-a/src/inactive_mod.rs",
        "pub fn value() -> u32 { 99 }\n",
    );

    // Active target module selects lib-a and its consumer, while non-test #[cfg]
    // attributes conservatively keep whole-package test execution.
    write(
        &root,
        "crates/lib-a/src/active_mod.rs",
        "pub fn value() -> u32 { 2 }\n",
    );
    let plan = selection(&root, &env).expect("expected selection for active_mod");
    assert_eq!(
        plan.packages.keys().cloned().collect::<Vec<_>>(),
        ["app", "lib-a"],
        "{plan:?}"
    );
    assert!(plan.skip_exact.is_empty(), "{plan:?}");
    write(
        &root,
        "crates/lib-a/src/active_mod.rs",
        "pub fn value() -> u32 { 1 }\n",
    );

    // Feature-gated module stays conditional and still selects lib-a and its
    // consumer.
    write(
        &root,
        "crates/lib-a/src/feat_mod.rs",
        "pub fn flag() -> u32 { 6 }\n",
    );
    let selected_pkgs = selected_with_probe(&root, &env).expect("expected selection for feat_mod");
    assert_eq!(
        selected_pkgs.keys().cloned().collect::<Vec<_>>(),
        ["app", "lib-a"],
        "{selected_pkgs:?}"
    );
}
