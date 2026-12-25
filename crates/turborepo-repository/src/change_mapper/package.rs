use globwalk::WalkError;
use thiserror::Error;
use turbopath::{AnchoredSystemPath, AnchoredSystemPathBuf};

use crate::{
    change_mapper::{AllPackageChangeReason, PackageInclusionReason},
    global_deps::GlobalDepsMatcher,
    package_graph::{PackageGraph, PackageName, PackageTaskContextKind, WorkspacePackage},
};

pub enum PackageMapping {
    /// We've hit a global file, so all packages have changed
    All(AllPackageChangeReason),
    /// This change is meaningless, no packages have changed
    None,
    /// This change has affected one or more packages.
    Packages(Vec<(WorkspacePackage, PackageInclusionReason)>),
}

/// Maps a single file change to its affected packages (`Packages`), none of the
/// packages (`None`), or all of the packages (`All`).
pub trait PackageChangeMapper {
    fn detect_package(&self, file: &AnchoredSystemPath) -> PackageMapping;
}

impl<L, R> PackageChangeMapper for either::Either<L, R>
where
    L: PackageChangeMapper,
    R: PackageChangeMapper,
{
    fn detect_package(&self, file: &AnchoredSystemPath) -> PackageMapping {
        match self {
            either::Either::Left(l) => l.detect_package(file),
            either::Either::Right(r) => r.detect_package(file),
        }
    }
}

/// Detects package by checking if the file is inside the package.
///
/// Does *not* use the `globalDependencies` in turbo.json.
/// Since we don't have these dependencies, any file that is
/// not in any package will automatically invalidate all
/// packages. This is fine for builds, but less fine
/// for situations like watch mode.
pub struct DefaultPackageChangeMapper {
    /// Deepest-package index: package directory → all owning package names.
    /// Built once per mapper so a lookup walks the file's ancestors rather
    /// than scanning every package. Co-located owners are sorted by name for
    /// deterministic iteration, not to choose one owner over another.
    package_dirs: std::collections::HashMap<AnchoredSystemPathBuf, Vec<PackageName>>,
}

impl DefaultPackageChangeMapper {
    pub fn new(pkg_dep_graph: &PackageGraph) -> Self {
        let mut package_dirs = std::collections::HashMap::new();
        for context in pkg_dep_graph.package_task_contexts() {
            if context.kind() != PackageTaskContextKind::Package {
                continue;
            }
            let package_path = context.directory();
            // A package whose directory is the repo root would vacuously
            // match every file. Only the Root package may claim root-level
            // files, via the fallback.
            if package_path.components().next().is_none() {
                continue;
            }
            package_dirs
                .entry(package_path.to_owned())
                .or_insert_with(Vec::new)
                .push(context.package().clone());
        }
        for names in package_dirs.values_mut() {
            names.sort();
        }

        Self { package_dirs }
    }
}

impl PackageChangeMapper for DefaultPackageChangeMapper {
    fn detect_package(&self, file: &AnchoredSystemPath) -> PackageMapping {
        // Walk the file path and its ancestors deepest-first; the first
        // indexed directory is the deepest package containing the file.
        // Including the path itself preserves matching when the changed path
        // *is* a package directory. All owners at the first matching directory
        // are affected; shallower packages must not claim the same change.
        for ancestor in file.ancestors() {
            if let Some(names) = self.package_dirs.get(ancestor) {
                return PackageMapping::Packages(
                    names
                        .iter()
                        .map(|name| {
                            (
                                WorkspacePackage {
                                    name: name.clone(),
                                    path: ancestor.to_owned(),
                                },
                                PackageInclusionReason::FileChanged {
                                    file: file.to_owned(),
                                },
                            )
                        })
                        .collect(),
                );
            }
        }

        PackageMapping::All(AllPackageChangeReason::GlobalDepsChanged {
            file: file.to_owned(),
        })
    }
}

pub struct DefaultPackageChangeMapperWithLockfile {
    base: DefaultPackageChangeMapper,
    resolution_files: std::collections::HashSet<AnchoredSystemPathBuf>,
}

impl DefaultPackageChangeMapperWithLockfile {
    pub fn new(pkg_dep_graph: &PackageGraph) -> Self {
        // Only intercept resolution files that this graph can actually diff.
        // Native resolution files without a registered `ResolutionDiff` (such
        // as Go's `go.sum` or `uv.toml`) keep their normal package-ownership
        // mapping so an uncompared file never loses its owning-package seed;
        // the domain-without-comparison rule then selects every package that
        // domain owns.
        let resolution_files = pkg_dep_graph
            .resolution_files()
            .iter()
            .filter(|file| pkg_dep_graph.compares_resolution_file(file))
            .map(|file| file.path().to_owned())
            .collect();
        Self {
            base: DefaultPackageChangeMapper::new(pkg_dep_graph),
            resolution_files,
        }
    }
}

impl PackageChangeMapper for DefaultPackageChangeMapperWithLockfile {
    #[expect(clippy::unwrap_used, reason = "the empty root path is valid")]
    fn detect_package(&self, path: &AnchoredSystemPath) -> PackageMapping {
        // If we have a lockfile change, we consider this as a root package change,
        // since there's a chance that the root package uses a workspace package
        // dependency (this is cursed behavior but sadly possible). There's a chance
        // that we can make this more accurate by checking which package
        // manager, since not all package managers may permit root pulling from
        // workspace package dependencies
        if self.resolution_files.contains(path) {
            PackageMapping::Packages(vec![(
                WorkspacePackage {
                    name: PackageName::Root,
                    path: AnchoredSystemPathBuf::from_raw("").unwrap(),
                },
                PackageInclusionReason::ConservativeRootLockfileChanged,
            )])
        } else {
            self.base.detect_package(path)
        }
    }
}

