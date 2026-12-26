//! Affected selection through the shared `turborepo-scope` resolution-file
//! reader.
//!
//! One repository carries a JavaScript workspace and a Cargo workspace, so a
//! single range can change both lockfiles. Every changed resolution file must
//! reach its owning ecosystem, and a range that changes nothing must select
//! nothing.

use std::path::Path;

use turbopath::AbsoluteSystemPathBuf;
use turborepo_repository::repo_files::RepoFiles;
use turborepo_scm::SCM;
use turborepo_scope::{GitChangeDetector, GitRange, ScopeChangeDetector};

use crate::Workspace;

/// Placeholder package checksum shared by the Cargo.lock entries and their
/// vendored `.cargo-checksum.json` files, so Cargo compares them equal.
const VENDORED_CHECKSUM: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn write_file(dir: &Path, relative: &str, contents: &str) {
    let path = dir.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn commit(dir: &Path, message: &str) {
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", message, "--quiet"]);
}

/// An npm workspace whose packages resolve different registry packages.
fn npm_lockfile(picocolors: &str) -> String {
    format!(
        r#"{{
    "name": "root",
    "lockfileVersion": 3,
    "requires": true,
    "packages": {{
        "": {{
            "name": "root",
            "workspaces": ["packages/*"]
        }},
        "packages/shared": {{
            "name": "shared",
            "version": "0.0.0",
            "dependencies": {{ "picocolors": "^1.0.0" }}
        }},
        "packages/web": {{
            "name": "web",
            "version": "0.0.0",
            "dependencies": {{ "shared": "*", "is-number": "^7.0.0" }}
        }},
        "packages/leaf": {{
            "name": "leaf",
            "version": "0.0.0",
            "dependencies": {{ "is-number": "^7.0.0" }}
        }},
        "node_modules/shared": {{
            "resolved": "packages/shared",
            "link": true
        }},
        "node_modules/picocolors": {{
            "version": "{picocolors}",
            "resolved": "https://registry.npmjs.org/picocolors/-/picocolors-{picocolors}.tgz",
            "integrity": "sha512-picocolors"
        }},
        "node_modules/is-number": {{
            "version": "7.0.0",
            "resolved": "https://registry.npmjs.org/is-number/-/is-number-7.0.0.tgz",
            "integrity": "sha512-is-number"
        }}
    }}
}}
"#
    )
}

/// A Cargo lockfile where `lib` resolves `reg-a` and `consumer` resolves
/// `reg-b` plus `lib`, so only `consumer`'s closure moves when `reg-b` changes.
fn cargo_lockfile(reg_b: &str) -> String {
    format!(
        r#"version = 4

[[package]]
name = "consumer"
version = "0.1.0"
dependencies = ["lib", "reg-b"]

[[package]]
name = "lib"
version = "0.1.0"
dependencies = ["reg-a"]

[[package]]
name = "reg-a"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "{VENDORED_CHECKSUM}"

[[package]]
name = "reg-b"
version = "{reg_b}"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "{VENDORED_CHECKSUM}"
"#
    )
}

/// A vendored registry crate so `cargo metadata --locked` resolves offline.
fn write_vendored_crate(dir: &Path, name: &str, version: &str) {
    write_file(
        dir,
        &format!("vendor/{name}/Cargo.toml"),
        &format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n"),
    );
    write_file(dir, &format!("vendor/{name}/src/lib.rs"), "");
    write_file(
        dir,
        &format!("vendor/{name}/.cargo-checksum.json"),
        &format!("{{\"files\":{{}},\"package\":\"{VENDORED_CHECKSUM}\"}}"),
    );
}

