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
    /// Native packages anchored at the repository root.
    root_native_packages: Vec<PackageName>,
    /// Whether the repository has a root JavaScript scope. Its synthetic `//`
    /// namespace shares the repository root with any native root packages, so
    /// root-level files must stay conservative in this mapper.
    has_root_javascript_scope: bool,
}

impl DefaultPackageChangeMapper {
    pub fn new(pkg_dep_graph: &PackageGraph) -> Self {
        let has_root_javascript_scope = pkg_dep_graph
            .package_definition_path(&PackageName::Root)
            .is_some();
        let mut package_dirs = std::collections::HashMap::new();
        let mut root_native_packages = Vec::new();
        for context in pkg_dep_graph.package_task_contexts() {
            if context.kind() != PackageTaskContextKind::Package {
                continue;
            }
            let package_path = context.directory();
            // The root JavaScript package is the synthetic root namespace `//`,
            // not a separate workspace. A discovered `package.json` scope at
            // the repository root duplicates it, so only native root packages
            // are indexed there. The ancestor walk is deepest-first, so a root
            // owner claims only files no nested package claims.
            if package_path.components().next().is_none() {
                if context.task_contract().is_package_json_scope() {
                    continue;
                }
                root_native_packages.push(context.package().clone());
            }
            package_dirs
                .entry(package_path.to_owned())
                .or_insert_with(Vec::new)
                .push(context.package().clone());
        }
        for names in package_dirs.values_mut() {
            names.sort();
        }
        root_native_packages.sort();
        root_native_packages.dedup();

        Self {
            package_dirs,
            root_native_packages,
            has_root_javascript_scope,
        }
    }

    /// Whether the repository root is shared by the root JavaScript namespace
    /// and at least one native root package.
    fn root_is_shared_with_javascript(&self) -> bool {
        self.has_root_javascript_scope && !self.root_native_packages.is_empty()
    }

    fn root_native_packages(&self) -> &[PackageName] {
        &self.root_native_packages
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
            // When the repository root is shared with the synthetic root
            // JavaScript namespace (`//`), which this mapper does not index, a
            // root-level file could be shared JavaScript configuration. Leave
            // it to the conservative fallback instead of attributing it to a
            // co-located native root package alone.
            if ancestor.components().next().is_none() && self.has_root_javascript_scope {
                continue;
            }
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
                    path: AnchoredSystemPathBuf::try_from("").unwrap(),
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
        if self.global_deps_matcher.is_match(&path.clean()) {
            return PackageMapping::All(AllPackageChangeReason::GlobalDepsChanged {
                file: path.to_owned(),
            });
        }

        match self.base.detect_package(path) {
            // `DefaultPackageChangeMapper` treats every file outside a package as
            // global. The path is not in globalDeps, so attribute it to the root
            // namespace, plus any native packages at a shared repository root
            // that the default mapper left to the conservative fallback.
            PackageMapping::All(_) => {
                let file = path.to_owned();
                let mut packages = vec![(
                    WorkspacePackage::root(),
                    PackageInclusionReason::FileChanged { file: file.clone() },
                )];
                if self.base.base.root_is_shared_with_javascript() {
                    packages.extend(self.base.base.root_native_packages().iter().map(|name| {
                        (
                            WorkspacePackage {
                                name: name.clone(),
                                path: AnchoredSystemPathBuf::default(),
                            },
                            PackageInclusionReason::FileChanged { file: file.clone() },
                        )
                    }));
                    packages.sort_by(|(left, _), (right, _)| left.name.cmp(&right.name));
                }
                PackageMapping::Packages(packages)
            }
            // A file owned at the repository root is also claimed by the root
            // Turbo namespace, alongside any root native package owners.
            PackageMapping::Packages(mut packages) => {
                let root_level = packages
                    .first()
                    .is_some_and(|(package, _)| package.path.components().next().is_none());
                let has_root_namespace = packages
                    .iter()
                    .any(|(package, _)| package.name == PackageName::Root);
                if root_level && !has_root_namespace {
                    packages.push((
                        WorkspacePackage::root(),
                        PackageInclusionReason::FileChanged {
                            file: path.to_owned(),
                        },
                    ));
                    packages.sort_by(|(left, _), (right, _)| left.name.cmp(&right.name));
                }
                PackageMapping::Packages(packages)
            }
            result => result,
        }
    }
}
