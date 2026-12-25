//! Ecosystem-owned comparison of a changed external-resolution file.
//!
//! A [`ResolutionDiff`] answers one question for one ecosystem: given a
//! resolution file's contents at the start of a run and the same file on disk
//! now, which packages' external resolution changed? Core dispatches on the
//! file a diff declares, so the package graph names no ecosystem and a new one
//! adds a diff without editing core.

use std::fmt::Debug;

use turbopath::AbsoluteSystemPath;

use crate::{
    external_resolution::{
        ExternalResolutionDomain, ExternalResolutionDomainId, PackageResolutionChange,
    },
    package_graph::ChangedPackagesError,
};

/// What a [`ResolutionDiff`] may read about the graph the comparison runs for.
#[derive(Debug, Clone, Copy)]
pub struct ResolutionDiffContext<'a> {
    root: &'a AbsoluteSystemPath,
    domain: Option<&'a ExternalResolutionDomain>,
    aggregates: &'a [String],
}

impl<'a> ResolutionDiffContext<'a> {
    pub(crate) fn new(
        root: &'a AbsoluteSystemPath,
        domain: Option<&'a ExternalResolutionDomain>,
        aggregates: &'a [String],
    ) -> Self {
        Self {
            root,
            domain,
            aggregates,
        }
    }

    /// Repository root, for reading the current contents of the file.
    pub fn root(&self) -> &'a AbsoluteSystemPath {
        self.root
    }

    /// The diff's own resolution domain, when this generation resolved it.
    pub fn domain(&self) -> Option<&'a ExternalResolutionDomain> {
        self.domain
    }

    /// Whether an identity is an execution-only aggregate scope rather than a
    /// real package.
    pub fn is_aggregate(&self, package: &str) -> bool {
        self.aggregates.iter().any(|aggregate| aggregate == package)
    }
}

/// One ecosystem's comparison of a changed resolution file.
///
/// Implementations live in the ecosystem's own module and compare the file
/// contents they are given: the previous contents from the start of the run
/// against the resolution the graph was built from. A comparator holds only
/// the construction inputs that comparison needs, and no per-run state.
pub trait ResolutionDiff: Debug + Send + Sync + 'static {
    /// The resolution domain whose data the comparison reads.
    fn domain(&self) -> &ExternalResolutionDomainId;

    /// The repository-root-relative resolution file this diff owns, such as
    /// `Cargo.lock`. A changed path that no diff owns is not this ecosystem's
    /// file to compare.
    fn resolution_file(&self) -> &str;

    fn changed_packages(
        &self,
        context: &ResolutionDiffContext<'_>,
        previous_contents: &[u8],
    ) -> Result<Vec<PackageResolutionChange>, ChangedPackagesError>;
}

#[cfg(test)]
mod test {
    use std::{collections::HashMap, sync::Arc};

