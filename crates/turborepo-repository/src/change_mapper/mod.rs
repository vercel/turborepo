//! Maps changed files to changed packages in a repository.
//! Used for both `--filter` and for isolated builds.

use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
};

use globwalk::{PatternSet, WalkError};
pub use package::{
    DefaultPackageChangeMapper, DefaultPackageChangeMapperWithLockfile, Error,
    GlobalDepsPackageChangeMapper, PackageChangeMapper, PackageMapping,
};
use tracing::debug;
use turbopath::{AbsoluteSystemPath, AnchoredSystemPath, AnchoredSystemPathBuf};

use crate::package_graph::{
    ChangedPackagesError, ExternalDependencyChange, PackageGraph, PackageName,
    RelationshipProjectionError, WorkspacePackage,
};

mod package;

pub const ROOT_GITATTRIBUTES: &str = ".gitattributes";

const DEFAULT_GLOBAL_DEPS: &[&str] = &["turbo.json", "turbo.jsonc", ROOT_GITATTRIBUTES];

/// Managed toolchain resolution affects every package and task, even when
/// configured global dependency globs exclude the lockfile.
pub fn is_default_global_file(file: &str, managed_setup: bool) -> bool {
    DEFAULT_GLOBAL_DEPS.contains(&file) || (managed_setup && file == "turbo.lock")
}

// We may not be able to load the lockfile contents, but we
// still want to be able to express a generic change.
pub enum LockfileChange {
    Empty,
    ChangedPackages(HashSet<turborepo_lockfiles::Package>),
}

/// One file that can change external resolution, as it stood before the
/// change. A changed resolution file only describes what is affected once the
/// ecosystem that owns it resolves the difference.
pub struct ChangedResolutionFile {
    /// The file's repository-relative path, which selects the resolver.
    pub path: AnchoredSystemPathBuf,
    /// The file's contents at the base of the compared range.
    pub previous_contents: Vec<u8>,
}

/// This describes the state of a change to a lockfile.
pub enum LockfileContents {
    /// Changes resolved from two explicit SCM snapshots.
    Resolved(Vec<ExternalDependencyChange>),
    /// We know the lockfile did not change
    Unchanged,
    /// We know the lockfile changed but don't have the file contents of the
    /// previous lockfile (i.e. `git status`, or perhaps a lockfile that was
    /// deleted or otherwise inaccessible with the information we have)
    UnknownChange,
    /// We know these resolution files changed and have their contents before
    /// the change. Every one of them contributes affected packages.
    Changed(Vec<ChangedResolutionFile>),
}

#[derive(Debug, PartialEq, Eq, Hash, Clone)]
pub enum PackageInclusionReason {
    /// All the packages are invalidated
    All(AllPackageChangeReason),
    /// A package the root `package.json` depends on changed, and this
    /// package inherits root dependencies, so every one of its tasks changed
    RootInternalDepChanged { root_internal_dep: PackageName },
    /// Root task was run
    RootTask { task: String },
    /// We conservatively assume that the root package is changed because
    /// the lockfile changed.
    ConservativeRootLockfileChanged,
    /// The lockfile changed and caused this package to be invalidated
    LockfileChanged {
        removed: Vec<turborepo_lockfiles::Package>,
        added: Vec<turborepo_lockfiles::Package>,
    },
    /// A transitive dependency of this package changed
    DependencyChanged { dependency: PackageName },
    /// A transitive dependent of this package changed
    DependentChanged { dependent: PackageName },
    /// A file contained in this package changed
    FileChanged { file: AnchoredSystemPathBuf },
    /// The filter selected a directory which contains this package
    InFilteredDirectory { directory: AnchoredSystemPathBuf },
    /// Package is automatically included because of the filter (or lack
    /// thereof)
    IncludedByFilter { filters: Vec<String> },
}

#[derive(Debug, PartialEq, Eq, Hash, Clone)]
pub enum AllPackageChangeReason {
    GlobalDepsChanged {
        file: AnchoredSystemPathBuf,
    },
    /// A file like `package.json` or `turbo.json` changed
    DefaultGlobalFileChanged {
        file: AnchoredSystemPathBuf,
    },
    LockfileChangeDetectionFailed,
    LockfileChangedWithoutDetails,
    RootInternalDepChanged {
        root_internal_dep: PackageName,
    },
    GitRefNotFound {
        from_ref: Option<String>,
        to_ref: Option<String>,
    },
    ScmError {
        error: String,
    },
    ConservativeFallback,
}

