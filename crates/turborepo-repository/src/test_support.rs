use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use serde::Deserialize;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};

use crate::{
    discovery::{DiscoveryFuture, DiscoveryResponse, Error, PackageDiscovery, WorkspaceData},
    package_manager::JsPackageManager,
    toolchain::{DiscoveredPackageScopes, DiscoveredScopeKind},
};

const ECOSYSTEM_CONFORMANCE_TABLE: &str =
    include_str!("../tests/fixtures/ecosystem-conformance/cases.json");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EcosystemConformanceTable {
    cases: Vec<EcosystemConformanceCase>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EcosystemConformanceCase {
    pub name: String,
    pub ecosystem: String,
    pub files: BTreeMap<String, ConformanceFile>,
    pub expected: EcosystemConformanceExpectation,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum ConformanceFile {
    Text(String),
    Json(serde_json::Value),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EcosystemConformanceExpectation {
    pub workspace_roots: Vec<ExpectedWorkspaceRoot>,
    pub scopes: Vec<ExpectedScope>,
    #[serde(default)]
    pub dependencies: Option<BTreeMap<String, Vec<String>>>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedWorkspaceRoot {
    pub kind: String,
    pub path: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum ExpectedScopeKind {
    Package,
    Aggregate,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedScope {
    pub name: String,
    pub manifest: String,
    pub kind: ExpectedScopeKind,
    #[serde(default)]
    pub package_json_scope: bool,
}

/// Rows for one ecosystem from the shared ecosystem conformance table.
pub fn ecosystem_conformance_cases(ecosystem: &str) -> Vec<EcosystemConformanceCase> {
    let table: EcosystemConformanceTable = serde_json::from_str(ECOSYSTEM_CONFORMANCE_TABLE)
        .unwrap_or_else(|error| panic!("ecosystem conformance table parses: {error}"));
    let cases = table
        .cases
        .into_iter()
        .filter(|case| case.ecosystem == ecosystem)
        .collect::<Vec<_>>();
    assert!(
        !cases.is_empty(),
        "ecosystem conformance table has no {ecosystem} cases"
    );
    cases
}

pub fn materialize_conformance_files(
    root: &AbsoluteSystemPath,
    files: &BTreeMap<String, ConformanceFile>,
) -> std::io::Result<()> {
    for (path, contents) in files {
        let components = path.split('/').collect::<Vec<_>>();
        let path = root.join_components(&components);
        if let Some(parent) = path.parent() {
            parent.create_dir_all()?;
        }
        match contents {
            ConformanceFile::Text(text) => path.create_with_contents(text)?,
            ConformanceFile::Json(value) => {
                let text = serde_json::to_string_pretty(value).map_err(std::io::Error::other)?;
                path.create_with_contents(format!("{text}\n"))?;
            }
        }
    }
    Ok(())
}

pub fn assert_conformance_scopes(
    case: &EcosystemConformanceCase,
    root: &AbsoluteSystemPath,
    scopes: &DiscoveredPackageScopes,
) {
    let relative = |path: &AbsoluteSystemPath| {
        root.anchor(path)
            .map(|anchored| anchored.to_unix().to_string())
            .unwrap_or_else(|_| path.to_string())
    };

    let mut expected_roots = case
        .expected
        .workspace_roots
        .iter()
        .map(|root| (root.kind.clone(), root.path.clone()))
        .collect::<Vec<_>>();
    expected_roots.sort();
    let mut actual_roots = scopes
        .workspace_roots()
        .iter()
        .map(|root| (root.kind().to_string(), relative(root.path())))
        .collect::<Vec<_>>();
    actual_roots.sort();
    assert_eq!(
        actual_roots, expected_roots,
        "{}: workspace roots disagree",
        case.name
    );

    let mut expected_scopes = case
        .expected
        .scopes
        .iter()
        .map(|scope| {
            (
                scope.name.clone(),
                scope.manifest.clone(),
                scope.kind,
                scope.package_json_scope,
            )
        })
        .collect::<Vec<_>>();
    expected_scopes.sort();
    let mut actual_scopes = scopes
        .scopes()
        .iter()
        .map(|scope| {
            let kind = match scope.scope_kind() {
                DiscoveredScopeKind::Package => ExpectedScopeKind::Package,
                DiscoveredScopeKind::Aggregate => ExpectedScopeKind::Aggregate,
            };
            (
                scope.name().unwrap_or_default().to_string(),
                relative(scope.manifest_path()),
                kind,
                scope.is_package_json_scope(),
            )
        })
        .collect::<Vec<_>>();
    actual_scopes.sort();
    assert_eq!(
        actual_scopes, expected_scopes,
        "{}: package scopes disagree",
        case.name
    );
}

pub fn assert_conformance_dependencies(
    case: &EcosystemConformanceCase,
    dependencies: BTreeMap<String, Vec<String>>,
) {
    let Some(expected) = case.expected.dependencies.as_ref() else {
        return;
    };
    let normalize = |dependencies: BTreeMap<String, Vec<String>>| {
        dependencies
            .into_iter()
            .map(|(package, mut packages)| {
                packages.sort();
                packages.dedup();
                (package, packages)
            })
            .collect::<BTreeMap<_, _>>()
    };
    let expected = normalize(expected.clone());
    let actual = normalize(dependencies);
    assert_eq!(
        actual, expected,
        "{}: internal dependencies disagree",
        case.name
    );
}

/// A [`PackageDiscovery`] that returns one fixed response without reading the
/// filesystem.
#[derive(Clone, Debug)]
pub struct StaticPackageDiscovery {
    response: DiscoveryResponse,
    calls: Arc<AtomicUsize>,
}

impl StaticPackageDiscovery {
    pub fn new(package_manager: JsPackageManager, workspaces: Vec<WorkspaceData>) -> Self {
        Self {
            response: DiscoveryResponse {
                package_manager,
                workspaces,
            },
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn empty(package_manager: JsPackageManager) -> Self {
        Self::new(package_manager, Vec::new())
    }

    pub fn from_workspace_paths<I>(
        package_manager: JsPackageManager,
        paths: I,
    ) -> Result<Self, Error>
    where
        I: IntoIterator<Item = AbsoluteSystemPathBuf>,
    {
        let workspaces = paths
            .into_iter()
            .map(|path| WorkspaceData::new(path, None))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::new(package_manager, workspaces))
    }

    /// How many discovery calls this strategy answered, including clones that
    /// share the counter.
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl From<DiscoveryResponse> for StaticPackageDiscovery {
    fn from(response: DiscoveryResponse) -> Self {
        Self {
            response,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl PackageDiscovery for StaticPackageDiscovery {
    fn discover_packages(&self) -> DiscoveryFuture<'_> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let response = self.response.clone();
        Box::pin(async move { Ok(response) })
    }

    fn discover_packages_blocking(&self) -> DiscoveryFuture<'_> {
        self.discover_packages()
    }
}