    use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf};

    use crate::{
        change_knowledge::ChangeObservation,
        external_resolution::{
            ExternalPackageIdentity, ExternalResolutionData, ExternalResolutionDomain,
            ExternalResolutionDomainId, PackageResolution, PackageResolutionChange,
            ResolutionCompleteness,
        },
        package_graph::{
            ChangedPackagesError, PackageGraph, PackageGraphBuilder, PackageName, PackageNode,
        },
        relationships::{DependencyKind, Relationship},
        resolution_diff::{ResolutionDiff, ResolutionDiffContext},
        toolchain::{
            DiscoverPackageScopesFuture, DiscoverPackagesFuture, DiscoveredPackage,
            DiscoveredPackageScopes, DiscoveredPackages, RepositoryContributor, ToolchainId,
            WorkspaceRoot,
        },
    };

    const GLEAM_LOCK: &str = "gleam.lock";

    struct GleamContributor {
        root: AbsoluteSystemPathBuf,
        domain: ExternalResolutionDomainId,
    }

    impl RepositoryContributor for GleamContributor {
        fn id(&self) -> ToolchainId {
            ToolchainId::new("gleam")
        }

        fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
            Box::pin(async move {
                let app = DiscoveredPackage::package(
                    Some("gleam-app".to_string()),
                    self.root.join_components(&["apps", "app", "gleam.toml"]),
                )
                .with_native_relationships(vec![Relationship::internal(
                    "gleam-lib",
                    DependencyKind::Production,
                )]);
                let lib = DiscoveredPackage::package(
                    Some("gleam-lib".to_string()),
                    self.root
                        .join_components(&["packages", "lib", "gleam.toml"]),
                )
                .with_native_relationships(Vec::new());
                let workspace = DiscoveredPackage::aggregate(
                    "gleam-workspace".to_string(),
                    self.root.join_component("gleam.toml"),
                )
                .with_native_relationships(vec![
                    Relationship::internal("gleam-app", DependencyKind::Production),
                    Relationship::internal("gleam-lib", DependencyKind::Production),
                ]);

                Ok(DiscoveredPackages::new(
                    vec![app, lib, workspace],
                    vec![WorkspaceRoot::new("gleam", self.root.clone())],
                )
                .with_external_resolution(ExternalResolutionDomain::new(
                    self.domain.clone(),
                    ToolchainId::new("gleam"),
                    AnchoredSystemPathBuf::default(),
                    ["gleam-app", "gleam-lib", "gleam-workspace"].map(String::from),
                    [AnchoredSystemPathBuf::try_from(GLEAM_LOCK).unwrap()],
                    ExternalResolutionData::Resolved {
                        completeness: ResolutionCompleteness::Complete,
                        packages: vec![
                            PackageResolution::new(
                                "gleam-app",
                                [ExternalPackageIdentity::new("alpha", "1.0.0")],
                            ),
                            PackageResolution::new(
                                "gleam-lib",
                                [ExternalPackageIdentity::new("beta", "1.0.0")],
                            ),
                            PackageResolution::new(
                                "gleam-workspace",
                                Vec::<ExternalPackageIdentity>::new(),
                            ),
                        ],
                    },
                ))
                .with_change_observation(
                    ChangeObservation::new().with_resolution_file(GLEAM_LOCK, self.domain.clone()),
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

    #[derive(Debug)]
    struct GleamResolutionDiff {
        domain: ExternalResolutionDomainId,
    }

    impl ResolutionDiff for GleamResolutionDiff {
        fn domain(&self) -> &ExternalResolutionDomainId {
            &self.domain
        }

        fn resolution_file(&self) -> &str {
            GLEAM_LOCK
        }

        fn changed_packages(
            &self,
            context: &ResolutionDiffContext<'_>,
            previous_contents: &[u8],
        ) -> Result<Vec<PackageResolutionChange>, ChangedPackagesError> {
            assert!(!context.is_aggregate("gleam-app"));
            assert!(context.is_aggregate("gleam-workspace"));
            let previous = std::str::from_utf8(previous_contents)
                .map_err(|_| ChangedPackagesError::NonUtf8Lockfile)?;
            let current = context
                .root()
                .join_component(GLEAM_LOCK)
                .read_to_string()
                .map_err(|source| crate::package_manager::Error::Io {
                    operation: "changed_packages",
                    source,
                })?;
            if previous == current {
                return Ok(Vec::new());
            }
            let domain = context
                .domain()
                .ok_or(ChangedPackagesError::ResolutionUnavailable)?;
            let ExternalResolutionData::Resolved { packages, .. } = domain.data() else {
                return Err(ChangedPackagesError::ResolutionUnavailable);
            };
            Ok(packages
                .iter()
                .filter(|resolution| !resolution.identities().is_empty())
                .map(|resolution| PackageResolutionChange {
                    package: resolution.package().to_string(),
                    added: resolution.identities().to_vec(),
                    removed: Vec::new(),
                })
                .collect())
        }
    }

    async fn gleam_graph_with_diffs(
        root: &AbsoluteSystemPathBuf,
        diffs: Vec<Arc<dyn ResolutionDiff>>,
    ) -> PackageGraph {
        let domain = ExternalResolutionDomainId::new("gleam");
        let mut builder = PackageGraphBuilder::new_optional(root, None)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(GleamContributor {
                root: root.clone(),
                domain,
            }));
        for diff in diffs {
            builder = builder.with_resolution_diff(diff);
        }
        builder.build().await.unwrap()
    }

    async fn gleam_graph(root: &AbsoluteSystemPathBuf) -> PackageGraph {
        let domain = ExternalResolutionDomainId::new("gleam");
        gleam_graph_with_diffs(root, vec![Arc::new(GleamResolutionDiff { domain })]).await
    }

    #[tokio::test]
    async fn fourth_ecosystem_diff_compares_its_own_resolution_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component(GLEAM_LOCK)
            .create_with_contents("alpha 1.0.0\n")
            .unwrap();
        let graph = gleam_graph(&root).await;

        let members: Vec<String> = graph
            .package_task_contexts()
            .map(|context| context.package().as_str().to_string())
            .collect();
        assert_eq!(members, ["//", "gleam-app", "gleam-lib", "gleam-workspace"]);
        assert!(
            graph
                .immediate_dependencies(&PackageNode::Workspace(PackageName::from("gleam-app")))
                .unwrap()
                .contains(&PackageNode::Workspace(PackageName::from("gleam-lib")))
        );

        let path = AnchoredSystemPathBuf::try_from(GLEAM_LOCK).unwrap();
        let changed = graph
            .changed_packages_from_lockfile_contents(&path, b"alpha 0.9.0\n")
            .unwrap();
        let changed: Vec<(&str, String)> = changed
            .iter()
            .map(|change| {
                (
                    change.package.name.as_str(),
                    change.package.path.to_unix().to_string(),
                )
            })
            .collect();
        assert_eq!(
            changed,
            [
                ("gleam-app", "apps/app".to_string()),
                ("gleam-lib", "packages/lib".to_string()),
            ]
        );

        let unchanged = graph
            .changed_packages_from_lockfile_contents(&path, b"alpha 1.0.0\n")
            .unwrap();
        assert!(
            unchanged.is_empty(),
            "an identical resolution file affects nothing: {unchanged:?}"
        );

        assert!(matches!(
            graph.changed_packages_from_lockfile_contents(
                &AnchoredSystemPathBuf::try_from("pnpm-lock.yaml").unwrap(),
                b""
            ),
            Err(ChangedPackagesError::NoLockfile)
        ));
    }

    /// The written rule: a resolution domain without a comparison cannot
    /// narrow a changed file to particular members, so every package the
    /// domain owns is selected.
    #[tokio::test]
    async fn domain_without_comparison_selects_all_its_own_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component(GLEAM_LOCK)
            .create_with_contents("alpha 1.0.0\n")
            .unwrap();
        let graph = gleam_graph_with_diffs(&root, Vec::new()).await;

        let path = AnchoredSystemPathBuf::try_from(GLEAM_LOCK).unwrap();
        for previous in [b"alpha 0.9.0\n".as_slice(), b"alpha 1.0.0\n".as_slice()] {
            let selected = graph
                .changed_packages_from_lockfile_contents(&path, previous)
                .unwrap();
            let selected: Vec<(&str, String)> = selected
                .iter()
                .map(|change| {
                    (
                        change.package.name.as_str(),
                        change.package.path.to_unix().to_string(),
                    )
                })
                .collect();
            assert_eq!(
                selected,
                [
                    ("gleam-app", "apps/app".to_string()),
                    ("gleam-lib", "packages/lib".to_string()),
                    ("gleam-workspace", String::new()),
                ],
                "an uncompared domain selects every package it owns"
            );
        }
    }

    #[derive(Debug)]
    struct WrongComparison {
        domain: ExternalResolutionDomainId,
        file: &'static str,
    }

    impl ResolutionDiff for WrongComparison {
        fn domain(&self) -> &ExternalResolutionDomainId {
            &self.domain
        }

        fn resolution_file(&self) -> &str {
            self.file
        }

        fn changed_packages(
            &self,
            _context: &ResolutionDiffContext<'_>,
            _previous_contents: &[u8],
        ) -> Result<Vec<PackageResolutionChange>, ChangedPackagesError> {
            panic!("a resolution file must only use its owning domain's comparison");
        }
    }

    /// File ownership comes from the resolution file's domain, not a path
    /// match alone. A comparison that declares another domain, or another
    /// file, must not intercept it.
    #[tokio::test]
    async fn resolution_file_only_uses_its_owning_domains_comparison() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component(GLEAM_LOCK)
            .create_with_contents("alpha 1.0.0\n")
            .unwrap();
        let graph = gleam_graph_with_diffs(
            &root,
            vec![
                Arc::new(WrongComparison {
                    domain: ExternalResolutionDomainId::new("other"),
                    file: GLEAM_LOCK,
                }),
                Arc::new(WrongComparison {
                    domain: ExternalResolutionDomainId::new("gleam"),
                    file: "other.lock",
                }),
            ],
        )
        .await;

        let path = AnchoredSystemPathBuf::try_from(GLEAM_LOCK).unwrap();
        let selected = graph
            .changed_packages_from_lockfile_contents(&path, b"alpha 0.9.0\n")
            .unwrap();
        let selected: Vec<&str> = selected
            .iter()
            .map(|change| change.package.name.as_str())
            .collect();
        assert_eq!(
            selected,
            ["gleam-app", "gleam-lib", "gleam-workspace"],
            "a comparison for another domain or file must not intercept the change"
        );
    }
}
