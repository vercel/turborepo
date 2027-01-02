pub mod javascript;

use std::sync::{Arc, OnceLock};

use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};

use crate::{
    bootstrap::javascript::ResolvedJavaScript,
    repo_files::RepoFiles,
    toolchain::{
        self, DiscoveredScopeKind, PackageManifest, ProbeEnv, RepositoryContributor, ToolchainId,
    },
};

/// A bootstrap failure, retaining the native diagnostic and its source.
#[derive(Debug, thiserror::Error)]
#[error("{toolchain} workspace at {path}: {source}")]
pub struct BootstrapError {
    pub toolchain: ToolchainId,
    pub path: AbsoluteSystemPathBuf,
    #[source]
    pub source: Arc<dyn std::error::Error + Send + Sync>,
}

impl BootstrapError {
    pub fn new(
        toolchain: ToolchainId,
        path: AbsoluteSystemPathBuf,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            toolchain,
            path,
            source: Arc::new(source),
        }
    }
}

/// Graph-construction options understood by contributor factories.
#[derive(Debug, Clone)]
pub struct ContributorOptions {
    pub resolve_external_dependencies: bool,
    pub probe_env: ProbeEnv,
}

impl Default for ContributorOptions {
    fn default() -> Self {
        Self {
            resolve_external_dependencies: true,
            probe_env: ProbeEnv::default(),
        }
    }
}

/// An open-ended, subprocess-free root adapter.
///
/// `probe` must read only root definitions, not enumerate members or invoke a
/// toolchain. A contributor factory is optional for recognition-only adapters.
/// Contributors attached to a workspace must honor the subprocess-free
/// [`RepositoryContributor::discover_package_scopes`] contract and complete
/// their inventories without requiring an async runtime.
pub trait ToolchainBootstrap: Send + Sync {
    fn id(&self) -> ToolchainId;

    fn probe(&self, dir: &AbsoluteSystemPath)
    -> Result<Option<BootstrapWorkspace>, BootstrapError>;

    fn contributor(
        &self,
        _dir: &AbsoluteSystemPath,
        _options: ContributorOptions,
    ) -> Option<Arc<dyn RepositoryContributor>> {
        None
    }

    fn resolution_diff(&self) -> Option<Arc<dyn crate::resolution_diff::ResolutionDiff>> {
        None
    }
}

type ScopeInventory = Result<crate::toolchain::DiscoveredPackageScopes, Arc<toolchain::Error>>;

/// A recognized root and the contributor that can answer membership queries.
///
/// Clones share their lazily initialized inventory, including failures. The
/// snapshot is construction-scoped: probe again after changing manifests.
#[derive(Clone)]
pub struct BootstrapWorkspace {
    id: ToolchainId,
    root: AbsoluteSystemPathBuf,
    manifest_path: AbsoluteSystemPathBuf,
    contributor: Arc<dyn RepositoryContributor>,
    inventory: Arc<OnceLock<ScopeInventory>>,
}

impl std::fmt::Debug for BootstrapWorkspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BootstrapWorkspace")
            .field("id", &self.id)
            .field("root", &self.root)
            .field("manifest_path", &self.manifest_path)
            .finish_non_exhaustive()
    }
}

impl BootstrapWorkspace {
    pub fn new(
        root: AbsoluteSystemPathBuf,
        manifest_path: AbsoluteSystemPathBuf,
        contributor: Arc<dyn RepositoryContributor>,
    ) -> Self {
        Self {
            id: contributor.id(),
            root,
            manifest_path,
            contributor,
            inventory: Arc::new(OnceLock::new()),
        }
    }

    pub fn id(&self) -> ToolchainId {
        self.id.clone()
    }

    pub fn root(&self) -> &AbsoluteSystemPath {
        &self.root
    }

    pub fn manifest_path(&self) -> &AbsoluteSystemPath {
        &self.manifest_path
    }

    pub fn contributor(&self) -> Arc<dyn RepositoryContributor> {
        self.contributor.clone()
    }

