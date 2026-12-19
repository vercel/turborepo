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
/// Implementations live in the ecosystem's own module, hold no state, and
/// compare the file contents they are given: the previous contents from the
/// start of the run and the current contents read from
/// [`ResolutionDiffContext::root`].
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
        external_resolution::{
            ExternalPackageIdentity, ExternalResolutionData, ExternalResolutionDomain,
            ExternalResolutionDomainId, PackageResolution, PackageResolutionChange,
            ResolutionCompleteness,
        },
        package_graph::{
            ChangedPackagesError, PackageGraph, PackageGraphBuilder, PackageName, PackageNode,
        },
        package_json::PackageJson,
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
                    PackageJson::default(),
                    self.root.join_components(&["apps", "app", "gleam.toml"]),
                )
                .with_native_relationships(vec![Relationship::internal(
                    "gleam-lib",
                    DependencyKind::Production,
                )]);
                let lib = DiscoveredPackage::package(
                    Some("gleam-lib".to_string()),
                    PackageJson::default(),
                    self.root
                        .join_components(&["packages", "lib", "gleam.toml"]),
                )
                .with_native_relationships(Vec::new());
                let workspace = DiscoveredPackage::aggregate(
                    "gleam-workspace".to_string(),
                    PackageJson::default(),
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
                    [AnchoredSystemPathBuf::from_raw(GLEAM_LOCK).unwrap()],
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
                .with_resolution_diff(Arc::new(GleamResolutionDiff {
                    domain: self.domain.clone(),
                })))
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
                .map_err(crate::package_manager::Error::Io)?;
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

    async fn gleam_graph(root: &AbsoluteSystemPathBuf) -> PackageGraph {
        PackageGraphBuilder::new_optional(root, None)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(GleamContributor {
                root: root.clone(),
                domain: ExternalResolutionDomainId::new("gleam"),
            }))
            .build()
            .await
            .unwrap()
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

        let path = AnchoredSystemPathBuf::from_raw(GLEAM_LOCK).unwrap();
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
                &AnchoredSystemPathBuf::from_raw("pnpm-lock.yaml").unwrap(),
                b""
            ),
            Err(ChangedPackagesError::NoLockfile)
        ));
    }
}
