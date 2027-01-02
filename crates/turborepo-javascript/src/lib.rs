//! The JavaScript ecosystem: packages discovered from `package.json`
//! manifests, its lockfile resolution, and its prune domain.
//!
//! This crate owns the JavaScript contributor and graph behaviours behind the
//! repository traits. Shared JavaScript repository model types (manifests,
//! package managers, workspace discovery, root observation) remain in
//! `turborepo-repository` because the package graph's public API is built on
//! them.

#![allow(clippy::disallowed_macros)]
#![allow(clippy::result_large_err)]

use std::sync::Arc;

use turbopath::AbsoluteSystemPath;
use turborepo_repository::{
    discovery::CachingPackageDiscovery,
    package_graph::PackageGraphBuilder,
    package_json::PackageJson,
    toolchain::{JavaScriptContributorFactory, JavaScriptContributorInputs},
};

mod contributor;
mod lockfile_snapshot;
pub mod prune;
pub mod resolution;

pub use contributor::JavaScriptContributor;
pub use lockfile_snapshot::JavaScriptLockfileSnapshots;
pub use prune::{PRUNE_DOMAIN, PatchPathError, resolve_patch_source_path};
pub use resolution::{
    ChangedPackagesError, JavaScriptLockfileChanges, JavaScriptResolutionDiff, ResolutionError,
    external_dependencies, resolution_differ,
};

/// The default factory that constructs the JavaScript contributor from package
/// graph builder inputs.
pub fn javascript_contributor_factory() -> JavaScriptContributorFactory {
    Arc::new(|inputs| {
        let JavaScriptContributorInputs {
            repo_root,
            root_package_json,
            package_discovery,
            package_manager,
            resolved_javascript,
            package_json_loader,
            repo_files,
            resolve_external_dependencies,
            lockfile,
        } = inputs;
        let discovery = CachingPackageDiscovery::from_boxed(package_discovery);
        let mut contributor = JavaScriptContributor::new(
            discovery,
            repo_root,
            package_manager,
            Some(root_package_json),
        )
        .with_repo_files(repo_files)
        .with_resolved_javascript(resolved_javascript)
        .with_external_dependencies(resolve_external_dependencies)
        .with_lockfile(lockfile);
        if let Some(loader) = package_json_loader {
            contributor = contributor.with_package_json_loader(loader);
        }
        Arc::new(contributor) as Arc<dyn turborepo_repository::toolchain::JavaScriptToolchain>
    })
}

/// Register the JavaScript contributor factory on a graph builder.
pub fn register_javascript<'a>(builder: PackageGraphBuilder<'a>) -> PackageGraphBuilder<'a> {
    builder.with_javascript_factory(javascript_contributor_factory())
}

/// A package graph builder with the JavaScript ecosystem registered.
pub fn graph_builder<'a>(
    repo_root: &'a AbsoluteSystemPath,
    root_package_json: PackageJson,
) -> PackageGraphBuilder<'a> {
    register_javascript(PackageGraphBuilder::new(repo_root, root_package_json))
}

/// A package graph builder over a repository that may have no root
/// `package.json`, with the JavaScript ecosystem registered.
pub fn graph_builder_optional<'a>(
    repo_root: &'a AbsoluteSystemPath,
    root_package_json: Option<PackageJson>,
) -> PackageGraphBuilder<'a> {
    register_javascript(PackageGraphBuilder::new_optional(
        repo_root,
        root_package_json,
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn domain_constants_keep_their_javascript_ids() {
        assert_eq!(crate::resolution::RESOLUTION_DOMAIN.as_str(), "javascript");
        assert_eq!(crate::prune::PRUNE_DOMAIN.as_str(), "javascript");
    }
}
