//! The discovered repository shared by Turborepo runs and queries.

use std::sync::Arc;

use turbopath::AbsoluteSystemPathBuf;
use turborepo_microfrontends_config::UnifiedTurboJsonLoader;
use turborepo_repository::package_graph::PackageGraph;
use turborepo_scm::SCM;
use turborepo_style::ColorConfig;
use turborepo_turbo_json::TurboJson;

/// A discovered repository: its graph, configuration, and source control
/// handle.
#[derive(Clone)]
pub struct Workspace {
    pub repo_root: AbsoluteSystemPathBuf,
    pub color_config: ColorConfig,
    pub version: &'static str,
    pub scm: SCM,
    pub pkg_dep_graph: Arc<PackageGraph>,
    pub turbo_json_loader: UnifiedTurboJsonLoader,
    pub root_turbo_json: TurboJson,
}

impl Workspace {
    pub fn repo_root(&self) -> &turbopath::AbsoluteSystemPath {
        &self.repo_root
    }

    pub fn pkg_dep_graph(&self) -> &PackageGraph {
        &self.pkg_dep_graph
    }

    pub fn root_turbo_json(&self) -> &TurboJson {
        &self.root_turbo_json
    }

    pub fn version(&self) -> &'static str {
        self.version
    }
}