fn mixed_repository(dir: &Path, reg_b: &str) {
    write_file(
        dir,
        "package.json",
        r#"{"name":"root","private":true,"packageManager":"npm@10.5.0","workspaces":["packages/*"]}"#,
    );
    write_file(
        dir,
        "packages/shared/package.json",
        r#"{"name":"shared","version":"0.0.0","dependencies":{"picocolors":"^1.0.0"}}"#,
    );
    write_file(
        dir,
        "packages/web/package.json",
        r#"{"name":"web","version":"0.0.0","dependencies":{"shared":"*","is-number":"^7.0.0"}}"#,
    );
    write_file(
        dir,
        "packages/leaf/package.json",
        r#"{"name":"leaf","version":"0.0.0","dependencies":{"is-number":"^7.0.0"}}"#,
    );
    write_file(dir, "package-lock.json", &npm_lockfile("1.0.0"));
    write_file(
        dir,
        "turbo.json",
        r#"{"futureFlags":{"experimentalCargoWorkspaces":true},"tasks":{}}"#,
    );
    write_file(
        dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname = \
         \"acme\"\n",
    );
    write_file(
        dir,
        "crates/lib/Cargo.toml",
        "[package]\nname = \"lib\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\nreg-a = \"1\"\n",
    );
    write_file(dir, "crates/lib/src/lib.rs", "");
    write_file(
        dir,
        "crates/consumer/Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\nlib = { path = \"../lib\" }\nreg-b = \"1\"\n",
    );
    write_file(dir, "crates/consumer/src/lib.rs", "");
    write_vendored_crate(dir, "reg-a", "1.0.0");
    write_vendored_crate(dir, "reg-b", reg_b);
    write_file(
        dir,
        ".cargo/config.toml",
        "[source.crates-io]\nreplace-with = \
         \"vendored-sources\"\n\n[source.vendored-sources]\ndirectory = \"vendor\"\n",
    );
    write_file(dir, "Cargo.lock", &cargo_lockfile(reg_b));
}

async fn open(dir: &Path) -> Workspace {
    Workspace::find_internal(Some(dir.to_string_lossy().into_owned()), false)
        .await
        .unwrap()
}

/// Native relative paths use the platform separator; compare them in one form.
fn unix_path(path: String) -> String {
    path.replace('\\', "/")
}

fn pairs(packages: &[crate::Package]) -> Vec<(String, String)> {
    let mut pairs: Vec<_> = packages
        .iter()
        .map(|package| {
            (
                package.name.clone(),
                unix_path(package.relative_path.clone()),
            )
        })
        .collect();
    pairs.sort_by(|left, right| left.1.cmp(&right.1));
    pairs
}

async fn affected(
    workspace: &Workspace,
    files: &[&str],
    base: Option<&str>,
    optimize_global_invalidations: Option<bool>,
) -> Vec<(String, String)> {
    let packages = workspace
        .affected_packages(
            files.iter().map(|file| file.to_string()).collect(),
            base.map(str::to_string),
            optimize_global_invalidations,
        )
        .await
        .unwrap();
    pairs(&packages)
}

fn all_packages() -> Vec<(String, String)> {
    vec![
        ("consumer".to_string(), "crates/consumer".to_string()),
        ("lib".to_string(), "crates/lib".to_string()),
        ("leaf".to_string(), "packages/leaf".to_string()),
        ("shared".to_string(), "packages/shared".to_string()),
        ("web".to_string(), "packages/web".to_string()),
    ]
}