    /// Whether `target` is this root or lies inside a declared package scope.
    ///
    /// Root/outside-root queries need no inventory. All other queries reuse the
    /// native inventory, including glob expansion, exclusions, implicit Cargo
    /// path members, and native errors. An aggregate scope must not claim every
    /// descendant of the root: unrelated directories are not workspace members.
    pub fn owns(&self, target: &AbsoluteSystemPath) -> Result<bool, BootstrapError> {
        if target == self.root() {
            return Ok(true);
        }
        if !self.root.contains(target) {
            return Ok(false);
        }
        let inventory = self
            .inventory
            .get_or_init(|| self.contributor.discover_package_scopes().map_err(Arc::new));
        let inventory = inventory.as_ref().map_err(|source| BootstrapError {
            toolchain: self.id(),
            path: self.manifest_path.clone(),
            source: source.clone(),
        })?;
        Ok(inventory.scopes().iter().any(|scope| {
            scope.scope_kind() == DiscoveredScopeKind::Package
                && scope
                    .manifest_path()
                    .parent()
                    .is_some_and(|dir| self.root.contains(dir) && dir.contains(target))
        }))
    }
}

/// Failures during the common root observation, preserving original sources.
#[derive(Debug, thiserror::Error)]
pub enum RootObservationError {
    #[error(transparent)]
    Bootstrap(#[from] BootstrapError),
    #[error(transparent)]
    PackageJson(#[from] crate::package_json::Error),
}

/// The enabled registry and optional invocation-resolved config provenance.
#[derive(Clone, Default)]
pub struct RepositoryBootstrap {
    registry: Registry,
    config_path: Option<AbsoluteSystemPathBuf>,
    repo_files: RepoFiles,
}

impl RepositoryBootstrap {
    pub fn new(registry: Registry) -> Self {
        Self {
            registry,
            config_path: None,
            repo_files: RepoFiles::new(),
        }
    }

    pub fn with_config_path(mut self, path: AbsoluteSystemPathBuf) -> Self {
        self.config_path = Some(path);
        self
    }

    /// Share the calling invocation's parsed repository files.
    pub fn with_repo_files(mut self, repo_files: RepoFiles) -> Self {
        self.repo_files = repo_files;
        self
    }

    /// Observe JavaScript and all enabled native root definitions exactly once.
    /// Missing JavaScript is optional; malformed JavaScript remains an error.
    pub fn observe(
        &self,
        root: &AbsoluteSystemPath,
    ) -> Result<RootObservation, RootObservationError> {
        let observed = javascript::JavaScriptBootstrap::observe(root, &self.repo_files);
        let (javascript, missing_javascript) = match observed {
            Ok(workspace) => (Some(workspace), None),
            Err(crate::package_json::Error::Io { source: io, .. })
                if io.kind() == std::io::ErrorKind::NotFound =>
            {
                (
                    None,
                    Some(crate::package_json::Error::Io {
                        operation: "observe",
                        source: io,
                    }),
                )
            }
            Err(error) => return Err(error.into()),
        };
        let mut plan = self.registry.contributor_plan(root)?;
        plan.config_path = self.config_path.clone();
        Ok(RootObservation {
            plan,
            javascript,
            missing_javascript,
        })
    }
}

/// One root decision shared by inference and optional graph root loading.
/// JavaScript metadata is moved out once; only the native plan is cloned.
#[derive(Debug)]
pub struct RootObservation {
    plan: ContributorPlan,
    javascript: Option<javascript::JavaScriptWorkspace>,
    missing_javascript: Option<crate::package_json::Error>,
}

impl RootObservation {
    pub fn root(&self) -> &AbsoluteSystemPath {
        self.plan.root()
    }
    pub fn contributor_plan(&self) -> ContributorPlan {
        self.plan.clone()
    }
    pub fn is_repository(&self) -> bool {
        self.javascript.is_some() || !self.plan.native_workspaces.is_empty()
    }
    pub fn is_workspace(&self) -> bool {
        self.javascript
            .as_ref()
            .is_some_and(javascript::JavaScriptWorkspace::is_workspace)
            || !self.plan.native_workspaces.is_empty()
    }
    pub fn owns(&self, target: &AbsoluteSystemPath) -> Result<bool, BootstrapError> {
        if self
            .javascript
            .as_ref()
            .is_some_and(|workspace| workspace.owns(target))
        {
            return Ok(true);
        }
        for workspace in &self.plan.native_workspaces {
            if workspace.owns(target)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
    /// The root manifest `into_graph_parts` passes to graph construction:
    /// present unless a native workspace makes incidental JavaScript metadata
    /// non-participating.
    pub fn root_package_json(&self) -> Option<&crate::package_json::PackageJson> {
        let has_native_workspace = !self.plan.native_workspaces.is_empty();
        self.javascript
            .as_ref()
            .filter(|workspace| !has_native_workspace || workspace.participates_in_graph())
            .map(javascript::JavaScriptWorkspace::package_json)
    }
    pub fn into_javascript(self) -> Option<javascript::JavaScriptRoot> {
        self.javascript
            .map(javascript::JavaScriptWorkspace::into_root)
    }
    /// Missing package.json is valid only for a recognized native workspace.
    /// Preserve the original I/O error when no ecosystem recognizes this root.
    pub fn into_graph_parts(
        self,
    ) -> Result<
        (Option<crate::package_json::PackageJson>, ContributorPlan),
        crate::package_json::Error,
    > {
        self.into_graph_parts_with_javascript()
            .map(|(javascript, _, plan)| (javascript, plan))
    }

    /// Like [`Self::into_graph_parts`], retaining the JavaScript resolution
    /// already performed for this root so graph construction passes it on
    /// instead of resolving again.
    pub fn into_graph_parts_with_javascript(
        self,
    ) -> Result<
        (
            Option<crate::package_json::PackageJson>,
            Option<ResolvedJavaScript>,
            ContributorPlan,
        ),
        crate::package_json::Error,
    > {
        if self.plan.native_workspaces.is_empty()
            && let Some(error) = self.missing_javascript
        {
            return Err(error);
        }
        let has_native_workspace = !self.plan.native_workspaces.is_empty();
        let workspace = self
            .javascript
            .filter(|workspace| !has_native_workspace || workspace.participates_in_graph());
        let (package_json, resolved) = match workspace {
            Some(workspace) => {
                let (root, resolved) = workspace.into_root_and_resolution();
                (Some(root.package_json), resolved)
            }
            None => (None, None),
        };
        Ok((package_json, resolved, self.plan))
    }
}

/// Recognized native observations plus their enabled factories. Clones share
/// membership inventories. Creating contributors applies final graph options
/// without re-reading root definitions or JavaScript metadata.
#[derive(Clone)]
pub struct ContributorPlan {
    root: AbsoluteSystemPathBuf,
    registry: Registry,
    native_workspaces: Vec<BootstrapWorkspace>,
    config_path: Option<AbsoluteSystemPathBuf>,
}

impl std::fmt::Debug for ContributorPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContributorPlan")
            .field("root", &self.root)
            .field(
                "enabled_ids",
                &self.registry.enabled_ids().collect::<Vec<_>>(),
            )
            .field("native_workspaces", &self.native_workspaces)
            .field("config_path", &self.config_path)
            .finish()
    }
}

impl ContributorPlan {
    pub fn root(&self) -> &AbsoluteSystemPath {
        &self.root
    }
    pub fn config_path(&self) -> Option<&AbsoluteSystemPath> {
        self.config_path.as_deref()
    }
    pub fn registry(&self) -> &Registry {
        &self.registry
    }
    pub fn native_workspaces(&self) -> &[BootstrapWorkspace] {
        &self.native_workspaces
    }
    pub fn contributors(&self, options: ContributorOptions) -> Vec<Arc<dyn RepositoryContributor>> {
        self.native_workspaces
            .iter()
            .filter_map(|workspace| {
                self.registry
                    .contributor(&workspace.id(), &self.root, options.clone())
            })
            .collect()
    }
    pub fn resolution_diffs(&self) -> Vec<Arc<dyn crate::resolution_diff::ResolutionDiff>> {
        self.native_workspaces
            .iter()
            .filter_map(|workspace| self.registry.resolution_diff(&workspace.id()))
            .collect()
    }
}

/// Enabled ecosystems, in deterministic registration order.
///
/// Disabled ecosystems are absent, so neither probing nor factory lookup reads
/// their manifests. Register another ecosystem with `with_adapter`; inference
/// and graph construction need no additional toolchain switches.
#[derive(Default, Clone)]
pub struct Registry {
    descriptors: Vec<EcosystemDescriptor>,
}

impl Registry {
    /// Build a registry from this invocation's descriptors, in order.
    pub fn from_descriptors(descriptors: impl IntoIterator<Item = EcosystemDescriptor>) -> Self {
        Self {
            descriptors: descriptors.into_iter().collect(),
        }
    }

    /// Enable an adapter, replacing an existing registration of the same ID.
    /// A replaced built-in adapter keeps its declarations; a new ID is
    /// registered without any.
    pub fn with_adapter(mut self, adapter: Arc<dyn ToolchainBootstrap>) -> Self {
        let id = adapter.id();
        match self
            .descriptors
            .iter_mut()
            .find(|existing| existing.id == id)
        {
            Some(existing) => existing.adapter = adapter,
            None => self.descriptors.push(EcosystemDescriptor {
                id,
                built_in: None,
                adapter,
                package_manifests: &[],
            }),
        }
        self
    }

    pub fn enabled_ids(&self) -> impl Iterator<Item = ToolchainId> + '_ {
        self.descriptors.iter().map(EcosystemDescriptor::id)
    }

    pub fn is_enabled(&self, id: &ToolchainId) -> bool {
        self.descriptors
            .iter()
            .any(|descriptor| descriptor.id == *id)
    }

    pub fn is_empty(&self) -> bool {
        self.descriptors.is_empty()
    }

    /// Recognize all enabled native roots at `dir`, without member discovery.
    pub fn probe(
        &self,
        dir: &AbsoluteSystemPath,
    ) -> Result<Vec<BootstrapWorkspace>, BootstrapError> {
        self.descriptors
            .iter()
            .filter_map(|descriptor| descriptor.adapter.probe(dir).transpose())
            .collect()
    }

    /// Observe native roots for callers that already own JavaScript metadata.
    pub fn contributor_plan(
        &self,
        root: &AbsoluteSystemPath,
    ) -> Result<ContributorPlan, BootstrapError> {
        Ok(ContributorPlan {
            root: root.to_owned(),
            registry: self.clone(),
            native_workspaces: self.probe(root)?,
            config_path: None,
        })
    }

    /// Create a graph contributor without re-reading flags or probing members.
    /// Returns `None` for disabled, unknown, or recognition-only adapters.
    pub fn contributor(
        &self,
        id: &ToolchainId,
        dir: &AbsoluteSystemPath,
        options: ContributorOptions,
    ) -> Option<Arc<dyn RepositoryContributor>> {
        self.descriptors
            .iter()
            .find(|descriptor| descriptor.id == *id)
            .and_then(|descriptor| descriptor.adapter.contributor(dir, options))
    }

    /// Return the resolution-file comparator for an enabled adapter, if any.
    pub fn resolution_diff(
        &self,
        id: &ToolchainId,
    ) -> Option<Arc<dyn crate::resolution_diff::ResolutionDiff>> {
        self.descriptors
            .iter()
            .find(|descriptor| descriptor.id == *id)
            .and_then(|descriptor| descriptor.adapter.resolution_diff())
    }

    /// Synchronous inference convenience: recognize roots, then query
    /// membership.
    pub fn probe_member(
        &self,
        dir: &AbsoluteSystemPath,
        target: &AbsoluteSystemPath,
    ) -> Result<bool, BootstrapError> {
        for workspace in self.probe(dir)? {
            if workspace.owns(target)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// One ecosystem's declaration, written once for every caller that needs to
/// name it.
///
/// A descriptor carries the `futureFlags` key that switches the ecosystem on,
/// the root manifest that defines its workspace, the wording of its opt-in
/// diagnostic, the adapter that recognizes that root, and the manifests that
/// define package boundaries in file-oriented models. Callers iterate
/// declarations instead of matching toolchain ids, so a new ecosystem needs no
/// edit here or in them.
#[derive(Clone)]
pub struct EcosystemDescriptor {
    id: ToolchainId,
    built_in: Option<EcosystemDeclaration>,
    adapter: Arc<dyn ToolchainBootstrap>,
    package_manifests: &'static [PackageManifest],
}

/// The declarative half of a built-in ecosystem.
#[derive(Clone, Copy)]
pub struct EcosystemDeclaration {
    pub future_flag: &'static str,
    pub root_manifest: &'static str,
    /// How the root definition reads to a user, as in "a Cargo workspace".
    pub root_description: &'static str,
    /// The support the flag switches on, as in "Cargo package".
    pub support_noun: &'static str,
    /// What become packages once enabled, as in "Rust crates".
    pub member_noun: &'static str,
}

impl EcosystemDescriptor {
    pub fn new(
        id: ToolchainId,
        declaration: Option<EcosystemDeclaration>,
        adapter: Arc<dyn ToolchainBootstrap>,
    ) -> Self {
        Self {
            id,
            built_in: declaration,
            adapter,
            package_manifests: &[],
        }
    }

    /// Declares the manifests that define package boundaries in file-oriented
    /// repository models.
    pub fn with_package_manifests(mut self, manifests: &'static [PackageManifest]) -> Self {
        self.package_manifests = manifests;
        self
    }

    /// The manifests that define package boundaries for this ecosystem.
    pub fn package_manifests(&self) -> &'static [PackageManifest] {
        self.package_manifests
    }

    pub fn id(&self) -> ToolchainId {
        self.id.clone()
    }

    /// The `futureFlags` key that switches this ecosystem on, for a built-in
    /// descriptor.
    pub fn future_flag(&self) -> Option<&'static str> {
        self.built_in.map(|built_in| built_in.future_flag)
    }

    /// Whether `dir` holds this ecosystem's root manifest. Recognition itself
    /// stays the adapter's job; this answers only what the declarations say.
    pub fn defines_root(&self, dir: &AbsoluteSystemPath) -> bool {
        self.built_in
            .is_some_and(|built_in| dir.join_component(built_in.root_manifest).exists())
    }

    /// Whether `dir` holds either this ecosystem's root manifest or any of its
    /// declared package manifests.
    pub fn has_any_manifest(&self, dir: &AbsoluteSystemPath) -> bool {
        self.defines_root(dir)
            || self
                .package_manifests
                .iter()
                .any(|manifest| dir.join_component(manifest.file_name()).exists())
    }

    /// The repository-root-relative resolution lockfile owned by this
    /// ecosystem's [`ResolutionDiff`], when it provides one.
    pub fn resolution_file(&self) -> Option<String> {
        self.adapter
            .resolution_diff()
            .map(|diff| diff.resolution_file().to_owned())
    }

    /// The diagnostic for a filter that names a package this ecosystem would
    /// provide, when the repository defines its root but has not enabled it.
    /// `None` for an adapter registered without declarations.
    pub fn disabled_package_help(&self) -> Option<String> {
        let built_in = self.built_in?;
        Some(format!(
            "This repository contains {}, but {} support is not enabled. {} become packages when \
             `futureFlags.{}` is set in the root turbo.json.",
            built_in.root_description,
            built_in.support_noun,
            built_in.member_noun,
            built_in.future_flag,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::toolchain::{DiscoveredPackageScope, DiscoveredPackageScopes, WorkspaceRoot};

    fn write(root: &AbsoluteSystemPath, path: &str, contents: &str) {
        let path = AbsoluteSystemPathBuf::from_unknown(root, path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        path.create_with_contents(contents).unwrap();
    }

    struct FourthAdapter {
        inventories: Arc<AtomicUsize>,
    }

    impl ToolchainBootstrap for FourthAdapter {
        fn id(&self) -> ToolchainId {
            ToolchainId::new("fourth")
        }

        fn probe(
            &self,
            dir: &AbsoluteSystemPath,
        ) -> Result<Option<BootstrapWorkspace>, BootstrapError> {
            Ok(Some(BootstrapWorkspace::new(
                dir.to_owned(),
                dir.join_component("fourth.workspace"),
                self.contributor(dir, ContributorOptions::default())
                    .unwrap(),
            )))
        }

        fn contributor(
            &self,
            dir: &AbsoluteSystemPath,
            _options: ContributorOptions,
        ) -> Option<Arc<dyn RepositoryContributor>> {
            Some(Arc::new(FourthContributor {
                root: dir.to_owned(),
                inventories: self.inventories.clone(),
            }))
        }
    }

    struct FourthContributor {
        root: AbsoluteSystemPathBuf,
        inventories: Arc<AtomicUsize>,
    }

    impl RepositoryContributor for FourthContributor {
        fn id(&self) -> ToolchainId {
            ToolchainId::new("fourth")
        }

        fn discover_packages(
            &self,
        ) -> Result<crate::toolchain::DiscoveredPackages, crate::toolchain::Error> {
            panic!("bootstrap must never invoke full discovery")
        }

        fn discover_package_scopes(
            &self,
        ) -> Result<crate::toolchain::DiscoveredPackageScopes, crate::toolchain::Error> {
            self.inventories.fetch_add(1, Ordering::SeqCst);
            {
                Ok(DiscoveredPackageScopes::new(
                    vec![
                        DiscoveredPackageScope::new(
                            Some("member".into()),
                            AbsoluteSystemPathBuf::from_unknown(
                                &self.root,
                                "member/fourth.manifest",
                            ),
                        ),
                        DiscoveredPackageScope::new(
                            Some("aggregate".into()),
                            self.root.join_component("fourth.workspace"),
                        )
                        .into_aggregate(),
                    ],
                    vec![WorkspaceRoot::new("fourth", self.root.clone())],
                ))
            }
        }
    }

    struct GraphFourthAdapter {
        probes: Arc<AtomicUsize>,
        contributor: Arc<GraphFourthContributor>,
        factory_options: Arc<std::sync::Mutex<Vec<bool>>>,
    }

    impl ToolchainBootstrap for GraphFourthAdapter {
        fn id(&self) -> ToolchainId {
            self.contributor.id()
        }

        fn probe(
            &self,
            dir: &AbsoluteSystemPath,
        ) -> Result<Option<BootstrapWorkspace>, BootstrapError> {
            self.probes.fetch_add(1, Ordering::SeqCst);
            let path = dir.join_component("fourth.workspace");
            Ok(path
                .exists()
                .then(|| BootstrapWorkspace::new(dir.to_owned(), path, self.contributor.clone())))
        }

        fn contributor(
            &self,
            _dir: &AbsoluteSystemPath,
            options: ContributorOptions,
        ) -> Option<Arc<dyn RepositoryContributor>> {
            self.factory_options
                .lock()
                .unwrap()
                .push(options.resolve_external_dependencies);
            Some(self.contributor.clone())
        }
    }

    struct GraphFourthContributor {
        inventory: FourthContributor,
        full_calls: Arc<AtomicUsize>,
    }

    impl RepositoryContributor for GraphFourthContributor {
        fn id(&self) -> ToolchainId {
            self.inventory.id()
        }

        fn discover_package_scopes(
            &self,
        ) -> Result<crate::toolchain::DiscoveredPackageScopes, crate::toolchain::Error> {
            self.inventory.discover_package_scopes()
        }

        fn discover_packages(
            &self,
        ) -> Result<crate::toolchain::DiscoveredPackages, crate::toolchain::Error> {
            self.full_calls.fetch_add(1, Ordering::SeqCst);
            {
                use crate::toolchain::{DiscoveredPackage, DiscoveredPackages};
                let root = &self.inventory.root;
                Ok(DiscoveredPackages::new(
                    vec![
                        DiscoveredPackage::package(
                            Some("member".into()),
                            AbsoluteSystemPathBuf::from_unknown(root, "member/fourth.manifest"),
                        )
                        .with_native_relationships(Vec::new())
                        .with_native_tasks(Vec::new()),
                        DiscoveredPackage::aggregate(
                            "aggregate".into(),
                            root.join_component("fourth.workspace"),
                        )
                        .with_native_relationships(Vec::new())
                        .with_native_tasks(Vec::new()),
                    ],
                    vec![WorkspaceRoot::new("fourth", root.clone())],
                ))
            }
        }
    }

    #[tokio::test]
    async fn shared_root_observation_builds_graph_once_without_javascript() {
        use crate::package_graph::{PackageGraphBuilder, PackageName};

        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        write(&root, "fourth.workspace", "member\n");
        write(&root, "member/fourth.manifest", "member\n");
        assert!(!root.join_component("package.json").exists());
        let inventories = Arc::new(AtomicUsize::new(0));
        let full_calls = Arc::new(AtomicUsize::new(0));
        let factory_options = Arc::new(std::sync::Mutex::new(Vec::new()));
        let probes = Arc::new(AtomicUsize::new(0));
        let registry = Registry::default().with_adapter(Arc::new(GraphFourthAdapter {
            probes: probes.clone(),
            contributor: Arc::new(GraphFourthContributor {
                inventory: FourthContributor {
                    root: root.clone(),
                    inventories: inventories.clone(),
                },
                full_calls: full_calls.clone(),
            }),
            factory_options: factory_options.clone(),
        }));
        let config_path = root.join_component("custom.jsonc");
        let observation = RepositoryBootstrap::new(registry)
            .with_config_path(config_path.clone())
            .observe(&root)
            .unwrap();
        assert!(observation.is_repository());
        assert!(observation.is_workspace());
        let contributor_plan = observation.contributor_plan();
        assert_eq!(contributor_plan.config_path(), Some(&*config_path));
        let (javascript, consumed_plan) = observation.into_graph_parts().unwrap();
        assert!(javascript.is_none());
        assert_eq!(consumed_plan.root(), contributor_plan.root());
        let workspace = &contributor_plan.native_workspaces()[0];
        assert!(
            workspace
                .owns(&AbsoluteSystemPathBuf::from_unknown(&root, "member/src"))
                .unwrap()
        );
        assert!(!workspace.owns(&root.join_component("unrelated")).unwrap());
        assert_eq!(inventories.load(Ordering::SeqCst), 1);
        assert_eq!(full_calls.load(Ordering::SeqCst), 0);
        assert!(factory_options.lock().unwrap().is_empty());

        std::fs::remove_file(root.join_component("fourth.workspace")).unwrap();
        let graph = PackageGraphBuilder::new_optional(&root, None)
            .without_external_dependencies()
            .with_bootstrap_plan(&contributor_plan)
            .build()
            .await
            .unwrap();
        let id = ToolchainId::new("fourth");
        for name in ["member", "aggregate"] {
            assert_eq!(graph.package_toolchain(&PackageName::from(name)), Some(&id));
        }
        assert!(!graph.has_unloaded_scopes());
        assert_eq!(full_calls.load(Ordering::SeqCst), 1);

        let (inventory_graph, mut plan) = PackageGraphBuilder::new_optional(&root, None)
            .with_bootstrap_plan(&consumed_plan)
            .without_external_dependencies()
            .build_lazy()
            .await
            .unwrap()
            .into_parts();
        for name in ["member", "aggregate"] {
            assert_eq!(
                inventory_graph.unloaded_scope_owner(&PackageName::from(name)),
                Some(&id)
            );
        }
        assert_eq!(full_calls.load(Ordering::SeqCst), 1);
        assert_eq!(inventories.load(Ordering::SeqCst), 2);
        let loaded = plan
            .load(&std::collections::HashSet::from([id.clone()]))
            .await
            .unwrap();
        assert_eq!(
            loaded.package_toolchain(&PackageName::from("member")),
            Some(&id)
        );
        assert!(!loaded.has_unloaded_scopes());
        assert_eq!(full_calls.load(Ordering::SeqCst), 2);
        PackageGraphBuilder::new_optional(&root, None)
            .with_bootstrap_plan(&contributor_plan)
            .build_lazy()
            .await
            .unwrap();
        assert_eq!(*factory_options.lock().unwrap(), [false, false, true]);
        assert_eq!(probes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn fourth_adapter_needs_no_core_changes_and_inventory_is_lazy_and_shared() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        let inventories = Arc::new(AtomicUsize::new(0));
        let registry = Registry::default().with_adapter(Arc::new(FourthAdapter {
            inventories: inventories.clone(),
        }));
        let workspaces = registry.probe(&root).unwrap();
        let workspace = &workspaces[0];
        assert_eq!(workspace.id(), ToolchainId::new("fourth"));
        assert!(workspace.owns(&root).unwrap());
        assert!(!workspace.owns(root.parent().unwrap()).unwrap());
        assert_eq!(inventories.load(Ordering::SeqCst), 0);
        assert!(workspace.owns(&root.join_component("member")).unwrap());
        assert!(
            workspace
                .clone()
                .owns(&AbsoluteSystemPathBuf::from_unknown(
                    &root,
                    "member/deep/src"
                ))
                .unwrap()
        );
        assert!(!workspace.owns(&root.join_component("unrelated")).unwrap());
        assert_eq!(inventories.load(Ordering::SeqCst), 1);
        assert_eq!(
            registry
                .contributor(
                    &ToolchainId::new("fourth"),
                    &root,
                    ContributorOptions::default()
                )
                .unwrap()
                .id(),
            ToolchainId::new("fourth")
        );
        let registry = registry.with_adapter(Arc::new(FourthAdapter { inventories }));
        assert_eq!(registry.enabled_ids().count(), 1);
    }

    struct FailingFourthAdapter;

    impl ToolchainBootstrap for FailingFourthAdapter {
        fn id(&self) -> ToolchainId {
            ToolchainId::new("fourth")
        }

        fn probe(
            &self,
            dir: &AbsoluteSystemPath,
        ) -> Result<Option<BootstrapWorkspace>, BootstrapError> {
            let manifest = dir.join_component("fourth.workspace");
            if !manifest.exists() {
                return Ok(None);
            }
            Err(BootstrapError::new(
                self.id(),
                manifest,
                std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed workspace"),
            ))
        }
    }

    #[test]
    fn observe_covers_root_nested_member_explicit_config_and_no_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        let sibling_temp = tempfile::tempdir().unwrap();
        let sibling_root = AbsoluteSystemPathBuf::try_from(sibling_temp.path()).unwrap();
        let external_temp = tempfile::tempdir().unwrap();
        let external_config = AbsoluteSystemPathBuf::try_from(external_temp.path())
            .unwrap()
            .join_component("selected.json");
        external_config.create_with_contents("{}").unwrap();

        // No manifest at an isolated root.
        let empty = RepositoryBootstrap::new(Registry::default())
            .observe(&root)
            .unwrap();
        assert_eq!(empty.root(), &*root);
        assert!(!empty.is_repository());
        assert!(!empty.is_workspace());
        assert!(!empty.owns(&root).unwrap());
        assert!(empty.root_package_json().is_none());
        let missing_err = empty.into_graph_parts().unwrap_err();
        assert!(matches!(
            missing_err,
            crate::package_json::Error::Io { ref source, .. }
                if source.kind() == std::io::ErrorKind::NotFound
        ));

        // Native root without package.json + displaced explicit config does not
        // reanchor root.
        write(&root, "fourth.workspace", "member\n");
        let inventories = Arc::new(AtomicUsize::new(0));
        let registry = Registry::default().with_adapter(Arc::new(FourthAdapter {
            inventories: inventories.clone(),
        }));
        let native_only = RepositoryBootstrap::new(registry.clone())
            .with_config_path(external_config.clone())
            .observe(&root)
            .unwrap();
        assert_eq!(native_only.root(), &*root);
        assert!(native_only.is_repository());
        assert!(native_only.is_workspace());
        assert!(native_only.owns(&root).unwrap());
        assert!(native_only.owns(&root.join_component("member")).unwrap());
        assert!(
            native_only
                .owns(&AbsoluteSystemPathBuf::from_unknown(&root, "member/src"))
                .unwrap()
        );
        assert!(!native_only.owns(&root.join_component("unrelated")).unwrap());
        assert!(!native_only.owns(&sibling_root).unwrap());
        assert!(native_only.root_package_json().is_none());
        assert_eq!(
            native_only.contributor_plan().config_path(),
            Some(&*external_config)
        );
        let (js_pkg, plan) = native_only.into_graph_parts().unwrap();
        assert!(js_pkg.is_none());
        assert_eq!(plan.root(), &*root);
        assert_eq!(plan.config_path(), Some(&*external_config));

        // Incidental root package.json stays non-participating beside a native
        // workspace.
        write(
            &root,
            "package.json",
            r#"{"name":"incidental","private":true}"#,
        );
        let with_incidental = RepositoryBootstrap::new(registry.clone())
            .observe(&root)
            .unwrap();
        assert!(with_incidental.is_workspace());
        assert!(with_incidental.root_package_json().is_none());
        let (js_pkg, resolved, _) = with_incidental.into_graph_parts_with_javascript().unwrap();
        assert!(js_pkg.is_none());
        assert!(resolved.is_none());

        // Participating root package.json joins the graph alongside native workspaces.
        write(
            &root,
            "package.json",
            r#"{"name":"mixed","packageManager":"npm@10.0.0"}"#,
        );
        let with_participating = RepositoryBootstrap::new(registry.clone())
            .observe(&root)
            .unwrap();
        assert_eq!(
            with_participating
                .root_package_json()
                .and_then(|pkg| pkg.name.as_deref())
                .map(String::as_str),
            Some("mixed")
        );
        let (js_pkg, resolved, _) = with_participating
            .into_graph_parts_with_javascript()
            .unwrap();
        assert_eq!(
            js_pkg
                .as_ref()
                .and_then(|pkg| pkg.name.as_deref())
                .map(String::as_str),
            Some("mixed")
        );
        assert_eq!(
            resolved.unwrap().package_manager(),
            &crate::package_manager::JsPackageManager::npm()
        );

        // Malformed root package.json propagates a package.json error.
        write(&root, "package.json", "{");
        assert!(matches!(
            RepositoryBootstrap::new(registry).observe(&root),
            Err(RootObservationError::PackageJson(_))
        ));

        // Invalid enabled native workspace marker propagates BootstrapError with exact
        // path, both with and without an incidental root package.json.
        let failing_registry = Registry::default().with_adapter(Arc::new(FailingFourthAdapter));
        for has_package_json in [false, true] {
            if has_package_json {
                write(&root, "package.json", r#"{"name":"incidental"}"#);
            } else {
                std::fs::remove_file(root.join_component("package.json")).unwrap();
            }
            let err = RepositoryBootstrap::new(failing_registry.clone())
                .observe(&root)
                .unwrap_err();
            match err {
                RootObservationError::Bootstrap(bootstrap_err) => {
                    assert_eq!(bootstrap_err.toolchain, ToolchainId::new("fourth"));
                    assert_eq!(bootstrap_err.path, root.join_component("fourth.workspace"));
                    assert!(bootstrap_err.to_string().contains("fourth workspace at "));
                }
                other => panic!("expected Bootstrap error, got {other:?}"),
            }
        }
    }
}
