//! Matching a parsed selector's package-name and directory constraints.
//!
//! Both the package resolver and the task-level filter matcher evaluate a
//! selector through [`PackageMatcher`], so each pattern and directory glob is
//! validated and matched with one policy.

use std::collections::HashSet;

use globwalk::{Matcher, PatternSet};
use turbopath::{AbsoluteSystemPath, AnchoredSystemPath, AnchoredSystemPathBuf};
use turborepo_repository::package_graph::{PackageGraph, PackageName};

use crate::{
    filter::ResolutionError,
    simple_glob::SimpleGlob,
    target_selector::{InvalidSelectorError, TargetSelector},
};

struct PackageNameMatcher {
    glob: SimpleGlob,
    /// Exact selectors resolve to concrete graph identities once.
    exact: Option<Vec<PackageName>>,
}

struct DirectoryMatcher {
    parent_dir: AnchoredSystemPathBuf,
    matcher: Matcher,
}

impl DirectoryMatcher {
    fn matches_root(&self) -> bool {
        self.matcher.is_match(".")
    }

    fn matches_path(&self, path: &AnchoredSystemPath) -> bool {
        self.matcher.is_match(path.to_unix().as_str())
    }
}

/// The compiled name and directory constraints of one selector.
pub struct PackageMatcher<'a> {
    pkg_graph: &'a PackageGraph,
    name: Option<PackageNameMatcher>,
    directory: Option<DirectoryMatcher>,
}

impl<'a> PackageMatcher<'a> {
    /// Compile a selector's name pattern and directory glob against `pkg_graph`
    /// and validate its directory root under `turbo_root`.
    pub fn new(
        selector: &TargetSelector,
        pkg_graph: &'a PackageGraph,
        turbo_root: &AbsoluteSystemPath,
    ) -> Result<Self, ResolutionError> {
        let directory = selector
            .parent_dir
            .as_ref()
            .map(|parent_dir| {
                let parent_dir_unix = parent_dir.to_unix();
                let matcher = PatternSet::new(&[parent_dir_unix.as_str()], &[] as &[&str])
                    .exact_matcher()
                    .map_err(|err| ResolutionError::InvalidDirectoryGlob {
                        glob: parent_dir_unix.as_str().to_string(),
                        err: Box::new(err),
                    })?;
                let base = globwalk::literal_prefix(parent_dir_unix.as_str()).map_err(|err| {
                    ResolutionError::InvalidDirectoryGlob {
                        glob: parent_dir_unix.as_str().to_string(),
                        err: Box::new(err),
                    }
                })?;
                // The prefix is a system path; keep leading `.` and `..` components
                // while rejecting absolute paths.
                let base = base.to_str().ok_or_else(|| {
                    ResolutionError::InvalidSelector(InvalidSelectorError::InvalidAnchoredPath(
                        base.to_string_lossy().into_owned(),
                    ))
                })?;
                let base = AnchoredSystemPathBuf::try_from(base).map_err(|_| {
                    ResolutionError::InvalidSelector(InvalidSelectorError::InvalidAnchoredPath(
                        base.to_string(),
                    ))
                })?;
                // need to join this with globbing's current dir :)
                let path = turbo_root.resolve(&base);
                if !path.exists() {
                    return Err(ResolutionError::DirectoryDoesNotExist(path));
                }
                Ok(DirectoryMatcher {
                    parent_dir: parent_dir.clone(),
                    matcher,
                })
            })
            .transpose()?;

        let name = if selector.name_pattern.is_empty() {
            None
        } else {
            let glob = SimpleGlob::new(&selector.name_pattern)?;
            // Validate against the whole graph, not just the directory/Git range.
            let exact = if glob.is_exact() {
                let matches = pkg_graph.resolve_package_selector(&selector.name_pattern);
                if matches.is_empty() {
                    return Err(ResolutionError::NoPackagesMatchedWithName(
                        selector.name_pattern.clone(),
                    ));
                }
                Some(matches)
            } else {
                None
            };
            Some(PackageNameMatcher { glob, exact })
        };

        Ok(Self {
            pkg_graph,
            name,
            directory,
        })
    }

    pub fn has_name(&self) -> bool {
        self.name.is_some()
    }

    pub fn has_directory(&self) -> bool {
        self.directory.is_some()
    }

    pub fn directory(&self) -> Option<&AnchoredSystemPathBuf> {
        self.directory.as_ref().map(|dir| &dir.parent_dir)
    }

    pub fn matches_name(&self, package: &PackageName) -> bool {
        let Some(name) = &self.name else {
            return true;
        };
        match &name.exact {
            Some(exact) => exact.contains(package),
            None => name.glob.matches_package(self.pkg_graph, package),
        }
    }

    pub fn matches_root_directory(&self) -> bool {
        let Some(directory) = &self.directory else {
            return true;
        };
        directory.matches_root()
    }

    pub fn matches_directory_path(&self, path: &AnchoredSystemPath) -> bool {
        let Some(directory) = &self.directory else {
            return true;
        };
        directory.matches_path(path)
    }

    /// Match a package against the selector's directory rule using the graph's
    /// recorded directory. The root Turbo namespace matches the `{.}`
    /// directory glob even when it has no JavaScript package directory.
    pub fn matches_directory(&self, package: &PackageName) -> bool {
        let Some(directory) = &self.directory else {
            return true;
        };
        if package == &PackageName::Root {
            return directory.matches_root();
        }
        self.pkg_graph
            .package_view(package)
            .and_then(|view| view.directory())
            .is_some_and(|path| directory.matches_path(path))
    }

    /// All packages matching the selector's directory and name constraints.
    pub fn matching_packages(&self) -> HashSet<PackageName> {
        let mut packages = match &self.directory {
            Some(directory) if directory.parent_dir.as_str() == "." => {
                HashSet::from([PackageName::Root])
            }
            Some(directory) => self
                .pkg_graph
                .package_scope_directories()
                .filter(|(_, path)| directory.matches_path(path))
                .map(|(name, _)| name)
                .collect(),
            None => self.all_packages(),
        };
        packages.retain(|package| self.matches_name(package));
        packages
    }

    fn all_packages(&self) -> HashSet<PackageName> {
        let mut packages: HashSet<_> = self
            .pkg_graph
            .real_package_names()
            .chain(self.pkg_graph.aggregate_scope_names())
            .map(PackageName::from)
            .collect();
        packages.insert(PackageName::Root);
        packages
    }
}