#[derive(Error, Debug)]
pub enum Error {
    #[error(transparent)]
    InvalidFilter(#[from] WalkError),
}

/// A package detector.
///
/// It uses a global deps list to determine
/// if a file should cause all packages to be marked as changed.
/// This is less conservative than the `DefaultPackageChangeMapper`,
/// which assumes that any changed file that is not in a package
/// changes all packages. Since we have a list of global deps,
/// we can check against that and avoid invalidating in unnecessary cases.
pub struct GlobalDepsPackageChangeMapper {
    base: DefaultPackageChangeMapperWithLockfile,
    global_deps_matcher: GlobalDepsMatcher,
}

impl GlobalDepsPackageChangeMapper {
    pub fn new<'a>(
        pkg_dep_graph: &PackageGraph,
        global_deps: impl Iterator<Item = &'a str>,
    ) -> Result<Self, Error> {
        let base = DefaultPackageChangeMapperWithLockfile::new(pkg_dep_graph);
        let global_deps_matcher = GlobalDepsMatcher::new(global_deps)?;

        Ok(Self {
            base,
            global_deps_matcher,
        })
    }
}

impl PackageChangeMapper for GlobalDepsPackageChangeMapper {
    fn detect_package(&self, path: &AnchoredSystemPath) -> PackageMapping {
        // Configured global dependencies are part of every task's hash, so they
        // take precedence over package ownership and lockfile handling: a global
        // file inside a package, or a lockfile listed as global, still changes
        // every package.
        if self
            .global_deps_matcher
            .is_match(path.clean().to_unix().as_str())
        {
            return PackageMapping::All(AllPackageChangeReason::GlobalDepsChanged {
                file: path.to_owned(),
            });
        }

        match self.base.detect_package(path) {
            // `DefaultPackageChangeMapper` treats every file outside a package as
            // global. The path is not in globalDeps, so attribute it to the root.
            PackageMapping::All(_) => PackageMapping::Packages(vec![(
                WorkspacePackage::root(),
                PackageInclusionReason::FileChanged {
                    file: path.to_owned(),
                },
            )]),
            result => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;
    use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf};

    use super::{
        DefaultPackageChangeMapper, GlobalDepsPackageChangeMapper, PackageChangeMapper,
        PackageMapping,
    };
    use crate::{
        change_mapper::{
            AllPackageChangeReason, ChangeMapper, LockfileContents, PackageChanges,
            PackageInclusionReason,
        },
        discovery::{self, PackageDiscovery},
        package_graph::{PackageGraphBuilder, WorkspacePackage},
        package_json::PackageJson,
        package_manager::PackageManager,
    };

    #[allow(dead_code)]
    pub struct MockDiscovery;

    impl PackageDiscovery for MockDiscovery {
        async fn discover_packages(
            &self,
        ) -> Result<discovery::DiscoveryResponse, discovery::Error> {
            Ok(discovery::DiscoveryResponse {
                package_manager: PackageManager::Npm,
                workspaces: vec![],
            })
        }

        async fn discover_packages_blocking(
            &self,
        ) -> Result<discovery::DiscoveryResponse, discovery::Error> {
            self.discover_packages().await
        }
    }

    #[tokio::test]
    async fn nested_package_owns_its_files() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let parent_manifest = root.join_components(&["packages", "parent", "package.json"]);
        let child_manifest = root.join_components(&["packages", "parent", "child", "package.json"]);
        parent_manifest.ensure_dir()?;
        parent_manifest.create_with_contents(r#"{"name":"parent"}"#)?;
        child_manifest.ensure_dir()?;
        child_manifest.create_with_contents(r#"{"name":"child"}"#)?;

        struct NestedDiscovery {
            parent_manifest: AbsoluteSystemPathBuf,
            child_manifest: AbsoluteSystemPathBuf,
        }
        impl PackageDiscovery for NestedDiscovery {
            async fn discover_packages(
                &self,
            ) -> Result<discovery::DiscoveryResponse, discovery::Error> {
                Ok(discovery::DiscoveryResponse {
                    package_manager: PackageManager::Npm,
                    // Parent first reproduces the observation order that used
                    // to make it incorrectly claim the child's files.
                    workspaces: vec![
                        discovery::WorkspaceData::new(self.parent_manifest.clone(), None)?,
                        discovery::WorkspaceData::new(self.child_manifest.clone(), None)?,
                    ],
                })
            }

            async fn discover_packages_blocking(
                &self,
            ) -> Result<discovery::DiscoveryResponse, discovery::Error> {
                self.discover_packages().await
            }
        }

        let graph = PackageGraphBuilder::new(root, PackageJson::default())
            .with_package_discovery(NestedDiscovery {
                parent_manifest,
                child_manifest,
            })
            .build()
            .await?;
        let file = AnchoredSystemPathBuf::from_raw(
            ["packages", "parent", "child", "src", "index.ts"].join(std::path::MAIN_SEPARATOR_STR),
        )?;

        let PackageMapping::Packages(packages) =
            DefaultPackageChangeMapper::new(&graph).detect_package(&file)
        else {
            panic!("expected a package mapping");
        };
        let [(package, _)] = packages.as_slice() else {
            panic!("expected only the child package");
        };
        assert_eq!(package.name.as_ref(), "child");
        assert_eq!(package.path.to_unix().as_str(), "packages/parent/child");

        Ok(())
    }

    /// A package whose directory is the repository root must never claim
    /// files during change mapping: the component-zip membership check is
    /// vacuously true for a zero-component package path, so such a package
    /// would nondeterministically steal every changed file from the real
    /// packages (package iteration order picks the winner). Only the Root
    /// package may claim root-level files, via the fallback.
    #[tokio::test]
    async fn root_directory_package_does_not_claim_files() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;

        let write = |rel: &[&str], contents: &str| -> Result<(), anyhow::Error> {
            let path = root.join_components(rel);
            path.ensure_dir()?;
            path.create_with_contents(contents)?;
            Ok(())
        };
        write(&["package.json"], r#"{"name": "rooted-pkg"}"#)?;
        write(
            &["packages", "lib-a", "package.json"],
            r#"{"name": "lib-a"}"#,
        )?;

        struct RootedDiscovery {
            root: AbsoluteSystemPathBuf,
        }
        impl PackageDiscovery for RootedDiscovery {
            async fn discover_packages(
                &self,
            ) -> Result<discovery::DiscoveryResponse, discovery::Error> {
                Ok(discovery::DiscoveryResponse {
                    package_manager: PackageManager::Npm,
                    workspaces: vec![
                        discovery::WorkspaceData::new(
                            self.root.join_component("package.json"),
                            None,
                        )?,
                        discovery::WorkspaceData::new(
                            self.root
                                .join_components(&["packages", "lib-a", "package.json"]),
                            None,
                        )?,
                    ],
                })
            }

            async fn discover_packages_blocking(
                &self,
            ) -> Result<discovery::DiscoveryResponse, discovery::Error> {
                self.discover_packages().await
            }
        }

        let pkg_graph = PackageGraphBuilder::new(root, PackageJson::default())
            .with_package_discovery(RootedDiscovery {
                root: root.to_owned(),
            })
            .build()
            .await?;

        let detector = GlobalDepsPackageChangeMapper::new(&pkg_graph, std::iter::empty::<&str>())?;
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], detector);

        // A change in a real package maps to that package alone.
        let result = change_mapper.changed_packages(
            [AnchoredSystemPathBuf::from_raw(
                ["packages", "lib-a", "index.js"].join(std::path::MAIN_SEPARATOR_STR),
            )?]
            .into_iter()
            .collect(),
            LockfileContents::Unchanged,
        )?;
        let PackageChanges::Some(packages) = result else {
            panic!("expected Some, got {result:?}");
        };
        let names: Vec<&str> = packages.keys().map(|p| p.name.as_ref()).collect();
        assert_eq!(names, vec!["lib-a"]);

        // A root-level file falls through to the root fallback; it must not
        // be attributed to the root-directory package.
        let result = change_mapper.changed_packages(
            [AnchoredSystemPathBuf::from_raw("README.md")?]
                .into_iter()
                .collect(),
            LockfileContents::Unchanged,
        )?;
        let PackageChanges::Some(packages) = result else {
            panic!("expected Some, got {result:?}");
        };
        assert!(
            packages.keys().all(|p| p.name.as_ref() != "rooted-pkg"),
            "root-level files must not map to a root-directory package, got {packages:?}"
        );

        Ok(())
    }

