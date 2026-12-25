//! Lockfile change detection across ecosystems.
//!
//! Every changed resolution file contributes affected packages. A change in one
//! ecosystem's lockfile must never hide a dependency change in another's, which
//! package-level `--affected` would otherwise miss.

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{collections::HashMap, path::Path, sync::Arc};

use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_repository::{
    bootstrap::{ContributorOptions, Registry, RepositoryBootstrap},
    change_knowledge::ChangeObservation,
    change_mapper::PackageInclusionReason,
    external_resolution::{
        ExternalPackageIdentity, ExternalResolutionData, ExternalResolutionDomain,
        PackageResolution, ResolutionCompleteness,
    },
    package_graph::{PackageGraph, PackageName, PackageNode},
    package_json::PackageJson,
    relationships::{DependencyKind, Relationship},
    repo_files::RepoFiles,
    toolchain::{
        DiscoverPackageScopesFuture, DiscoverPackagesFuture, DiscoveredPackage,
        DiscoveredPackageScopes, DiscoveredPackages, RepositoryContributor, ToolchainId,
        WorkspaceRoot,
    },
};
use turborepo_scope::{GitChangeDetector, GitRange, ScopeChangeDetector};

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

async fn build_mixed_graph(root: &AbsoluteSystemPath) -> PackageGraph {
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
    builder.build().await.unwrap()
}

async fn changed_packages_since(
    root: &AbsoluteSystemPath,
    from_ref: &str,
) -> HashMap<PackageName, PackageInclusionReason> {
    let graph = build_mixed_graph(root).await;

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
        .changed_packages(&GitRange {
            from_ref: Some(from_ref.to_string()),
            ..Default::default()
        })
        .unwrap()
}