pub fn merge_changed_packages<T: Hash + Eq>(
    changed_packages: &mut HashMap<T, PackageInclusionReason>,
    new_changes: impl IntoIterator<Item = (T, PackageInclusionReason)>,
) {
    for (package, reason) in new_changes {
        changed_packages.entry(package).or_insert(reason);
    }
}

/// Merges lockfile-derived changes into the packages changed by files.
///
/// Each package carries a single reason, but a package can be invalidated for
/// two independent reasons at once: a file inside it changed, and its resolved
/// dependency closure changed. Task-level affectedness seeds a package's tasks
/// from its lockfile reason, so a file change must not swallow it.
pub fn merge_lockfile_changes(
    changed_packages: &mut HashMap<WorkspacePackage, PackageInclusionReason>,
    lockfile_changes: impl IntoIterator<Item = ExternalDependencyChange>,
) {
    for change in lockfile_changes {
        let already_lockfile_change = changed_packages.get(&change.package).is_some_and(|reason| {
            matches!(
                reason,
                PackageInclusionReason::LockfileChanged { .. }
                    | PackageInclusionReason::ConservativeRootLockfileChanged
            )
        });
        if already_lockfile_change {
            continue;
        }
        changed_packages.insert(
            change.package,
            PackageInclusionReason::LockfileChanged {
                added: change.added,
                removed: change.removed,
            },
        );
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PackageChanges {
    All(AllPackageChangeReason),
    Some(HashMap<WorkspacePackage, PackageInclusionReason>),
}

enum FileChanges {
    All(AllPackageChangeReason),
    Some {
        packages: HashMap<WorkspacePackage, PackageInclusionReason>,
        root_dependency_changed: Option<PackageName>,
    },
}

pub struct ChangeMapper<'a, PD> {
    pkg_graph: &'a PackageGraph,

    ignore_patterns: Vec<String>,
    package_detector: PD,
    managed_setup: bool,
}

impl<'a, PD: PackageChangeMapper> ChangeMapper<'a, PD> {
    pub fn new(
        pkg_graph: &'a PackageGraph,
        ignore_patterns: Vec<String>,
        package_detector: PD,
    ) -> Self {
        Self {
            pkg_graph,
            ignore_patterns,
            package_detector,
            managed_setup: false,
        }
    }

    pub fn with_managed_setup(mut self, managed_setup: bool) -> Self {
        self.managed_setup = managed_setup;
        self
    }

    fn default_global_file_changed<'b>(
        &self,
        changed_files: &'b HashSet<AnchoredSystemPathBuf>,
    ) -> Option<&'b AnchoredSystemPathBuf> {
        // Berry and Berry-backed wrappers read the working tree's `.yarnrc.yml`
        // when interpreting both current and historical lockfiles, so a root
        // `.yarnrc.yml` change (such as retargeting a catalog) must invalidate
        // every package conservatively.
        let uses_yarnrc = self
            .pkg_graph
            .javascript()
            .package_manager()
            .is_some_and(|pm| {
                matches!(
                    crate::package_manager::javascript::LockfileFormat::from(pm),
                    crate::package_manager::javascript::LockfileFormat::Berry
                )
            });
        changed_files.iter().find(|f| {
            is_default_global_file(f.as_str(), self.managed_setup)
                || (uses_yarnrc && f.as_str() == crate::package_manager::yarnrc::YARNRC_FILENAME)
        })
    }

    pub fn changed_packages(
        &self,
        changed_files: HashSet<AnchoredSystemPathBuf>,
        lockfile_contents: LockfileContents,
    ) -> Result<PackageChanges, ChangeMapError> {
        if let Some(file) = self.default_global_file_changed(&changed_files) {
            debug!("global file changed");
            return Ok(PackageChanges::All(
                AllPackageChangeReason::DefaultGlobalFileChanged {
                    file: file.to_owned(),
                },
            ));
        }

        // get filtered files and add the packages that contain them
        let filtered_changed_files = self.filter_ignored_files(changed_files.iter())?;

        // calculate lockfile_change here based on changed_files
        let (mut changed_pkgs, root_dependency_changed) =
            match self.get_changed_packages(filtered_changed_files.into_iter()) {
                FileChanges::All(reason) => return Ok(PackageChanges::All(reason)),
                FileChanges::Some {
                    packages,
                    root_dependency_changed,
                } => (packages, root_dependency_changed),
            };
        let mut changes = match lockfile_contents {
            LockfileContents::Changed(changed) => {
                // Every changed resolution file contributes. A file whose
                // comparison cannot be resolved leaves the whole change
                // undetermined, so one ecosystem's precise comparison never
                // hides another's.
                let resolved = changed
                    .iter()
                    .map(|file| {
                        self.get_changed_packages_from_lockfile(&file.path, &file.previous_contents)
                    })
                    .collect::<Result<Vec<_>, ChangeMapError>>()
                    .map(|each| each.concat());
                self.apply_lockfile_changes(changed_pkgs, resolved)
            }
            LockfileContents::Resolved(changes) => {
                self.apply_lockfile_changes(changed_pkgs, Ok(changes))
            }

            // We don't have the actual contents, so just invalidate everything
            LockfileContents::UnknownChange => {
                // this can happen in a blobless checkout
                debug!(
                    "we know the lockfile changed but we don't have the contents so we have to \
                     assume all packages changed and rebuild everything"
                );
                Ok(PackageChanges::All(
                    AllPackageChangeReason::LockfileChangedWithoutDetails,
                ))
            }

            // We don't know if the lockfile changed or not, so we can't assume anything
            LockfileContents::Unchanged => {
                debug!("the lockfile did not change");
                if let Err(error) = self.add_relationship_affected_packages(&mut changed_pkgs) {
                    tracing::error!(%error, "relationship affectedness projection failed");
                    return Ok(PackageChanges::All(
                        AllPackageChangeReason::ConservativeFallback,
                    ));
                }
                Ok(PackageChanges::Some(changed_pkgs))
            }
        };
        if let (Ok(PackageChanges::Some(changed_pkgs)), Some(root_internal_dep)) =
            (&mut changes, root_dependency_changed)
        {
            self.pkg_graph
                .mark_root_dependency_change(changed_pkgs, &root_internal_dep);
        }
        changes
    }

    fn apply_lockfile_changes(
        &self,
        mut changed_pkgs: HashMap<WorkspacePackage, PackageInclusionReason>,
        changes: Result<Vec<ExternalDependencyChange>, ChangeMapError>,
    ) -> Result<PackageChanges, ChangeMapError> {
        // if we run into issues, don't error, just assume all packages have changed
        let Ok(lockfile_changes) = changes else {
            debug!("unable to determine lockfile changes, assuming all packages changed");
            return Ok(PackageChanges::All(
                AllPackageChangeReason::LockfileChangeDetectionFailed,
            ));
        };

        debug!(
            "found {} packages changed by lockfile",
            lockfile_changes.len()
        );
        merge_lockfile_changes(&mut changed_pkgs, lockfile_changes);

        if let Err(error) = self.add_relationship_affected_packages(&mut changed_pkgs) {
            tracing::error!(%error, "relationship affectedness projection failed");
            return Ok(PackageChanges::All(
                AllPackageChangeReason::ConservativeFallback,
            ));
        }

        Ok(PackageChanges::Some(changed_pkgs))
    }

    fn filter_ignored_files<'b>(
        &self,
        changed_files: impl Iterator<Item = &'b AnchoredSystemPathBuf> + 'b,
    ) -> Result<HashSet<&'b AnchoredSystemPathBuf>, ChangeMapError> {
        let matcher = PatternSet::new(&[] as &[String], &self.ignore_patterns).matcher()?;
        Ok(changed_files
            .filter(move |f| !matcher.is_excluded(f.to_unix().as_str()))
            .collect())
    }

    // note: this could probably be optimized by using a hashmap of package paths
    fn get_changed_packages<'b>(
        &self,
        files: impl Iterator<Item = &'b AnchoredSystemPathBuf>,
    ) -> FileChanges {
        let root_internal_deps = self.pkg_graph.root_internal_package_dependencies();
        let mut every_package_inherits = None;
        let mut root_dependency_changed = None;
        let mut changed_packages = HashMap::new();
        for file in files {
            match self.package_detector.detect_package(file) {
                PackageMapping::Packages(packages) => {
                    for (pkg, reason) in packages {
                        if root_internal_deps.contains(&pkg) {
                            debug!(
                                "{} changes root internal dependency: \"{}\"\nshortest path from \
                                 root: {:?}",
                                file.to_string(),
                                pkg.name,
                                self.pkg_graph.root_internal_dependency_explanation(&pkg),
                            );
                            if *every_package_inherits.get_or_insert_with(|| {
                                self.pkg_graph.every_package_inherits_root_dependencies()
                            }) {
                                return FileChanges::All(
                                    AllPackageChangeReason::RootInternalDepChanged {
                                        root_internal_dep: pkg.name,
                                    },
                                );
                            }
                            root_dependency_changed.get_or_insert_with(|| pkg.name.clone());
                        }
                        debug!("{} changes \"{}\"", file.to_string(), pkg.name);
                        changed_packages.insert(pkg, reason);
                    }
                }
                PackageMapping::All(reason) => {
                    debug!("all packages changed due to {file:?}");
                    return FileChanges::All(reason);
                }
                PackageMapping::None => {}
            }
        }

        FileChanges::Some {
            packages: changed_packages,
            root_dependency_changed,
        }
    }

    fn add_relationship_affected_packages(
        &self,
        changed_packages: &mut HashMap<WorkspacePackage, PackageInclusionReason>,
    ) -> Result<(), RelationshipProjectionError> {
        let mut directly_changed: Vec<_> = changed_packages
            .keys()
            .map(|package| package.name.clone())
            .collect();
        directly_changed.sort();
        for dependency in directly_changed {
            let affected_packages = self
                .pkg_graph
                .affected_relationships()
                .additional_affected_by(&dependency)?;
            for name in affected_packages {
                if name == dependency {
                    continue;
                }
                let context = self
                    .pkg_graph
                    .package_task_context(&name)
                    .ok_or_else(|| RelationshipProjectionError::UnknownPackage(name.clone()))?;
                changed_packages
                    .entry(WorkspacePackage {
                        name,
                        path: context.directory().to_owned(),
                    })
                    .or_insert_with(|| PackageInclusionReason::DependencyChanged {
                        dependency: dependency.clone(),
                    });
            }
        }
        Ok(())
    }

    fn get_changed_packages_from_lockfile(
        &self,
        path: &AnchoredSystemPath,
        lockfile_content: &[u8],
    ) -> Result<Vec<ExternalDependencyChange>, ChangeMapError> {
        self.pkg_graph
            .changed_packages_from_lockfile_contents(path, lockfile_content)
            .map_err(Into::into)
    }

    pub fn lockfile_changed(
        turbo_root: &AbsoluteSystemPath,
        changed_files: &HashSet<AnchoredSystemPathBuf>,
        lockfile_path: &AbsoluteSystemPath,
    ) -> bool {
        let Ok(lockfile_path_relative) = turbo_root.anchor(lockfile_path) else {
            return false;
        };

        changed_files.contains(&lockfile_path_relative)
    }
}