    async fn colocated_graph(
        root: &AbsoluteSystemPath,
        javascript_name: &str,
        native_packages: &[(crate::toolchain::ToolchainId, &str)],
        root_package_json: PackageJson,
    ) -> Result<crate::package_graph::PackageGraph, anyhow::Error> {
        use std::sync::Arc;

        use crate::toolchain::{
            DiscoverPackagesFuture, DiscoveredPackage, DiscoveredPackages, RepositoryContributor,
            ToolchainId, WorkspaceRoot,
        };

        struct SharedDirContributor {
            root: AbsoluteSystemPathBuf,
            id: ToolchainId,
            manifest: String,
        }
        impl RepositoryContributor for SharedDirContributor {
            fn id(&self) -> ToolchainId {
                self.id.clone()
            }
            fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
                Box::pin(async move {
                    Ok(DiscoveredPackages::new(
                        vec![
                            DiscoveredPackage::package(
                                Some(self.id.to_string()),
                                self.root
                                    .join_components(&["packages", "shared", &self.manifest]),
                            ),
                            DiscoveredPackage::package(
                                Some(format!("child-{}", self.id)),
                                self.root.join_components(&[
                                    "packages",
                                    "shared",
                                    "child",
                                    &self.manifest,
                                ]),
                            ),
                        ],
                        vec![WorkspaceRoot::new(self.id.as_str(), self.root.clone())],
                    ))
                })
            }
            fn discover_package_scopes(&self) -> crate::toolchain::DiscoverPackageScopesFuture<'_> {
                Box::pin(async move {
                    let output = self.discover_packages().await?;
                    Ok(
                        crate::toolchain::DiscoveredPackageScopes::from_full_observation(
                            output.packages(),
                            output.workspace_roots(),
                        ),
                    )
                })
            }
        }

        let mut manifests = std::collections::HashMap::new();
        for (directory, name) in [
            (vec!["packages"], "parent"),
            (vec!["packages", "shared"], javascript_name),
            (vec!["packages", "shared", "child"], "child-js"),
            (vec!["packages", "unrelated"], "unrelated"),
        ] {
            let path = root
                .join_components(&directory)
                .join_component("package.json");
            path.ensure_dir()?;
            path.create_with_contents(format!(r#"{{"name":"{name}"}}"#))?;
            manifests.insert(path.clone(), PackageJson::load(&path)?);
        }
        let mut builder = PackageGraphBuilder::new(root, root_package_json)
            .with_package_discovery(MockDiscovery)
            .with_package_jsons(Some(manifests));
        for (id, manifest) in native_packages {
            builder = builder.with_contributor(Arc::new(SharedDirContributor {
                root: root.to_owned(),
                id: id.clone(),
                manifest: manifest.to_string(),
            }));
        }
        Ok(builder.build().await?)
    }

    #[tokio::test]
    async fn colocated_packages_all_own_changed_files() -> Result<(), anyhow::Error> {
        use crate::toolchain::ToolchainId;

        let go = (ToolchainId::GO, "go.mod");
        let rust = (ToolchainId::RUST, "Cargo.toml");
        for native in [
            vec![go.clone()],
            vec![go.clone(), rust.clone()],
            vec![rust, go],
        ] {
            for javascript_name in ["aaa-js", "zzz-js"] {
                let repo_root = tempdir()?;
                let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;
                let graph =
                    colocated_graph(root, javascript_name, &native, PackageJson::default()).await?;
                let detector =
                    GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>())?;
                let mapper = ChangeMapper::new(&graph, vec![], detector);
                for relative in [
                    "src/index.ts",
                    "src/lib.go",
                    "src/lib.rs",
                    "deleted.txt",
                    "",
                ] {
                    let directory = AnchoredSystemPathBuf::from_raw(
                        ["packages", "shared"].join(std::path::MAIN_SEPARATOR_STR),
                    )?;
                    let file = directory.join(&AnchoredSystemPathBuf::from_raw(
                        relative.replace('/', std::path::MAIN_SEPARATOR_STR),
                    )?);
                    let result = mapper
                        .changed_packages([file.clone()].into(), LockfileContents::Unchanged)?;
                    let PackageChanges::Some(packages) = result else {
                        panic!("expected directly changed packages, got {result:?}");
                    };
                    let expected = std::iter::once(javascript_name.to_string())
                        .chain(native.iter().map(|(id, _)| id.to_string()))
                        .collect::<std::collections::BTreeSet<_>>();
                    assert_eq!(
                        packages
                            .keys()
                            .map(|pkg| pkg.name.to_string())
                            .collect::<std::collections::BTreeSet<_>>(),
                        expected
                    );
                    for (package, reason) in packages {
                        assert_eq!(package.path, directory);
                        assert_eq!(
                            reason,
                            PackageInclusionReason::FileChanged { file: file.clone() }
                        );
                    }
                }
                // Co-location does not let parents claim a deeper package's files.
                let file = AnchoredSystemPathBuf::from_raw("packages/shared/child/src/file.txt")?;
                let PackageChanges::Some(packages) =
                    mapper.changed_packages([file].into(), LockfileContents::Unchanged)?
                else {
                    panic!("expected nested packages");
                };
                let expected = std::iter::once("child-js".to_string())
                    .chain(native.iter().map(|(id, _)| format!("child-{id}")))
                    .collect::<std::collections::BTreeSet<_>>();
                assert_eq!(
                    packages
                        .keys()
                        .map(|pkg| pkg.name.to_string())
                        .collect::<std::collections::BTreeSet<_>>(),
                    expected
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn colocated_root_dependency_invalidates_only_javascript_packages()
    -> Result<(), anyhow::Error> {
        use crate::{package_graph::PackageName, toolchain::ToolchainId};

        let repo_root = tempdir()?;
        let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let root_package_json = || PackageJson {
            dependencies: Some([("aaa-js".to_string(), "*".to_string())].into()),
            ..Default::default()
        };
        let file = AnchoredSystemPathBuf::from_raw("packages/shared/src/file.txt")?;
        let root_dependency_changed = PackageInclusionReason::RootInternalDepChanged {
            root_internal_dep: PackageName::from("aaa-js"),
        };

        let graph = colocated_graph(
            root,
            "aaa-js",
            &[
                (ToolchainId::GO, "go.mod"),
                (ToolchainId::RUST, "Cargo.toml"),
            ],
            root_package_json(),
        )
        .await?;
        let mapper = ChangeMapper::new(&graph, vec![], DefaultPackageChangeMapper::new(&graph));
        let PackageChanges::Some(packages) =
            mapper.changed_packages([file.clone()].into(), LockfileContents::Unchanged)?
        else {
            panic!("a mixed repository must not invalidate every package");
        };
        let reasons = packages
            .into_iter()
            .map(|(package, reason)| (package.name.to_string(), reason))
            .collect::<std::collections::BTreeMap<_, _>>();
        let file_changed = PackageInclusionReason::FileChanged { file: file.clone() };
        assert_eq!(
            reasons,
            std::collections::BTreeMap::from([
                ("//".to_string(), root_dependency_changed.clone()),
                ("aaa-js".to_string(), root_dependency_changed.clone()),
                ("child-js".to_string(), root_dependency_changed.clone()),
                ("parent".to_string(), root_dependency_changed.clone()),
                ("unrelated".to_string(), root_dependency_changed.clone()),
                ("go".to_string(), file_changed.clone()),
                ("rust".to_string(), file_changed),
            ])
        );

        let repo_root = tempdir()?;
        let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let graph = colocated_graph(root, "aaa-js", &[], root_package_json()).await?;
        let mapper = ChangeMapper::new(&graph, vec![], DefaultPackageChangeMapper::new(&graph));
        assert_eq!(
            mapper.changed_packages([file].into(), LockfileContents::Unchanged)?,
            PackageChanges::All(AllPackageChangeReason::RootInternalDepChanged {
                root_internal_dep: PackageName::from("aaa-js")
            }),
            "a JavaScript-only repository keeps the all-packages reason"
        );
        Ok(())
    }

    /// A changed path that *is* a package directory must still map to that
    /// package (directory-level change events rely on this).
    #[tokio::test]
    async fn package_directory_path_maps_to_package() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let manifest = root.join_components(&["packages", "lib-a", "package.json"]);
        manifest.ensure_dir()?;
        manifest.create_with_contents(r#"{"name":"lib-a"}"#)?;

        let graph = PackageGraphBuilder::new(root, PackageJson::default())
            .with_package_discovery({
                struct D(AbsoluteSystemPathBuf);
                impl PackageDiscovery for D {
                    async fn discover_packages(
                        &self,
                    ) -> Result<discovery::DiscoveryResponse, discovery::Error>
                    {
                        Ok(discovery::DiscoveryResponse {
                            package_manager: PackageManager::Npm,
                            workspaces: vec![discovery::WorkspaceData::new(self.0.clone(), None)?],
                        })
                    }
                    async fn discover_packages_blocking(
                        &self,
                    ) -> Result<discovery::DiscoveryResponse, discovery::Error>
                    {
                        self.discover_packages().await
                    }
                }
                D(manifest)
            })
            .build()
            .await?;

        let dir_path = AnchoredSystemPathBuf::from_raw(
            ["packages", "lib-a"].join(std::path::MAIN_SEPARATOR_STR),
        )?;
        let PackageMapping::Packages(packages) =
            DefaultPackageChangeMapper::new(&graph).detect_package(&dir_path)
        else {
            panic!("expected a package mapping for the package directory itself");
        };
        let [(package, _)] = packages.as_slice() else {
            panic!("expected only lib-a");
        };
        assert_eq!(package.name.as_ref(), "lib-a");

        Ok(())
    }

    #[tokio::test]
    async fn test_different_package_detectors() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let root_package_json = PackageJson::default();

        let pkg_graph = PackageGraphBuilder::new(
            AbsoluteSystemPath::from_std_path(repo_root.path())?,
            root_package_json,
        )
        .with_package_discovery(MockDiscovery)
        .build()
        .await?;

        let default_package_detector = DefaultPackageChangeMapper::new(&pkg_graph);
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], default_package_detector);

        let package_changes = change_mapper.changed_packages(
            [AnchoredSystemPathBuf::from_raw("README.md")?]
                .into_iter()
                .collect(),
            LockfileContents::Unchanged,
        )?;

        // We should return All because we don't have global deps and
        // therefore must be conservative about changes
        assert_eq!(
            package_changes,
            PackageChanges::All(AllPackageChangeReason::GlobalDepsChanged {
                file: AnchoredSystemPathBuf::from_raw("README.md")?,
            })
        );

        let turbo_package_detector =
            GlobalDepsPackageChangeMapper::new(&pkg_graph, std::iter::empty::<&str>())?;
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], turbo_package_detector);

        let package_changes = change_mapper.changed_packages(
            [AnchoredSystemPathBuf::from_raw("README.md")?]
                .into_iter()
                .collect(),
            LockfileContents::Unchanged,
        )?;

        // We only get a root workspace change since we have global deps specified and
        // README.md is not one of them
        assert_eq!(
            package_changes,
            PackageChanges::Some(
                [(
                    WorkspacePackage::root(),
                    PackageInclusionReason::FileChanged {
                        file: AnchoredSystemPathBuf::from_raw("README.md")?,
                    }
                )]
                .into_iter()
                .collect()
            )
        );

        Ok(())
    }

    #[tokio::test]
    async fn root_package_json_not_global_with_global_deps_mapper() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let pkg_graph = PackageGraphBuilder::new(
            AbsoluteSystemPath::from_std_path(repo_root.path())?,
            PackageJson::default(),
        )
        .with_package_discovery(MockDiscovery)
        .build()
        .await?;

        let detector = GlobalDepsPackageChangeMapper::new(&pkg_graph, std::iter::empty::<&str>())?;
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], detector);

        // root package.json is not in the global hash when a lockfile exists,
        // so it should only affect the root workspace — not all packages.
        let result = change_mapper.changed_packages(
            [AnchoredSystemPathBuf::from_raw("package.json")?]
                .into_iter()
                .collect(),
            LockfileContents::Unchanged,
        )?;

        assert_eq!(
            result,
            PackageChanges::Some(
                [(
                    WorkspacePackage::root(),
                    PackageInclusionReason::FileChanged {
                        file: AnchoredSystemPathBuf::from_raw("package.json")?,
                    }
                )]
                .into_iter()
                .collect()
            )
        );

        Ok(())
    }

    #[tokio::test]
    async fn turbo_json_still_global() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let pkg_graph = PackageGraphBuilder::new(
            AbsoluteSystemPath::from_std_path(repo_root.path())?,
            PackageJson::default(),
        )
        .with_package_discovery(MockDiscovery)
        .build()
        .await?;

        let detector = GlobalDepsPackageChangeMapper::new(&pkg_graph, std::iter::empty::<&str>())?;
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], detector);

        // turbo.json task definitions are part of every task hash,
        // so it must remain a global trigger.
        let result = change_mapper.changed_packages(
            [AnchoredSystemPathBuf::from_raw("turbo.json")?]
                .into_iter()
                .collect(),
            LockfileContents::Unchanged,
        )?;

        assert_eq!(
            result,
            PackageChanges::All(AllPackageChangeReason::DefaultGlobalFileChanged {
                file: AnchoredSystemPathBuf::from_raw("turbo.json")?,
            })
        );

        Ok(())
    }

    #[tokio::test]
    async fn root_gitattributes_is_global() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let pkg_graph = PackageGraphBuilder::new(
            AbsoluteSystemPath::from_std_path(repo_root.path())?,
            PackageJson::default(),
        )
        .with_package_discovery(MockDiscovery)
        .build()
        .await?;

        let detector = GlobalDepsPackageChangeMapper::new(&pkg_graph, std::iter::empty::<&str>())?;
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], detector);

        let result = change_mapper.changed_packages(
            [AnchoredSystemPathBuf::from_raw(".gitattributes")?]
                .into_iter()
                .collect(),
            LockfileContents::Unchanged,
        )?;

        assert_eq!(
            result,
            PackageChanges::All(AllPackageChangeReason::DefaultGlobalFileChanged {
                file: AnchoredSystemPathBuf::from_raw(".gitattributes")?,
            })
        );

        Ok(())
    }

    #[tokio::test]
    async fn negated_global_deps_do_not_affect_all_packages() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let pkg_graph = PackageGraphBuilder::new(
            AbsoluteSystemPath::from_std_path(repo_root.path())?,
            PackageJson::default(),
        )
        .with_package_discovery(MockDiscovery)
        .build()
        .await?;

        let detector =
            GlobalDepsPackageChangeMapper::new(&pkg_graph, ["ci/**", "!ci/test/**"].into_iter())?;
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], detector);

        for (file, expected) in [
            ("ci/test/plan.test.ts", false),
            ("ci/plan.ts", true),
            ("docs/notes.md", false),
        ] {
            let result = change_mapper.changed_packages(
                [AnchoredSystemPathBuf::from_raw(file)?]
                    .into_iter()
                    .collect(),
                LockfileContents::Unchanged,
            )?;
            assert_eq!(matches!(result, PackageChanges::All(_)), expected, "{file}");
        }

        Ok(())
    }

    #[tokio::test]
    async fn package_json_in_global_deps_triggers_all() -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let pkg_graph = PackageGraphBuilder::new(
            AbsoluteSystemPath::from_std_path(repo_root.path())?,
            PackageJson::default(),
        )
        .with_package_discovery(MockDiscovery)
        .build()
        .await?;

        // Users can opt-in to the old behavior via globalDependencies.
        let detector =
            GlobalDepsPackageChangeMapper::new(&pkg_graph, ["package.json"].into_iter())?;
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], detector);

        let result = change_mapper.changed_packages(
            [AnchoredSystemPathBuf::from_raw("package.json")?]
                .into_iter()
                .collect(),
            LockfileContents::Unchanged,
        )?;

        assert_eq!(
            result,
            PackageChanges::All(AllPackageChangeReason::GlobalDepsChanged {
                file: AnchoredSystemPathBuf::from_raw("package.json")?,
            })
        );

        Ok(())
    }

    /// Configured global dependencies are part of every task hash, so they must
    /// invalidate every package even when the file is a lockfile or lives
    /// inside a package.
    #[tokio::test]
    async fn global_deps_take_precedence_over_lockfile_and_package_owner()
    -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let root = AbsoluteSystemPath::from_std_path(repo_root.path())?;
        let manifest = root.join_components(&["packages", "a", "package.json"]);
        manifest.ensure_dir()?;
        manifest.create_with_contents(r#"{"name":"a"}"#)?;

        struct D(AbsoluteSystemPathBuf);
        impl PackageDiscovery for D {
            async fn discover_packages(
                &self,
            ) -> Result<discovery::DiscoveryResponse, discovery::Error> {
                Ok(discovery::DiscoveryResponse {
                    package_manager: PackageManager::Npm,
                    workspaces: vec![discovery::WorkspaceData::new(self.0.clone(), None)?],
                })
            }
            async fn discover_packages_blocking(
                &self,
            ) -> Result<discovery::DiscoveryResponse, discovery::Error> {
                self.discover_packages().await
            }
        }
        let pkg_graph = PackageGraphBuilder::new(root, PackageJson::default())
            .with_package_discovery(D(manifest))
            .build()
            .await?;

        let shared = ["packages", "a", "shared.json"].join(std::path::MAIN_SEPARATOR_STR);
        let detector = GlobalDepsPackageChangeMapper::new(
            &pkg_graph,
            ["package-lock.json", "packages/a/shared.json"].into_iter(),
        )?;
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], detector);

        for file in ["package-lock.json", shared.as_str()] {
            let file = AnchoredSystemPathBuf::from_raw(file)?;
            let result = change_mapper
                .changed_packages([file.clone()].into(), LockfileContents::Unchanged)?;
            assert_eq!(
                result,
                PackageChanges::All(AllPackageChangeReason::GlobalDepsChanged { file })
            );
        }

        // A non-global file in the same package stays scoped to it.
        let other = AnchoredSystemPathBuf::from_raw(
            ["packages", "a", "index.js"].join(std::path::MAIN_SEPARATOR_STR),
        )?;
        let PackageChanges::Some(packages) =
            change_mapper.changed_packages([other].into(), LockfileContents::Unchanged)?
        else {
            panic!("expected a scoped change");
        };
        let names: Vec<&str> = packages.keys().map(|p| p.name.as_ref()).collect();
        assert_eq!(names, vec!["a"]);

        Ok(())
    }

    #[tokio::test]
    async fn resolution_files_drive_lockfile_change_mapper_across_ecosystems()
    -> Result<(), anyhow::Error> {
        let repo_root = tempdir()?;
        let canonical = dunce::canonicalize(repo_root.path())?;
        let root = AbsoluteSystemPath::from_std_path(&canonical)?;

        let write = |rel: &[&str], contents: &str| -> Result<(), anyhow::Error> {
            let path = root.join_components(rel);
            path.ensure_dir()?;
            path.create_with_contents(contents)?;
            Ok(())
        };
        write(
            &["package.json"],
            r#"{"name":"root","private":true,"packageManager":"npm@10.5.0","workspaces":["packages/*"]}"#,
        )?;
        write(&["packages", "a", "package.json"], r#"{"name":"a"}"#)?;
        write(
            &["Cargo.toml"],
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \
             \"2\"\n\n[workspace.metadata]\nname = \"acme\"\n",
        )?;
        write(
            &["crates", "app", "Cargo.toml"],
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )?;
        write(&["crates", "app", "src", "lib.rs"], "")?;
        write(
            &["Cargo.lock"],
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n",
        )?;

        let graph = PackageGraphBuilder::new(
            root,
            PackageJson::load(&root.join_component("package.json"))?,
        )
        .with_contributor(
            crate::cargo::CargoContributor::new_without_external_dependencies(root.to_owned()),
        )
        .with_resolution_diff(std::sync::Arc::new(crate::cargo::CargoResolutionDiff))
        .build()
        .await?;

        assert_eq!(
            graph
                .resolution_files()
                .iter()
                .map(|file| (file.path().to_unix().to_string(), file.domain().as_str()))
                .collect::<Vec<_>>(),
            vec![
                (
                    "package-lock.json".to_string(),
                    crate::package_graph::javascript::RESOLUTION_DOMAIN.as_str(),
                ),
                (
                    "Cargo.lock".to_string(),
                    crate::cargo::RESOLUTION_DOMAIN.as_str(),
                ),
            ]
        );

        let lockfile_mapper = super::DefaultPackageChangeMapperWithLockfile::new(&graph);
        let global_mapper = GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>())?;

        // Active resolution files from every ecosystem share the same conservative
        // root lockfile mapping instead of falling through to a global change or
        // plain root FileChanged.
        for file in ["package-lock.json", "Cargo.lock"] {
            let path = AnchoredSystemPathBuf::from_raw(file)?;
            let expected = vec![(
                WorkspacePackage::root(),
                PackageInclusionReason::ConservativeRootLockfileChanged,
            )];
            let PackageMapping::Packages(direct) = lockfile_mapper.detect_package(&path) else {
                panic!("{file} must map to conservative root lockfile change");
            };
            assert_eq!(direct, expected, "direct lockfile mapper for {file}");
            let PackageMapping::Packages(with_global) = global_mapper.detect_package(&path) else {
                panic!("{file} must stay scoped under global deps mapper");
            };
            assert_eq!(with_global, expected, "global deps mapper for {file}");
        }

        // An inactive JavaScript lockfile name is not a resolution file of this
        // npm repository, so it is treated as an ordinary root-level file.
        let inactive = AnchoredSystemPathBuf::from_raw("yarn.lock")?;
        assert!(matches!(
            lockfile_mapper.detect_package(&inactive),
            PackageMapping::All(AllPackageChangeReason::GlobalDepsChanged { ref file })
                if file == &inactive
        ));
        let PackageMapping::Packages(inactive_global) = global_mapper.detect_package(&inactive)
        else {
            panic!("inactive lockfile must map to root FileChanged under global deps mapper");
        };
        assert_eq!(
            inactive_global,
            vec![(
                WorkspacePackage::root(),
                PackageInclusionReason::FileChanged { file: inactive },
            )]
        );

        // Explicit globalDependencies still take precedence over native lockfiles.
        let global_cargo = GlobalDepsPackageChangeMapper::new(&graph, ["Cargo.lock"].into_iter())?;
        let cargo_lock = AnchoredSystemPathBuf::from_raw("Cargo.lock")?;
        assert!(matches!(
            global_cargo.detect_package(&cargo_lock),
            PackageMapping::All(AllPackageChangeReason::GlobalDepsChanged { ref file })
                if file == &cargo_lock
        ));

        Ok(())
    }

    /// The written rule: a native resolution file without a registered
    /// `ResolutionDiff` (such as a Go module's `go.sum`) selects every package
    /// its resolution domain owns instead of falling through to another
    /// ecosystem's comparison or keeping only its owning-package seed.
    #[tokio::test]
    async fn uncompared_native_resolution_file_selects_all_domain_packages()
    -> Result<(), anyhow::Error> {
        use std::{collections::HashSet, sync::Arc};

        use crate::{
            change_knowledge::ChangeObservation,
            change_mapper::ChangedResolutionFile,
            external_resolution::{
                ExternalPackageIdentity, ExternalResolutionData, ExternalResolutionDomain,
                PackageResolution, ResolutionCompleteness,
            },
            relationships::{DependencyKind, Relationship},
            toolchain::{
                DiscoverPackageScopesFuture, DiscoverPackagesFuture, DiscoveredPackage,
                DiscoveredPackageScopes, DiscoveredPackages, RepositoryContributor, ToolchainId,
                WorkspaceRoot,
            },
        };

        struct GoWithoutDiffContributor {
            root: AbsoluteSystemPathBuf,
        }
        impl RepositoryContributor for GoWithoutDiffContributor {
            fn id(&self) -> ToolchainId {
                ToolchainId::GO
            }
            fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
                Box::pin(async move {
                    let api = DiscoveredPackage::package(
                        Some("api".to_string()),
                        self.root.join_components(&["packages", "api", "go.mod"]),
                    );
                    let consumer = DiscoveredPackage::package(
                        Some("consumer".to_string()),
                        self.root
                            .join_components(&["packages", "consumer", "go.mod"]),
                    )
                    .with_native_relationships(vec![Relationship::internal(
                        "api",
                        DependencyKind::Production,
                    )]);
                    let independent = DiscoveredPackage::package(
                        Some("independent".to_string()),
                        self.root
                            .join_components(&["packages", "independent", "go.mod"]),
                    );
                    let members = ["api", "consumer", "independent"];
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
                        crate::go::RESOLUTION_DOMAIN.clone(),
                        ToolchainId::GO,
                        AnchoredSystemPathBuf::default(),
                        members.map(String::from),
                        [AnchoredSystemPathBuf::from_raw("go.work.sum")
                            .map_err(|error| crate::toolchain::Error::Failed(Box::new(error)))?],
                        ExternalResolutionData::Resolved {
                            completeness: ResolutionCompleteness::Complete,
                            packages,
                        },
                    );
                    Ok(DiscoveredPackages::new(
                        vec![api, consumer, independent],
                        vec![WorkspaceRoot::new("go", self.root.clone())],
                    )
                    .with_external_resolution(resolution)
                    .with_change_observation(
                        ChangeObservation::new()
                            .with_resolution_file(
                                "go.work.sum",
                                crate::go::RESOLUTION_DOMAIN.clone(),
                            )
                            .with_resolution_file(
                                "packages/api/go.sum",
                                crate::go::RESOLUTION_DOMAIN.clone(),
                            ),
                    ))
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

        let repo_root = tempdir()?;
        let canonical = dunce::canonicalize(repo_root.path())?;
        let root = AbsoluteSystemPath::from_std_path(&canonical)?;
        let write = |rel: &[&str], contents: &str| -> Result<(), anyhow::Error> {
            let path = root.join_components(rel);
            path.ensure_dir()?;
            path.create_with_contents(contents)?;
            Ok(())
        };
        write(
            &["package.json"],
            r#"{"name":"root","private":true,"packageManager":"yarn@1.22.22","workspaces":["packages/*"]}"#,
        )?;
        write(&["yarn.lock"], "")?;
        write(&["packages", "web", "package.json"], r#"{"name":"web"}"#)?;
        write(&["packages", "api", "go.mod"], "module example.com/api\n")?;
        write(
            &["packages", "api", "go.sum"],
            "example.com/dep v1.0.0 h1:abc=\n",
        )?;
        write(
            &["packages", "consumer", "go.mod"],
            "module example.com/consumer\n",
        )?;
        write(
            &["packages", "independent", "go.mod"],
            "module example.com/independent\n",
        )?;

        let graph = PackageGraphBuilder::new(
            root,
            PackageJson::load(&root.join_component("package.json"))?,
        )
        .with_contributor(Arc::new(GoWithoutDiffContributor {
            root: root.to_owned(),
        }))
        .build()
        .await?;

        let members: std::collections::BTreeSet<String> = graph
            .package_task_contexts()
            .map(|context| context.package().as_str().to_string())
            .collect();
        assert_eq!(
            members,
            std::collections::BTreeSet::from([
                "//".to_string(),
                "api".to_string(),
                "consumer".to_string(),
                "independent".to_string(),
                "web".to_string(),
            ])
        );
        assert!(
            graph
                .immediate_dependencies(&crate::package_graph::PackageNode::Workspace(
                    crate::package_graph::PackageName::from("consumer"),
                ))
                .unwrap()
                .contains(&crate::package_graph::PackageNode::Workspace(
                    crate::package_graph::PackageName::from("api"),
                )),
            "consumer keeps its dependency edge on api"
        );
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
                ("yarn.lock".to_string(), "javascript".to_string()),
                ("go.work.sum".to_string(), "go".to_string()),
                ("packages/api/go.sum".to_string(), "go".to_string()),
            ]
        );

        let go_sum = AnchoredSystemPathBuf::from_raw(
            ["packages", "api", "go.sum"].join(std::path::MAIN_SEPARATOR_STR),
        )?;
        let detector = GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>())?;
        let mapper = ChangeMapper::new(&graph, Vec::new(), detector);

        let result = mapper.changed_packages(
            [go_sum.clone()].into(),
            LockfileContents::Changed(vec![ChangedResolutionFile {
                path: go_sum,
                previous_contents: Vec::new(),
            }]),
        )?;
        let PackageChanges::Some(packages) = result else {
            panic!("expected scoped package changes, got {result:?}");
        };
        let names: std::collections::BTreeSet<&str> =
            packages.keys().map(|pkg| pkg.name.as_str()).collect();
        assert_eq!(
            names,
            std::collections::BTreeSet::from(["api", "consumer", "independent"]),
            "an uncompared Go resolution file selects every Go package, including unrelated ones"
        );
        for reason in packages.values() {
            assert!(
                matches!(
                    reason,
                    PackageInclusionReason::LockfileChanged { added, removed }
                        if added.is_empty() && removed.is_empty()
                ),
                "the uncompared domain attributes no external change: {reason:?}"
            );
        }

        let unchanged = mapper.changed_packages(HashSet::new(), LockfileContents::Unchanged)?;
        let PackageChanges::Some(unchanged) = unchanged else {
            panic!("an unchanged range must stay scoped");
        };
        assert!(
            unchanged.is_empty(),
            "unchanged inputs select nothing: {unchanged:?}"
        );

        let go_work_sum = AnchoredSystemPathBuf::from_raw("go.work.sum")?;
        let root_result = mapper.changed_packages(
            [go_work_sum.clone()].into(),
            LockfileContents::Changed(vec![ChangedResolutionFile {
                path: go_work_sum.clone(),
                previous_contents: Vec::new(),
            }]),
        )?;
        let PackageChanges::Some(root_packages) = root_result else {
            panic!("expected scoped package changes, got {root_result:?}");
        };
        let root_names: std::collections::BTreeSet<&str> =
            root_packages.keys().map(|pkg| pkg.name.as_str()).collect();
        assert_eq!(
            root_names,
            std::collections::BTreeSet::from(["//", "api", "consumer", "independent"]),
            "a root uncompared resolution file keeps its root seed and selects every Go package"
        );
        assert!(
            !root_names.contains("web"),
            "the JavaScript package stays unselected"
        );

        let lockfile_mapper = super::DefaultPackageChangeMapperWithLockfile::new(&graph);
        assert!(
            matches!(
                lockfile_mapper.detect_package(&go_work_sum),
                PackageMapping::All(AllPackageChangeReason::GlobalDepsChanged { ref file })
                    if file == &go_work_sum
            ),
            "uncompared root native resolution file must stay conservative in the direct lockfile \
             mapper"
        );

        Ok(())
    }
}
