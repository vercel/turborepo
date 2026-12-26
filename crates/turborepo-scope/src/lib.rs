//! Package scope resolution for Turborepo.
//!
//! This crate handles filtering and selecting packages based on:
//! - Filter patterns (--filter)
//! - Change detection (--affected)
//! - Glob matching
//!
//! Extracted from the former monolithic CLI crate to reduce coupling.

#![deny(clippy::all)]
#![cfg_attr(not(test), deny(clippy::expect_used, clippy::unwrap_used))]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]
#![allow(clippy::disallowed_macros)]
// Scope resolution shares a large structured error with its filters;
// Clippy reports 14 production sites. Boxing would alter its error API.
#![allow(clippy::result_large_err)]

// Module declarations
mod change_detector;
pub mod filter;
mod package_matcher;
mod selection;
pub mod simple_glob;
pub mod target_selector;

use std::collections::HashMap;

pub use change_detector::{ChangedFilesDetector, GitChangeDetector, ScopeChangeDetector};
pub use filter::{FilterResolver, PackageInference, ResolutionError};
pub use package_matcher::PackageMatcher;
pub use selection::Selection;
pub use target_selector::{GitRange, InvalidSelectorError, TargetSelector, parse_target_selectors};
use turbopath::AbsoluteSystemPath;
use turborepo_repository::{
    change_mapper::PackageInclusionReason,
    package_graph::{PackageGraph, PackageName},
};
use turborepo_types::FilterMode;

/// Resolve through the production scope entry point with an injected change
/// detector. Repository discovery and Git observations can both be supplied in
/// memory by contract tests without changing the CLI path above.
#[tracing::instrument(skip(selection, pkg_graph, change_detector))]
pub fn resolve_packages_with_change_detector<T: GitChangeDetector>(
    selection: &Selection,
    turbo_root: &AbsoluteSystemPath,
    pkg_graph: &PackageGraph,
    change_detector: T,
) -> Result<(HashMap<PackageName, PackageInclusionReason>, FilterMode), ResolutionError> {
    let pkg_inference = selection.pkg_inference_root().map(|pkg_inference_path| {
        PackageInference::calculate(turbo_root, pkg_inference_path, pkg_graph)
    });
    FilterResolver::new_with_change_detector(pkg_graph, turbo_root, pkg_inference, change_detector)
        .resolve(selection)
}

#[cfg(test)]
mod entrypoint_tests;