async fn changed_packages(
    root: &AbsoluteSystemPath,
) -> HashMap<PackageName, PackageInclusionReason> {
    changed_packages_since(root, "HEAD~1").await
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

/// An npm workspace whose packages resolve different registry packages from
/// one lockfile.
fn npm_workspace(dir: &Path) {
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
}

/// The same npm workspace lockfile with `picocolors` at `picocolors`.
fn npm_workspace_lock(picocolors: &str) -> String {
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

#[tokio::test]
async fn a_javascript_lockfile_change_selects_only_its_affected_workspaces() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    npm_workspace(dir);
    write_file(dir, "package-lock.json", &npm_workspace_lock("1.0.0"));
    git(dir, &["init", "--quiet"]);
    git(dir, &["config", "user.email", "turbo-test@example.com"]);
    git(dir, &["config", "user.name", "Turbo Test"]);
    commit(dir, "initial");

    // A whitespace-only edit parses to the same resolution and selects nothing.
    let pretty = serde_json::to_string_pretty(
        &serde_json::from_str::<serde_json::Value>(&npm_workspace_lock("1.0.0")).unwrap(),
    )
    .unwrap();
    write_file(dir, "package-lock.json", &pretty);
    commit(dir, "reformat lockfile");
    let root = AbsoluteSystemPathBuf::try_from(dir).unwrap();
    let unchanged = changed_packages(&root).await;
    let unchanged_packages: Vec<&PackageName> = unchanged
        .keys()
        .filter(|name| **name != PackageName::Root)
        .collect();
    assert!(
        unchanged_packages.is_empty(),
        "a lockfile edit that resolves identically selects no workspace: {unchanged:?}"
    );

    // `picocolors` moves for `shared` only: `web` depends on `shared`, and
    // `leaf` resolves only `is-number`.
    write_file(dir, "package-lock.json", &npm_workspace_lock("1.0.1"));
    commit(dir, "bump picocolors");
    let changed = changed_packages(&root).await;
    assert!(
        !changed
            .values()
            .any(|reason| matches!(reason, PackageInclusionReason::All(_))),
        "a JavaScript dependency change must stay scoped: {changed:?}"
    );
    assert!(
        changed.contains_key(&PackageName::from("shared")),
        "the workspace whose closure changed must be affected: {changed:?}"
    );
    assert!(
        !changed.contains_key(&PackageName::from("web")),
        "a workspace whose own closure did not change is reached through its dependency edge, not \
         the lockfile change itself: {changed:?}"
    );
    assert!(
        !changed.contains_key(&PackageName::from("leaf")),
        "a workspace whose closure did not change must not be affected: {changed:?}"
    );
}

#[tokio::test]
async fn mixed_repository_exposes_resolution_files_membership_edges_and_selection() {
    use std::collections::BTreeSet;

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();

    // Mixed npm + Cargo repository with internal dependency edges in both
    // ecosystems: web -> shared (npm) and app -> lib (Cargo), plus acme -> {app,
    // lib}.
    npm_workspace(dir);
    write_file(dir, "package-lock.json", &npm_workspace_lock("1.0.0"));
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
        "crates/app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
         \"2021\"\n\n[dependencies]\nlib = { path = \"../lib\" }\nreg-b = \"1\"\n",
    );
    write_file(dir, "crates/app/src/lib.rs", "");
    let cargo_lock_with_edge = |reg_a_version: &str| {
        format!(
            r#"version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["lib", "reg-b"]

[[package]]
name = "lib"
version = "0.1.0"
dependencies = ["reg-a"]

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
    };
    write_file(dir, "Cargo.lock", &cargo_lock_with_edge("1.0.0"));

    git(dir, &["init", "--quiet"]);
    git(dir, &["config", "user.email", "turbo-test@example.com"]);
    git(dir, &["config", "user.name", "Turbo Test"]);
    commit(dir, "initial");

    let root = AbsoluteSystemPathBuf::try_from(dir).unwrap();
    let graph = build_mixed_graph(&root).await;

    assert_eq!(
        graph
            .resolution_files()
            .iter()
            .map(|file| (file.path().to_unix().to_string(), file.domain().as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("package-lock.json".to_string(), "javascript"),
            ("Cargo.lock".to_string(), "cargo"),
        ]
    );

    let members: BTreeSet<String> = graph
        .package_task_contexts()
        .map(|ctx| ctx.package().as_str().to_string())
        .collect();
    assert_eq!(
        members,
        BTreeSet::from([
            "//".to_string(),
            "acme".to_string(),
            "app".to_string(),
            "leaf".to_string(),
            "lib".to_string(),
            "shared".to_string(),
            "web".to_string(),
        ])
    );

    let deps_of = |name: &str| -> BTreeSet<String> {
        graph
            .immediate_dependencies(&PackageNode::Workspace(PackageName::from(name)))
            .unwrap()
            .into_iter()
            .filter_map(|node| match node {
                PackageNode::Workspace(pkg) => Some(pkg.as_str().to_string()),
                PackageNode::Root => None,
            })
            .collect()
    };
    assert_eq!(deps_of("web"), BTreeSet::from(["shared".to_string()]));
    assert!(deps_of("shared").is_empty());
    assert!(deps_of("leaf").is_empty());
    assert_eq!(deps_of("app"), BTreeSet::from(["lib".to_string()]));
    assert!(deps_of("lib").is_empty());
    assert_eq!(
        deps_of("acme"),
        BTreeSet::from(["app".to_string(), "lib".to_string()])
    );

    let unchanged = changed_packages_since(&root, "HEAD").await;
    assert!(unchanged.is_empty(), "unchanged range: {unchanged:?}");

    write_file(dir, "Cargo.lock", &cargo_lock_with_edge("1.0.1"));
    commit(dir, "bump reg-a");
    let cargo_changed = changed_packages(&root).await;
    assert_eq!(
        cargo_changed.get(&PackageName::Root),
        Some(&PackageInclusionReason::ConservativeRootLockfileChanged),
        "Cargo.lock must mark Root with ConservativeRootLockfileChanged: {cargo_changed:?}"
    );
    let cargo_non_root: BTreeSet<String> = cargo_changed
        .keys()
        .filter(|name| **name != PackageName::Root)
        .map(|name| name.as_str().to_string())
        .collect();
    assert_eq!(
        cargo_non_root,
        BTreeSet::from(["acme".to_string(), "app".to_string(), "lib".to_string()])
    );

    write_file(dir, "package-lock.json", &npm_workspace_lock("1.0.1"));
    commit(dir, "bump picocolors");
    let js_changed = changed_packages(&root).await;
    assert_eq!(
        js_changed.get(&PackageName::Root),
        Some(&PackageInclusionReason::ConservativeRootLockfileChanged),
        "package-lock.json must mark Root with ConservativeRootLockfileChanged: {js_changed:?}"
    );
    let js_non_root: BTreeSet<String> = js_changed
        .keys()
        .filter(|name| **name != PackageName::Root)
        .map(|name| name.as_str().to_string())
        .collect();
    assert_eq!(js_non_root, BTreeSet::from(["shared".to_string()]));

    let combined = changed_packages_since(&root, "HEAD~2").await;
    let combined_non_root: BTreeSet<String> = combined
        .keys()
        .filter(|name| **name != PackageName::Root)
        .map(|name| name.as_str().to_string())
        .collect();
    assert_eq!(
        combined_non_root,
        BTreeSet::from([
            "acme".to_string(),
            "app".to_string(),
            "lib".to_string(),
            "shared".to_string(),
        ])
    );
}

/// A Go workspace whose module resolution has no comparison. Its resolution
/// files are declared with the Go domain through change observation and
/// external resolution, but no `ResolutionDiff` is registered.
struct GoWithoutComparison {
    root: AbsoluteSystemPathBuf,
}

impl RepositoryContributor for GoWithoutComparison {
    fn id(&self) -> ToolchainId {
        ToolchainId::GO
    }

    fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
        Box::pin(async move {
            let package = |name: &str, module: &str, relationships: Vec<Relationship>| {
                DiscoveredPackage::package(
                    Some(name.to_string()),
                    self.root.join_components(&["packages", module, "go.mod"]),
                )
                .with_native_relationships(relationships)
            };
            let go_packages = vec![
                package(
                    "api",
                    "api",
                    vec![Relationship::internal(
                        "consumer",
                        DependencyKind::Production,
                    )],
                ),
                package("consumer", "consumer", Vec::new()),
                package("independent", "independent", Vec::new()),
            ];
            let aggregate = DiscoveredPackage::aggregate(
                "go-workspace".to_string(),
                self.root.join_component("go.work"),
            )
            .with_native_relationships(
                ["api", "consumer", "independent"]
                    .into_iter()
                    .map(|name| Relationship::internal(name, DependencyKind::Production))
                    .collect(),
            );
            let members = ["api", "consumer", "go-workspace", "independent"];
            let packages = members
                .iter()
                .map(|member| {
                    PackageResolution::new(
                        (*member).to_string(),
                        Vec::<ExternalPackageIdentity>::new(),
                    )
                })
                .collect();
            let resolution = ExternalResolutionDomain::new(
                turborepo_repository::go::RESOLUTION_DOMAIN.clone(),
                ToolchainId::GO,
                turbopath::AnchoredSystemPathBuf::default(),
                members.map(String::from),
                [turbopath::AnchoredSystemPathBuf::from_raw("go.work.sum").unwrap()],
                ExternalResolutionData::Resolved {
                    completeness: ResolutionCompleteness::Complete,
                    packages,
                },
            );
            let observation = ChangeObservation::new()
                .with_resolution_file(
                    "go.work.sum",
                    turborepo_repository::go::RESOLUTION_DOMAIN.clone(),
                )
                .with_resolution_file(
                    "packages/api/go.sum",
                    turborepo_repository::go::RESOLUTION_DOMAIN.clone(),
                )
                .with_resolution_file(
                    "packages/consumer/go.sum",
                    turborepo_repository::go::RESOLUTION_DOMAIN.clone(),
                )
                .with_resolution_file(
                    "packages/independent/go.sum",
                    turborepo_repository::go::RESOLUTION_DOMAIN.clone(),
                );
            let mut packages = go_packages;
            packages.push(aggregate);
            Ok(
                DiscoveredPackages::new(
                    packages,
                    vec![WorkspaceRoot::new("go", self.root.clone())],
                )
                .with_external_resolution(resolution)
                .with_change_observation(observation),
            )
        })
    }

    fn discover_package_scopes(&self) -> DiscoverPackageScopesFuture<'_> {
        Box::pin(async move {
            let discovered = self.discover_packages().await?;
            Ok(DiscoveredPackageScopes::from_full_observation(
                discovered.packages(),
                discovered.workspace_roots(),
            ))
        })
    }
}

