//! Lockfile change detection across ecosystems.
//!
//! Every changed resolution file contributes affected packages. A change in one
//! ecosystem's lockfile must never hide a dependency change in another's, which
//! package-level `--affected` would otherwise miss.

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{collections::HashMap, path::Path};

use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_repository::{
    bootstrap::{ContributorOptions, Registry, RepositoryBootstrap},
    change_mapper::PackageInclusionReason,
    package_graph::{PackageGraph, PackageName},
    repo_files::RepoFiles,
    toolchain::ToolchainId,
};
use turborepo_scope::{GitChangeDetector, ScopeChangeDetector};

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

/// The same npm lockfile with different whitespace, so the two snapshots parse
/// to identical resolutions.
fn package_lock(pretty: bool) -> String {
    if pretty {
        r#"{
    "name": "root",
    "lockfileVersion": 3,
    "requires": true,
    "packages": {
        "": {
            "name": "root",
            "workspaces": ["packages/*"]
        },
        "packages/shared": {
            "name": "shared",
            "version": "0.0.0"
        },
        "packages/web": {
            "name": "web",
            "version": "0.0.0"
        }
    }
}
"#
        .to_string()
    } else {
        r#"{"name":"root","lockfileVersion":3,"requires":true,"packages":{"":{"name":"root","workspaces":["packages/*"]},"packages/shared":{"name":"shared","version":"0.0.0"},"packages/web":{"name":"web","version":"0.0.0"}}}
"#
        .to_string()
    }
}

/// A Cargo workspace lockfile where `app` resolves `reg-a` and `lib` resolves
/// `reg-b`, so only `app`'s closure moves when `reg-a` is bumped.
fn cargo_lock(reg_a_version: &str) -> String {
    format!(
        r#"version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["reg-a"]

[[package]]
name = "lib"
version = "0.1.0"
dependencies = ["reg-b"]

[[package]]
name = "reg-a"
version = "{reg_a_version}"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "reg-a-{reg_a_version}"

[[package]]
name = "reg-b"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "reg-b-1.0.0"
"#
    )
}

/// An npm workspace and a Cargo workspace in one repository.
fn mixed_repository(dir: &Path) {
    write_file(
        dir,
        "package.json",
        r#"{"name":"root","private":true,"packageManager":"npm@10.5.0","workspaces":["packages/*"]}"#,
    );
    write_file(dir, "packages/web/package.json", r#"{"name":"web"}"#);
    write_file(dir, "packages/shared/package.json", r#"{"name":"shared"}"#);
    write_file(dir, "package-lock.json", &package_lock(false));
    write_file(
        dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname = \
         \"acme\"\n",
    );
    for (name, dependency) in [("app", "reg-a"), ("lib", "reg-b")] {
        write_file(
            dir,
            &format!("crates/{name}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \
                 \"2021\"\n\n[dependencies]\n{dependency} = \"1\"\n"
            ),
        );
        write_file(dir, &format!("crates/{name}/src/lib.rs"), "");
    }
    write_file(dir, "Cargo.lock", &cargo_lock("1.0.0"));
}

async fn changed_packages(
    root: &AbsoluteSystemPath,
) -> HashMap<PackageName, PackageInclusionReason> {
    // Cargo contributes membership from its manifests alone; this test is about
    // change detection, not about running `cargo metadata`.
    let observation = RepositoryBootstrap::new(Registry::new([ToolchainId::RUST]))
        .observe(root)
        .unwrap();
    let (root_package_json, plan) = observation.into_graph_parts().unwrap();
    let mut builder = PackageGraph::builder_optional(root, root_package_json);
    for contributor in plan.contributors(ContributorOptions {
        resolve_external_dependencies: false,
        ..ContributorOptions::default()
    }) {
        builder = builder.with_contributor(contributor);
    }
    for diff in plan.resolution_diffs() {
        builder = builder.with_resolution_diff(diff);
    }
    let graph = builder.build().await.unwrap();

    let scm = turborepo_scm::SCM::new(root);
    let detector = ScopeChangeDetector::new(
        root,
        &scm,
        &graph,
        RepoFiles::new(),
        std::iter::empty(),
        Vec::new(),
    )
    .unwrap();
    detector
        .changed_packages(Some("HEAD~1"), None, false, false, false)
        .unwrap()
}

#[tokio::test]
async fn a_javascript_lockfile_edit_does_not_hide_a_cargo_dependency_change() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    mixed_repository(dir);
    git(dir, &["init", "--quiet"]);
    git(dir, &["config", "user.email", "turbo-test@example.com"]);
    git(dir, &["config", "user.name", "Turbo Test"]);
    commit(dir, "initial");

    // `reg-a` moves for `app` only, and the npm lockfile changes whitespace,
    // which resolves to no changed npm packages.
    write_file(dir, "Cargo.lock", &cargo_lock("1.0.1"));
    write_file(dir, "package-lock.json", &package_lock(true));
    commit(dir, "bump reg-a");

    let root = AbsoluteSystemPathBuf::try_from(dir).unwrap();
    let changed = changed_packages(&root).await;

    assert!(
        !changed
            .values()
            .any(|reason| matches!(reason, PackageInclusionReason::All(_))),
        "a native dependency change must stay scoped: {changed:?}"
    );
    assert!(
        changed.contains_key(&PackageName::from("app")),
        "the crate whose closure changed must be affected: {changed:?}"
    );
    assert!(
        !changed.contains_key(&PackageName::from("lib")),
        "a crate whose closure did not change must not be affected: {changed:?}"
    );
    assert!(
        !changed.contains_key(&PackageName::from("web")),
        "a JavaScript package with no resolution change must not be affected: {changed:?}"
    );
}
