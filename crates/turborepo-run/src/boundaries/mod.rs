//! Package boundaries checking for turborepo.
//!
//! This module provides integration between turborepo-run and the
//! turborepo-boundaries crate, implementing the necessary traits.

use std::collections::HashMap;

use turborepo_boundaries::TurboJsonProvider;
pub use turborepo_boundaries::{BoundariesConfig, Error};
use turborepo_repository::package_graph::PackageName;
use turborepo_spanned::Spanned;
use turborepo_turbo_json::TurboJsonLoader;

pub struct RunTurboJsonProvider<'a> {
    turbo_json_loader: &'a TurboJsonLoader,
}

impl<'a> RunTurboJsonProvider<'a> {
    pub fn new(turbo_json_loader: &'a TurboJsonLoader) -> Self {
        Self { turbo_json_loader }
    }
}

impl<'a> TurboJsonProvider for RunTurboJsonProvider<'a> {
    fn has_turbo_json(&self, pkg: &PackageName) -> bool {
        matches!(self.turbo_json_loader.load(pkg), Ok(Some(_)))
    }

    fn boundaries_config(&self, pkg: &PackageName) -> Option<&BoundariesConfig> {
        self.turbo_json_loader
            .load(pkg)
            .ok()
            .flatten()
            .and_then(|turbo_json| turbo_json.boundaries.as_ref())
            .map(|spanned| spanned.as_inner())
    }

    fn package_tags(&self, pkg: &PackageName) -> Option<&Spanned<Vec<Spanned<String>>>> {
        self.turbo_json_loader
            .load(pkg)
            .ok()
            .flatten()
            .and_then(|turbo_json| turbo_json.tags.as_ref())
    }

    fn implicit_dependencies(&self, pkg: &PackageName) -> HashMap<String, Spanned<()>> {
        self.turbo_json_loader
            .load(pkg)
            .ok()
            .flatten()
            .and_then(|turbo_json| turbo_json.boundaries.as_ref())
            .map(|spanned| spanned.as_inner())
            .and_then(|boundaries| boundaries.implicit_dependencies.as_ref())
            .into_iter()
            .flatten()
            .flatten()
            .map(|dep| dep.clone().split())
            .collect::<HashMap<_, _>>()
    }
}