async fn build_go_mixed_graph(root: &AbsoluteSystemPath) -> PackageGraph {
    PackageGraph::builder(
        root,
        PackageJson::load(&root.join_component("package.json")).unwrap(),
    )
    .with_contributor(Arc::new(GoWithoutComparison {
        root: root.to_owned(),
    }))
    .build()
    .await
    .unwrap()
}

async fn go_changed_packages_since(
    root: &AbsoluteSystemPath,
    from_ref: &str,
) -> HashMap<PackageName, PackageInclusionReason> {
    let graph = build_go_mixed_graph(root).await;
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
        .changed_packages(&GitRange {
            from_ref: Some(from_ref.to_string()),
            ..Default::default()
        })
        .unwrap()
}

/// The written rule: a domain without a comparison selects all of its own
/// packages. A Go resolution file change selects every Go package, including
/// unrelated modules, while a JavaScript lockfile change beside it still goes
/// to the JavaScript comparison.
#[tokio::test]
async fn uncompared_go_resolution_file_selects_every_go_package_and_not_javascript() {
    use std::collections::BTreeSet;

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    npm_workspace(dir);
    write_file(dir, "package-lock.json", &npm_workspace_lock("1.0.0"));
    write_file(
        dir,
        "go.work",
        "go 1.22\n\nuse (\n\t./packages/api\n\t./packages/consumer\n\t./packages/independent\n)\n",
    );
    write_file(dir, "go.work.sum", "");
    for module in ["api", "consumer", "independent"] {
        write_file(
            dir,
            &format!("packages/{module}/go.mod"),
            &format!("module example.com/{module}\n"),
        );
        write_file(
            dir,
            &format!("packages/{module}/go.sum"),
            "example.com/dep v1.0.0 h1:abc=\n",
        );
    }
    git(dir, &["init", "--quiet"]);
    git(dir, &["config", "user.email", "turbo-test@example.com"]);
    git(dir, &["config", "user.name", "Turbo Test"]);
    commit(dir, "initial");

    let root = AbsoluteSystemPathBuf::try_from(dir).unwrap();
    let graph = build_go_mixed_graph(&root).await;

    assert_eq!(
        graph
            .resolution_files()
            .iter()
            .map(|file| {
                (
                    file.path().to_unix().to_string(),
                    file.domain().as_str().to_string(),
                )
            })
            .collect::<Vec<_>>(),
        vec![
            ("package-lock.json".to_string(), "javascript".to_string()),
            ("go.work.sum".to_string(), "go".to_string()),
            ("packages/api/go.sum".to_string(), "go".to_string()),
            ("packages/consumer/go.sum".to_string(), "go".to_string()),
            ("packages/independent/go.sum".to_string(), "go".to_string()),
        ]
    );

    let members: BTreeSet<String> = graph
        .package_task_contexts()
        .map(|context| context.package().as_str().to_string())
        .collect();
    assert_eq!(
        members,
        BTreeSet::from([
            "//".to_string(),
            "api".to_string(),
            "consumer".to_string(),
            "go-workspace".to_string(),
            "independent".to_string(),
            "leaf".to_string(),
            "shared".to_string(),
            "web".to_string(),
        ])
    );
    let deps_of = |name: &str| -> BTreeSet<String> {
        graph
            .immediate_dependencies(&PackageNode::Workspace(PackageName::from(name)))
            .unwrap()
            .into_iter()
            .filter_map(|node| match node {
                PackageNode::Workspace(pkg) => Some(pkg.as_str().to_string()),
                PackageNode::Root => None,
            })
            .collect()
    };
    assert_eq!(deps_of("web"), BTreeSet::from(["shared".to_string()]));
    assert_eq!(deps_of("api"), BTreeSet::from(["consumer".to_string()]));
    assert_eq!(
        deps_of("go-workspace"),
        BTreeSet::from([
            "api".to_string(),
            "consumer".to_string(),
            "independent".to_string(),
        ])
    );

    let unchanged = go_changed_packages_since(&root, "HEAD").await;
    assert!(unchanged.is_empty(), "unchanged range: {unchanged:?}");

    write_file(
        dir,
        "packages/api/go.sum",
        "example.com/dep v1.0.1 h1:def=\n",
    );
    commit(dir, "bump go dependency");
    let go_changed = go_changed_packages_since(&root, "HEAD~1").await;
    assert!(
        !go_changed
            .values()
            .any(|reason| matches!(reason, PackageInclusionReason::All(_))),
        "an uncompared Go resolution change must stay scoped: {go_changed:?}"
    );
    let go_names: BTreeSet<String> = go_changed
        .keys()
        .filter(|name| **name != PackageName::Root)
        .map(|name| name.as_str().to_string())
        .collect();
    assert_eq!(
        go_names,
        BTreeSet::from([
            "api".to_string(),
            "consumer".to_string(),
            "go-workspace".to_string(),
            "independent".to_string(),
        ]),
        "every Go package is selected, including the unrelated module"
    );
    assert!(
        !go_names.contains("shared") && !go_names.contains("web") && !go_names.contains("leaf"),
        "JavaScript packages stay unselected: {go_changed:?}"
    );

    write_file(dir, "package-lock.json", &npm_workspace_lock("1.0.1"));
    commit(dir, "bump npm dependency");
    let js_changed = go_changed_packages_since(&root, "HEAD~1").await;
    let js_names: BTreeSet<String> = js_changed
        .keys()
        .filter(|name| **name != PackageName::Root)
        .map(|name| name.as_str().to_string())
        .collect();
    assert_eq!(
        js_names,
        BTreeSet::from(["shared".to_string()]),
        "the JavaScript lockfile still uses its precise comparison: {js_changed:?}"
    );

    let combined = go_changed_packages_since(&root, "HEAD~2").await;
    let combined_names: BTreeSet<String> = combined
        .keys()
        .filter(|name| **name != PackageName::Root)
        .map(|name| name.as_str().to_string())
        .collect();
    assert_eq!(
        combined_names,
        BTreeSet::from([
            "api".to_string(),
            "consumer".to_string(),
            "go-workspace".to_string(),
            "independent".to_string(),
            "shared".to_string(),
        ]),
        "each changed resolution file contributes through its own domain"
    );
}