#[derive(thiserror::Error, Debug)]
pub enum ChangeMapError {
    #[error(transparent)]
    Glob(#[from] WalkError),
    #[error(transparent)]
    ChangedPackages(#[from] ChangedPackagesError),
}

#[cfg(test)]
mod test {
    use std::collections::HashSet;

    use test_case::test_case;
    use turbopath::{AbsoluteSystemPath, AnchoredSystemPath, AnchoredSystemPathBuf};

    use super::*;
    use crate::{
        change_mapper::package::DefaultPackageChangeMapper, package_graph::PackageGraph,
        package_json::PackageJson, package_manager::PackageManager,
    };

    struct UnknownPackageMapper;

    impl PackageChangeMapper for UnknownPackageMapper {
        fn detect_package(&self, _file: &AnchoredSystemPath) -> PackageMapping {
            PackageMapping::Packages(vec![(
                WorkspacePackage {
                    name: PackageName::from("missing"),
                    path: AnchoredSystemPathBuf::from_raw("missing").unwrap(),
                },
                PackageInclusionReason::FileChanged {
                    file: AnchoredSystemPathBuf::from_raw("missing/file.txt").unwrap(),
                },
            )])
        }
    }

    #[tokio::test]
    async fn unknown_relationship_package_conservatively_changes_all_packages() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let graph = PackageGraph::builder(root, PackageJson::default())
            .with_single_package_mode(true)
            .with_package_manager(PackageManager::Npm)
            .build()
            .await
            .unwrap();
        let mapper = ChangeMapper::new(&graph, Vec::new(), UnknownPackageMapper);

        let changes = mapper
            .changed_packages(
                HashSet::from([AnchoredSystemPathBuf::from_raw("missing/file.txt").unwrap()]),
                LockfileContents::Unchanged,
            )
            .unwrap();
        assert_eq!(
            changes,
            PackageChanges::All(AllPackageChangeReason::ConservativeFallback)
        );
    }

    #[tokio::test]
    async fn managed_setup_lock_is_a_default_global_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let graph = PackageGraph::builder(root, PackageJson::default())
            .with_single_package_mode(true)
            .with_package_manager(PackageManager::Npm)
            .build()
            .await
            .unwrap();
        let file = AnchoredSystemPathBuf::from_raw("turbo.lock").unwrap();
        for managed_setup in [false, true] {
            let detector =
                GlobalDepsPackageChangeMapper::new(&graph, ["!turbo.lock"].into_iter()).unwrap();
            let mapper = ChangeMapper::new(&graph, vec!["turbo.lock".to_string()], detector)
                .with_managed_setup(managed_setup);
            let changes = mapper
                .changed_packages(HashSet::from([file.clone()]), LockfileContents::Unchanged)
                .unwrap();
            assert_eq!(
                changes,
                if managed_setup {
                    PackageChanges::All(AllPackageChangeReason::DefaultGlobalFileChanged {
                        file: file.clone(),
                    })
                } else {
                    PackageChanges::Some(HashMap::new())
                }
            );
        }
        assert!(!is_default_global_file("packages/a/turbo.lock", true));
    }

