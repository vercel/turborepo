//! Lockfile closure resolution without a [`super::PackageGraph`].
//!
//! Consumers that only need the set of external packages a workspace's
//! lockfile pins (for example dependency auditing) don't need the internal
//! package graph, task knowledge, or change knowledge that
//! [`super::PackageGraphBuilder`] constructs. This walks the workspace
//! `package.json` files just far enough to split internal from external
//! declarations, then computes the transitive closure over the lockfile.

use std::collections::{BTreeMap, HashMap, HashSet};

use rayon::prelude::*;
use turbopath::{AbsoluteSystemPath, AnchoredSystemPath, AnchoredSystemPathBuf};
use turborepo_lockfiles::{Lockfile, Package};

use super::dep_splitter::classify_manifests;
use crate::{
    external_resolution::{DeclaredDependency, PeerDeclarations, external_declarations},
    package_json::PackageJson,
    package_manager::{self, JsPackageManager},
    repo_files::RepoFiles,
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    PackageManager(#[from] package_manager::Error),
    #[error(transparent)]
    PackageJson(#[from] crate::package_json::Error),
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
    #[error(transparent)]
    Lockfile(#[from] turborepo_lockfiles::Error),
}

/// Every external package reachable from any workspace package's
/// declarations, deduplicated by lockfile key and sorted.
///
/// Workspace packages are discovered through the package manager's workspace
/// globs; declarations that resolve to another workspace package are excluded
/// so the result mirrors the lockfile domain of
/// [`super::PackageGraph::javascript_external_resolution`].
pub fn external_packages(
    repo_root: &AbsoluteSystemPath,
    package_manager: &JsPackageManager,
    root_package_json: &PackageJson,
    lockfile: &dyn Lockfile,
    repo_files: &RepoFiles,
) -> Result<Vec<Package>, Error> {
    let workspace_paths = match package_manager.get_package_jsons(repo_root, repo_files) {
        Ok(paths) => paths.collect::<Vec<_>>(),
        // No configured workspaces is not an error: only the root manifest
        // contributes declarations.
        Err(package_manager::Error::Workspace(_)) => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    let mut manifests = workspace_paths
        .into_par_iter()
        .map(|path| {
            let package_json = PackageJson::load(&path)?;
            let manifest_path = AnchoredSystemPathBuf::relative_path_between(repo_root, &path);
            Ok((manifest_path, package_json))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    // The root manifest is supplied separately and is the only root package.
    // A workspace glob that matches the repository root must not add a second
    // entry under its own name.
    manifests.retain(|(manifest_path, _)| {
        manifest_path
            .parent()
            .is_some_and(|directory| !directory.as_str().is_empty())
    });
    manifests.push((
        AnchoredSystemPathBuf::from_raw("package.json")?,
        root_package_json.clone(),
    ));
    let relative_paths: Vec<&AnchoredSystemPath> = manifests
        .iter()
        .map(|(manifest_path, _)| manifest_path.as_ref())
        .collect();
    let inputs: Vec<(&AnchoredSystemPath, &PackageJson)> = relative_paths
        .iter()
        .zip(manifests.iter())
        .map(|(manifest_path, (_, package_json))| (*manifest_path, package_json))
        .collect();
    let link_workspace_packages = package_manager.link_workspace_packages(repo_root, repo_files);
    let catalogs = package_manager.read_catalogs(repo_root, repo_files);
    let classified = classify_manifests(
        repo_root,
        &inputs,
        Some(root_package_json),
        link_workspace_packages,
        catalogs.as_ref(),
    );

    let external_dependencies: HashMap<String, BTreeMap<String, String>> = manifests
        .iter()
        .zip(classified)
        .map(|((manifest_path, _), relationships)| {
            let directory = manifest_path
                .parent()
                .map(AnchoredSystemPath::to_owned)
                .unwrap_or_default();
            let dependencies = external_declarations(
                relationships
                    .iter()
                    .map(DeclaredDependency::from_relationship),
                PeerDeclarations::Drop,
            )
            .into_iter()
            .map(|declaration| {
                (
                    declaration.declaration_name.to_owned(),
                    declaration.specifier.to_owned(),
                )
            })
            .collect::<BTreeMap<_, _>>();
            (directory.to_unix().to_string(), dependencies)
        })
        .collect();

    let closures = turborepo_lockfiles::all_transitive_closures_sorted(
        lockfile,
        external_dependencies,
        false,
    )?;
    let mut seen = HashSet::new();
    let mut packages: Vec<Package> = closures
        .into_values()
        .flatten()
        .filter(|package| seen.insert(package.key.clone()))
        .map(|package| (*package).clone())
        .collect();
    packages.sort_unstable();
    Ok(packages)
}

#[cfg(test)]
mod tests {
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_lockfiles::{NpmLockfile, VltLockfile};

    use super::*;

    #[test]
    fn optional_override_keeps_the_installed_external_package() {
        let dir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(dir.path()).unwrap();

        repo_root
            .join_component("package.json")
            .create_with_contents(r#"{"name": "root", "workspaces": ["packages/*"]}"#)
            .unwrap();
        // npm installs the optional override, not the workspace declaration it
        // shadows, so `lib` here is the registry package the lockfile pins.
        let app_dir = repo_root.join_components(&["packages", "app"]);
        app_dir.create_dir_all().unwrap();
        app_dir
            .join_component("package.json")
            .create_with_contents(
                r#"{
                    "name": "app",
                    "version": "1.0.0",
                    "dependencies": { "lib": "workspace:*" },
                    "optionalDependencies": { "lib": "npm:external-lib@^1.0.0" }
                }"#,
            )
            .unwrap();
        let lib_dir = repo_root.join_components(&["packages", "lib"]);
        lib_dir.create_dir_all().unwrap();
        lib_dir
            .join_component("package.json")
            .create_with_contents(r#"{"name": "lib", "version": "1.0.0"}"#)
            .unwrap();

        let lockfile = NpmLockfile::load(
            br#"{
                "name": "root",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": true,
                "packages": {
                    "": { "name": "root", "version": "1.0.0", "workspaces": ["packages/*"] },
                    "node_modules/app": { "resolved": "packages/app", "link": true },
                    "packages/app": { "name": "app", "version": "1.0.0" },
                    "packages/lib": { "name": "lib", "version": "1.0.0" },
                    "node_modules/lib": {
                        "name": "external-lib",
                        "version": "1.2.0",
                        "resolved": "https://registry.npmjs.org/external-lib/-/external-lib-1.2.0.tgz",
                        "dependencies": { "transitive": "^1.0.0" }
                    },
                    "node_modules/transitive": {
                        "version": "1.0.0",
                        "resolved": "https://registry.npmjs.org/transitive/-/transitive-1.0.0.tgz"
                    }
                }
            }"#,
        )
        .unwrap();

        let root_package_json =
            PackageJson::load(&repo_root.join_component("package.json")).unwrap();
        let packages = external_packages(
            &repo_root,
            &JsPackageManager::npm(),
            &root_package_json,
            &lockfile,
            &RepoFiles::new(),
        )
        .unwrap();
        let keys: Vec<&str> = packages.iter().map(|pkg| pkg.key.as_str()).collect();
        assert_eq!(keys, vec!["node_modules/lib", "node_modules/transitive"]);
    }

    #[test]
    fn vlt_catalog_default_stays_distinct_from_unnamed_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(dir.path()).unwrap();

        // Unnamed `catalog.lib` matches the local workspace `lib@1.0.0`,
        // while `catalogs.default.lib` selects a registry version `^9.0.0`.
        repo_root
            .join_component("vlt.json")
            .create_with_contents(
                r#"{
                    "workspaces": ["packages/*"],
                    "catalog": { "lib": "^1.0.0" },
                    "catalogs": { "default": { "lib": "^9.0.0" } }
                }"#,
            )
            .unwrap();
        repo_root
            .join_component("package.json")
            .create_with_contents(r#"{"name": "root", "packageManager": "vlt@1.9.0"}"#)
            .unwrap();
        let lib_dir = repo_root.join_components(&["packages", "lib"]);
        lib_dir.create_dir_all().unwrap();
        lib_dir
            .join_component("package.json")
            .create_with_contents(r#"{"name": "lib", "version": "1.0.0"}"#)
            .unwrap();
        let app_dir = repo_root.join_components(&["packages", "app"]);
        app_dir.create_dir_all().unwrap();
        app_dir
            .join_component("package.json")
            .create_with_contents(
                r#"{
                    "name": "app",
                    "version": "1.0.0",
                    "dependencies": { "lib": "catalog:default" }
                }"#,
            )
            .unwrap();

        let lockfile = VltLockfile::load(
            br#"{
                "lockfileVersion": 1,
                "options": {
                    "registries": { "npm": "https://registry.npmjs.org/" }
                },
                "nodes": {
                    "~npm~lib@9.0.0": [0, "lib", "sha512-aaa", "https://registry.npmjs.org/lib/-/lib-9.0.0.tgz"],
                    "~npm~transitive@1.0.0": [0, "transitive", "sha512-bbb", "https://registry.npmjs.org/transitive/-/transitive-1.0.0.tgz"]
                },
                "edges": {
                    "workspace~packages+app lib": "prod catalog:default ~npm~lib@9.0.0",
                    "~npm~lib@9.0.0 transitive": "prod ^1.0.0 ~npm~transitive@1.0.0"
                }
            }"#,
        )
        .unwrap();

        let root_package_json =
            PackageJson::load(&repo_root.join_component("package.json")).unwrap();
        let packages = external_packages(
            &repo_root,
            &JsPackageManager::vlt(),
            &root_package_json,
            &lockfile,
            &RepoFiles::new(),
        )
        .unwrap();
        let keys: Vec<&str> = packages.iter().map(|pkg| pkg.key.as_str()).collect();
        assert_eq!(keys, vec!["~npm~lib@9.0.0", "~npm~transitive@1.0.0"]);
    }
}