#[tokio::test]
async fn resolution_files_select_their_owning_packages() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    mixed_repository(dir, "1.0.0");
    git(dir, &["init", "--quiet"]);
    git(dir, &["config", "user.email", "turbo-test@example.com"]);
    git(dir, &["config", "user.name", "Turbo Test"]);
    commit(dir, "initial");

    let workspace = open(dir).await;
    assert!(workspace.is_multi_package);
    assert_eq!(
        pairs(&workspace.find_packages().await.unwrap()),
        all_packages()
    );

    let graph = workspace
        .find_packages_with_graph()
        .await
        .unwrap()
        .into_iter()
        .map(|(path, details)| {
            let mut dependencies: Vec<_> =
                details.dependencies.into_iter().map(unix_path).collect();
            let mut dependents: Vec<_> = details.dependents.into_iter().map(unix_path).collect();
            dependencies.sort();
            dependents.sort();
            (unix_path(path), (dependencies, dependents))
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(
        graph.get("packages/web"),
        Some(&(vec!["packages/shared".to_string()], Vec::new()))
    );
    assert_eq!(
        graph.get("packages/shared"),
        Some(&(Vec::new(), vec!["packages/web".to_string()]))
    );
    assert_eq!(graph.get("packages/leaf"), Some(&(Vec::new(), Vec::new())));
    assert_eq!(
        graph.get("crates/consumer"),
        Some(&(vec!["crates/lib".to_string()], Vec::new()))
    );
    assert_eq!(
        graph.get("crates/lib"),
        Some(&(Vec::new(), vec!["crates/consumer".to_string()]))
    );

    // Unchanged inputs select nothing, an ordinary file selects its owner, and
    // a resolution file without a base ref stays conservative.
    assert!(
        affected(
            &workspace,
            &["package-lock.json", "Cargo.lock"],
            Some("HEAD"),
            Some(true)
        )
        .await
        .is_empty()
    );
    let leaf_file = ["packages", "leaf", "file.txt"].join(std::path::MAIN_SEPARATOR_STR);
    assert_eq!(
        affected(&workspace, &[&leaf_file], Some("HEAD"), Some(true)).await,
        vec![("leaf".to_string(), "packages/leaf".to_string())]
    );
    assert_eq!(
        affected(&workspace, &["Cargo.lock"], None, None).await,
        all_packages()
    );

    // One range changes both lockfiles: `picocolors` moves for `shared` only
    // and `reg-b` moves for `consumer` only.
    write_file(dir, "package-lock.json", &npm_lockfile("1.0.1"));
    write_vendored_crate(dir, "reg-b", "1.0.1");
    write_file(dir, "Cargo.lock", &cargo_lockfile("1.0.1"));
    commit(dir, "bump both lockfiles");

    let changed = open(dir).await;
    assert_eq!(
        affected(
            &changed,
            &["package-lock.json", "Cargo.lock"],
            Some("HEAD~1"),
            Some(true)
        )
        .await,
        vec![
            ("consumer".to_string(), "crates/consumer".to_string()),
            ("shared".to_string(), "packages/shared".to_string()),
        ]
    );
    assert_eq!(
        affected(&changed, &["package-lock.json"], Some("HEAD~1"), Some(true)).await,
        vec![("shared".to_string(), "packages/shared".to_string())]
    );
    assert_eq!(
        affected(&changed, &["Cargo.lock"], Some("HEAD~1"), Some(true)).await,
        vec![("consumer".to_string(), "crates/consumer".to_string())]
    );
    assert!(
        affected(
            &changed,
            &["package-lock.json", "Cargo.lock"],
            Some("HEAD"),
            Some(true)
        )
        .await
        .is_empty()
    );
    assert_eq!(
        affected(
            &changed,
            &["Cargo.lock"],
            Some("refs/heads/missing"),
            Some(true)
        )
        .await,
        all_packages()
    );

    // The binding and the CLI share one reader, so both select the same real
    // packages for the same range.
    let root = AbsoluteSystemPathBuf::try_from(dir).unwrap();
    let scm = SCM::new(&root);
    let graph = changed.graph().unwrap();
    let detector = ScopeChangeDetector::new(
        &root,
        &scm,
        graph,
        RepoFiles::new(),
        std::iter::empty(),
        Vec::new(),
    )
    .unwrap();
    let mut cli_selection: Vec<String> = detector
        .changed_packages(&GitRange {
            from_ref: Some("HEAD~1".to_string()),
            to_ref: None,
            include_uncommitted: false,
            allow_unknown_objects: false,
            merge_base: false,
        })
        .unwrap()
        .into_keys()
        .filter(|name| graph.is_real_package(name))
        .map(|name| name.as_str().to_string())
        .collect();
    cli_selection.sort();
    let binding_selection: Vec<String> = affected(
        &changed,
        &["package-lock.json", "Cargo.lock"],
        Some("HEAD~1"),
        Some(true),
    )
    .await
    .into_iter()
    .map(|(name, _)| name)
    .collect::<std::collections::BTreeSet<_>>()
    .into_iter()
    .collect();
    assert_eq!(cli_selection, binding_selection);
}