    #[tokio::test]
    async fn ignored_directory_hides_changes_under_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let graph = PackageGraph::builder(root, PackageJson::default())
            .with_single_package_mode(true)
            .with_package_manager(PackageManager::Npm)
            .build()
            .await
            .unwrap();
        let mapper = ChangeMapper::new(
            &graph,
            vec!["ignored".to_string()],
            DefaultPackageChangeMapper::new(&graph),
        );

        let ignored = mapper
            .changed_packages(
                HashSet::from([AnchoredSystemPathBuf::from_raw("ignored/nested.txt").unwrap()]),
                LockfileContents::Unchanged,
            )
            .unwrap();
        assert_eq!(ignored, PackageChanges::Some(HashMap::new()));

        let kept = mapper
            .changed_packages(
                HashSet::from([AnchoredSystemPathBuf::from_raw("kept.txt").unwrap()]),
                LockfileContents::Unchanged,
            )
            .unwrap();
        assert!(matches!(
            kept,
            PackageChanges::All(AllPackageChangeReason::GlobalDepsChanged { .. })
        ));
    }

    #[test]
    fn out_of_repo_lockfile_is_ignored() {
        let repo = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(repo.path()).unwrap();
        let outside_root = AbsoluteSystemPath::from_std_path(outside.path()).unwrap();
        let lockfile_path = outside_root.join_component("package.lock");
        let changed_files =
            HashSet::from([AnchoredSystemPathBuf::from_raw("package.lock").unwrap()]);

        assert!(
            !ChangeMapper::<DefaultPackageChangeMapper>::lockfile_changed(
                repo_root,
                &changed_files,
                &lockfile_path,
            )
        );
    }

    #[cfg(unix)]
    #[test_case("/a/b/c", &["package.lock"], "/a/b/c/package.lock", true ; "simple")]
    #[test_case("/a/b/c", &["a", "b", "c"], "/a/b/c/package.lock", false ; "lockfile unchanged")]
    fn test_lockfile_changed(
        turbo_root: &str,
        changed_files: &[&str],
        lockfile_path: &str,
        expected: bool,
    ) {
        let turbo_root = turbopath::AbsoluteSystemPathBuf::new(turbo_root).unwrap();
        let lockfile_path = turbopath::AbsoluteSystemPathBuf::new(lockfile_path).unwrap();
        let changed_files = changed_files
            .iter()
            .map(|s| turbopath::AnchoredSystemPathBuf::from_raw(s).unwrap())
            .collect();
        let changes = ChangeMapper::<DefaultPackageChangeMapper>::lockfile_changed(
            &turbo_root,
            &changed_files,
            &lockfile_path,
        );

        assert_eq!(changes, expected);
    }

    #[cfg(windows)]
    #[test_case("C:\\\\a\\b\\c", &["package.lock"], "C:\\\\a\\b\\c\\package.lock", true ; "simple")]
    #[test_case("C:\\\\a\\b\\c", &["a", "b", "c"],  "C:\\\\a\\b\\c\\package.lock", false ; "lockfile unchanged")]
    fn test_lockfile_changed(
        turbo_root: &str,
        changed_files: &[&str],
        lockfile_path: &str,
        expected: bool,
    ) {
        let turbo_root = turbopath::AbsoluteSystemPathBuf::new(turbo_root).unwrap();
        let lockfile_path = turbopath::AbsoluteSystemPathBuf::new(lockfile_path).unwrap();
        let changed_files = changed_files
            .iter()
            .map(|s| turbopath::AnchoredSystemPathBuf::from_raw(s).unwrap())
            .collect();
        let changes = ChangeMapper::<DefaultPackageChangeMapper>::lockfile_changed(
            &turbo_root,
            &changed_files,
            &lockfile_path,
        );

        assert_eq!(changes, expected);
    }

    #[tokio::test]
    async fn test_yarnrc_change_invalidates_all_packages_for_berry_formats() {
        use crate::{
            package_graph::PackageGraphBuilder, package_json::PackageJson,
            package_manager::PackageManager,
        };

        let root_tmp = tempfile::tempdir().unwrap();
        let root = turbopath::AbsoluteSystemPathBuf::try_from(root_tmp.path()).unwrap();
        root.join_component("yarn.lock")
            .create_with_contents("__metadata:\n  version: 8\n")
            .unwrap();
        let yarnrc = AnchoredSystemPathBuf::from_raw(".yarnrc.yml").unwrap();

        for pm in [
            PackageManager::Berry,
            PackageManager::Nub {
                lockfile: Box::new(PackageManager::Berry),
            },
            PackageManager::Aube {
                lockfile: Box::new(PackageManager::Berry),
            },
        ] {
            let graph = PackageGraphBuilder::new(&root, PackageJson::default())
                .with_package_manager(pm.clone())
                .with_package_jsons(Some(HashMap::new()))
                .with_lockfile(None)
                .build()
                .await
                .unwrap();
            let detector =
                GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>()).unwrap();
            let mapper = ChangeMapper::new(&graph, vec![], detector);
            let changes = mapper
                .changed_packages(HashSet::from([yarnrc.clone()]), LockfileContents::Unchanged)
                .unwrap();
            assert_eq!(
                changes,
                PackageChanges::All(AllPackageChangeReason::DefaultGlobalFileChanged {
                    file: yarnrc.clone(),
                }),
                "{pm:?} must treat root .yarnrc.yml changes as global"
            );
        }

        // Non-Berry package managers do not treat `.yarnrc.yml` as a default global
        // file.
        let pnpm_graph = PackageGraphBuilder::new(&root, PackageJson::default())
            .with_package_manager(PackageManager::Pnpm9)
            .with_package_jsons(Some(HashMap::new()))
            .with_lockfile(None)
            .build()
            .await
            .unwrap();
        let detector =
            GlobalDepsPackageChangeMapper::new(&pnpm_graph, std::iter::empty::<&str>()).unwrap();
        let mapper = ChangeMapper::new(&pnpm_graph, vec![], detector);
        let changes = mapper
            .changed_packages(HashSet::from([yarnrc.clone()]), LockfileContents::Unchanged)
            .unwrap();
        assert!(matches!(changes, PackageChanges::Some(_)));
    }
}
