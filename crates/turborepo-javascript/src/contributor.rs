use std::{collections::HashMap, sync::Arc};

use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf,
};
use turborepo_lockfiles::Lockfile;
use turborepo_repository::{
    bootstrap::javascript::ResolvedJavaScript,
    discovery::{self, CachingPackageDiscovery, PackageDiscovery},
    external_resolution::ExternalResolutionDomain,
    knowledge::{RelationshipKnowledge, RepositoryKnowledge},
    package_graph::{ResolutionError, dep_splitter::classify_manifests},
    package_json::{FileSystemPackageJsonLoader, PackageJson, PackageJsonLoader},
    package_manager::JsPackageManager,
    prune_knowledge::PruneDomain,
    repo_files::RepoFiles,
    resolution_diff::ResolutionDiff,
    toolchain::{
        DiscoverPackageScopesFuture, DiscoverPackagesFuture, DiscoveredPackage,
        DiscoveredPackageScopes, DiscoveredPackages, Error, JavaScriptToolchain, WorkspaceRoot,
    },
};

use crate::{
    prune::JavaScriptPruneKnowledge,
    resolution::{knowledge_resolution_domain, resolution_differ, warn_lockfile_read_error},
};

/// Below this many workspaces, JavaScript discovery parses `package.json`
/// manifests on the calling thread instead of the rayon pool.
const PARALLEL_MANIFEST_PARSE_MIN_WORKSPACES: usize = 32;

/// The JavaScript contributor: packages discovered from `package.json`
/// manifests.
///
/// Wraps a [`PackageDiscovery`] strategy (local filesystem walk,
/// daemon-backed, or a composition) — the strategy decides *how* manifests
/// are found, the contributor owns *what a JavaScript package is*: it either
/// loads and parses discovered manifests or accepts typed pre-parsed manifests,
/// then attaches the same JavaScript package contract to both paths.
pub struct JavaScriptContributor {
    discovery: CachingPackageDiscovery,
    repo_root: AbsoluteSystemPathBuf,
    known_package_manager: Option<JsPackageManager>,
    resolved_javascript: Option<ResolvedJavaScript>,
    package_json_loader: Arc<dyn PackageJsonLoader>,
    root_package_json: Option<PackageJson>,
    /// Whether discovery reads the lockfile and computes each package's
    /// external versions. Graphs built without external dependencies skip it.
    resolve_external_dependencies: bool,
    /// A caller-supplied lockfile
    /// (`PackageGraphBuilder::with_lockfile`) used instead of reading the
    /// repository's lockfile.
    injected_lockfile: Option<Arc<dyn Lockfile>>,
    /// The lockfile the most recent discovery resolved against.
    ///
    /// Known debt (see module docs): the package graph builder keeps its
    /// remaining lockfile consumers — workspace links and the changed-lockfile
    /// comparison — until JavaScript facts move to one graph view.
    lockfile: std::sync::Mutex<Option<Arc<dyn Lockfile>>>,
    /// The workspace manifests from the most recent discovery, keyed by their
    /// repository-relative path. The package graph builder still classifies the
    /// root manifest's dependencies itself, and that rule needs each
    /// workspace's declared version — documented debt, see the module docs.
    workspace_manifests: std::sync::Mutex<Arc<HashMap<AnchoredSystemPathBuf, PackageJson>>>,
    /// The original manifest text captured with the same discovery, keyed by
    /// repository-relative path, for generation-owned prune planning.
    workspace_manifest_contents: std::sync::Mutex<Arc<HashMap<AnchoredSystemPathBuf, String>>>,
    repo_files: RepoFiles,
}

type LockfileRead = Result<Box<dyn Lockfile>, turborepo_repository::package_manager::Error>;

impl JavaScriptContributor {
    pub fn new(
        discovery: CachingPackageDiscovery,
        repo_root: AbsoluteSystemPathBuf,
        known_package_manager: Option<JsPackageManager>,
        root_package_json: Option<PackageJson>,
    ) -> Self {
        Self {
            discovery,
            repo_root,
            known_package_manager,
            resolved_javascript: None,
            package_json_loader: Arc::new(FileSystemPackageJsonLoader),
            root_package_json,
            resolve_external_dependencies: true,
            injected_lockfile: None,
            lockfile: std::sync::Mutex::new(None),
            workspace_manifests: std::sync::Mutex::new(Arc::default()),
            workspace_manifest_contents: std::sync::Mutex::new(Arc::default()),
            repo_files: RepoFiles::new(),
        }
    }

    /// The workspace manifests parsed by the most recent discovery, keyed by
    /// their repository-relative path.
    ///
    /// Known debt (see module docs): the package graph builder classifies the
    /// root manifest's dependencies against the workspace set, which needs each
    /// workspace's declared version to resolve a workspace specifier.
    pub fn workspace_manifests(&self) -> Arc<HashMap<AnchoredSystemPathBuf, PackageJson>> {
        self.workspace_manifests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn workspace_manifest_contents(&self) -> Arc<HashMap<AnchoredSystemPathBuf, String>> {
        self.workspace_manifest_contents
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn with_repo_files(mut self, repo_files: RepoFiles) -> Self {
        self.repo_files = repo_files;
        self
    }

    pub fn with_resolved_javascript(mut self, resolved: Option<ResolvedJavaScript>) -> Self {
        self.resolved_javascript = resolved;
        self
    }

    pub fn with_package_json_loader(mut self, loader: Arc<dyn PackageJsonLoader>) -> Self {
        self.package_json_loader = loader;
        self
    }

    /// Use a caller-supplied lockfile instead of reading the repository's.
    pub fn with_lockfile(mut self, lockfile: Option<Arc<dyn Lockfile>>) -> Self {
        self.injected_lockfile = lockfile;
        self
    }

    /// Whether discovery reads the lockfile and computes each package's
    /// external versions.
    pub fn with_external_dependencies(mut self, resolve: bool) -> Self {
        self.resolve_external_dependencies = resolve;
        self
    }

    /// The lockfile the most recent discovery resolved against.
    pub fn lockfile(&self) -> Option<Arc<dyn Lockfile>> {
        self.lockfile
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set_lockfile(&self, lockfile: Option<Arc<dyn Lockfile>>) {
        *self
            .lockfile
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = lockfile;
    }

    /// The repository's JavaScript package manager.
    ///
    /// Known debt (see module docs): dependency splitting and the changed
    /// lockfile comparison in the package graph builder are not yet trait
    /// concerns, so they reach into the JavaScript toolchain directly for this.
    pub async fn package_manager(&self) -> Result<JsPackageManager, discovery::Error> {
        match self.known_package_manager.as_ref() {
            Some(package_manager) => Ok(*package_manager),
            None => Ok(self.discovery.discover_packages().await?.package_manager),
        }
    }

    pub async fn workspace_root(&self) -> Result<WorkspaceRoot, Error> {
        let package_manager = self.package_manager().await?;
        Ok(WorkspaceRoot::new(
            package_manager.command(),
            self.repo_root.clone(),
        ))
    }

    /// Starts the lockfile read on its own thread so it overlaps package
    /// discovery and manifest parsing, as the graph builder's read did.
    fn start_lockfile_read(&self) -> Option<std::thread::JoinHandle<LockfileRead>> {
        if !self.resolve_external_dependencies || self.injected_lockfile.is_some() {
            return None;
        }
        let package_manager = self.known_package_manager?;
        let root_package_json = self.root_package_json.clone()?;
        let repo_root = self.repo_root.clone();
        let repo_files = self.repo_files.clone();
        let globs = self
            .resolved_javascript
            .as_ref()
            .and_then(ResolvedJavaScript::workspace_globs)
            .cloned();
        std::thread::Builder::new()
            .name("javascript-lockfile".to_string())
            .spawn(move || {
                package_manager.read_lockfile_with_globs(
                    &repo_root,
                    &root_package_json,
                    &repo_files,
                    globs.as_ref(),
                )
            })
            .ok()
    }

    /// The lockfile this observation resolves against: the caller's, the
    /// overlapping read, or a read now that the package manager is known.
    /// `None` when the lockfile could not be read or parsed.
    fn resolve_lockfile(
        &self,
        package_manager: &JsPackageManager,
        pending: Option<std::thread::JoinHandle<LockfileRead>>,
    ) -> Option<Arc<dyn Lockfile>> {
        if !self.resolve_external_dependencies {
            return None;
        }
        if let Some(lockfile) = self.injected_lockfile.clone() {
            return Some(lockfile);
        }
        let read = match pending {
            Some(handle) => turborepo_blocking::block_in_place(|| {
                handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            }),
            None => {
                let root_package_json = self.root_package_json.as_ref()?;
                let globs = self
                    .resolved_javascript
                    .as_ref()
                    .and_then(ResolvedJavaScript::workspace_globs);
                package_manager.read_lockfile_with_globs(
                    &self.repo_root,
                    root_package_json,
                    &self.repo_files,
                    globs,
                )
            }
        };
        match read {
            Ok(lockfile) => Some(Arc::from(lockfile)),
            Err(error) => {
                warn_lockfile_read_error(package_manager, &self.repo_root, error);
                None
            }
        }
    }

    /// Completes one observation: joins the overlapping lockfile read (or
    /// reads now that the package manager is known) and retains the lockfile
    /// for the graph's external-version computation.
    fn finish_observation(
        &self,
        package_manager: &JsPackageManager,
        packages: Vec<DiscoveredPackage>,
        pending_lockfile: Option<std::thread::JoinHandle<LockfileRead>>,
    ) -> DiscoveredPackages {
        let lockfile = self.resolve_lockfile(package_manager, pending_lockfile);
        self.set_lockfile(lockfile);
        let workspace_root = WorkspaceRoot::new(package_manager.command(), self.repo_root.clone());
        DiscoveredPackages::new(packages, vec![workspace_root])
    }

    /// Computes this contributor's external resolution domain: the external
    /// versions each JavaScript package resolves to through the lockfile
    /// discovery read.
    ///
    /// Membership and classified relationships only exist once every
    /// contributor's scopes are known, so the graph asks the contributor for
    /// its domain during assembly rather than during discovery.
    pub fn external_resolution_domain(
        &self,
        knowledge: &RepositoryKnowledge,
        relationships: &RelationshipKnowledge,
        package_manager: &JsPackageManager,
    ) -> Result<ExternalResolutionDomain, ResolutionError> {
        let definition_source = AnchoredSystemPathBuf::try_from(package_manager.lockfile_name())
            .map_err(|error| ResolutionError::from(error.to_string()))?;
        let lockfile = self.lockfile();
        turborepo_blocking::block_in_place(|| {
            knowledge_resolution_domain(
                &self.repo_root,
                knowledge,
                relationships,
                lockfile.as_deref(),
                definition_source,
            )
        })
    }

    /// Converts parsed manifests into JavaScript packages: each manifest's
    /// dependencies are classified against the discovered workspaces and its
    /// `scripts` become its native tasks.
    fn packages_from_manifests(
        &self,
        package_manager: &JsPackageManager,
        manifests: Vec<(AbsoluteSystemPathBuf, PackageJson, String)>,
    ) -> Vec<DiscoveredPackage> {
        let package_manager = package_manager.with_resolved_nub_lockfile(&self.repo_root);
        let (link_workspace_packages, catalogs) = match &self.resolved_javascript {
            Some(resolved) => {
                let settings = resolved.pnpm_settings();
                (
                    package_manager.link_workspace_packages_resolved(&self.repo_root, settings),
                    package_manager.read_catalogs_resolved(&self.repo_root, settings),
                )
            }
            None => (
                package_manager.link_workspace_packages(&self.repo_root, &self.repo_files),
                package_manager.read_catalogs(&self.repo_root, &self.repo_files),
            ),
        };
        let relative_paths: Vec<AnchoredSystemPathBuf> = manifests
            .iter()
            .map(|(manifest_path, _, _)| {
                AnchoredSystemPathBuf::relative_path_between(&self.repo_root, manifest_path)
            })
            .collect();
        let inputs: Vec<(&AnchoredSystemPath, &PackageJson)> = relative_paths
            .iter()
            .zip(manifests.iter())
            .map(|(path, (_, package_json, _))| (path.as_ref(), package_json))
            .collect();
        let contents: Vec<&str> = manifests
            .iter()
            .map(|(_, _, contents)| contents.as_str())
            .collect();
        self.record_workspace_manifests(&inputs, &contents);
        let classified = classify_manifests(
            &self.repo_root,
            &inputs,
            self.root_package_json.as_ref(),
            link_workspace_packages,
            catalogs.as_ref(),
        );
        manifests
            .into_iter()
            .zip(classified)
            .map(|((manifest_path, descriptor, _), relationships)| {
                let name = descriptor.name.as_ref().map(|name| name.as_inner().clone());
                let name_source = descriptor
                    .name
                    .as_ref()
                    .filter(|source| name.as_deref() == Some(source.as_str()))
                    .map(|source| source.to(()));
                let tasks = turborepo_repository::native_tasks::observation_from_package_json(
                    name.clone().unwrap_or_default(),
                    &descriptor,
                )
                .tasks;
                let package = DiscoveredPackage::package(name, manifest_path)
                    .with_native_relationships(relationships)
                    .with_native_tasks(tasks)
                    .with_task_contract(
                        turborepo_repository::task_contracts::ScopeTaskContract::javascript(),
                    );
                match name_source {
                    Some(name_source) => package.with_name_source(name_source),
                    None => package,
                }
            })
            .collect()
    }

    /// Retains what this discovery read, so graph construction can resolve a
    /// workspace specifier against the workspace's declared version.
    fn record_workspace_manifests(
        &self,
        inputs: &[(&AnchoredSystemPath, &PackageJson)],
        contents: &[&str],
    ) {
        let parsed = inputs
            .iter()
            .map(|(path, package_json)| ((*path).to_owned(), (*package_json).clone()))
            .collect();
        *self
            .workspace_manifests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(parsed);
        let captured = inputs
            .iter()
            .zip(contents)
            .map(|((path, _), contents)| ((*path).to_owned(), (*contents).to_owned()))
            .collect();
        *self
            .workspace_manifest_contents
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(captured);
    }

    /// Converts typed pre-parsed manifests into the same package and workspace
    /// observations as filesystem discovery, including explicit JS contracts.
    pub async fn discover_preparsed_packages(
        &self,
        package_jsons: std::collections::HashMap<AbsoluteSystemPathBuf, PackageJson>,
    ) -> Result<DiscoveredPackages, Error> {
        let pending_lockfile = self.start_lockfile_read();
        let package_manager = self.package_manager().await?;
        let manifests = package_jsons
            .into_iter()
            .map(|(path, package_json)| {
                let contents = path
                    .read_to_string()
                    .unwrap_or_else(|_| serde_json::to_string(&package_json).unwrap_or_default());
                (path, package_json, contents)
            })
            .collect();
        let packages = turborepo_blocking::block_in_place(|| {
            self.packages_from_manifests(&package_manager, manifests)
        });
        Ok(self.finish_observation(&package_manager, packages, pending_lockfile))
    }
}

impl JavaScriptContributor {
    pub async fn discover_packages(&self) -> Result<DiscoveredPackages, Error> {
        {
            use tracing::Instrument;
            let pending_lockfile = self.start_lockfile_read();
            let response = self
                .discovery
                .discover_packages()
                .instrument(tracing::info_span!("workspace_discovery"))
                .await?;
            let package_manager = match self.known_package_manager.as_ref() {
                Some(known) if known.command() != response.package_manager.command() => {
                    return Err(discovery::Error::InvalidResponse(format!(
                        "package manager family `{}` does not match authoritative family `{}`",
                        response.package_manager.command(),
                        known.command()
                    ))
                    .into());
                }
                Some(known) => *known,
                None => response.package_manager,
            };
            let packages = {
                let _span = tracing::info_span!("manifest_parse").entered();
                turborepo_blocking::block_in_place(|| {
                    let parse = |workspace: discovery::WorkspaceData| -> Result<_, Error> {
                        let (package_json, _) = workspace.into_paths();
                        let (descriptor, contents) =
                            self.package_json_loader.load_with_contents(&package_json)?;
                        Ok((package_json, descriptor, contents))
                    };
                    let manifests =
                        if response.workspaces.len() < PARALLEL_MANIFEST_PARSE_MIN_WORKSPACES {
                            response
                                .workspaces
                                .into_iter()
                                .map(parse)
                                .collect::<Result<Vec<_>, Error>>()
                        } else {
                            use rayon::prelude::*;
                            response
                                .workspaces
                                .into_par_iter()
                                .map(parse)
                                .collect::<Result<Vec<_>, Error>>()
                        }?;
                    Ok::<_, Error>(self.packages_from_manifests(&package_manager, manifests))
                })?
            };
            Ok(self.finish_observation(&package_manager, packages, pending_lockfile))
        }
    }

    /// JavaScript discovery parses already-located `package.json` manifests
    /// in-process, so its scope inventory is a projection of its full
    /// observation: same scopes, same workspace roots, no subprocesses.
    pub async fn discover_package_scopes(&self) -> Result<DiscoveredPackageScopes, Error> {
        let output = self.discover_packages().await?;
        Ok(DiscoveredPackageScopes::from_full_observation(
            output.packages(),
            output.workspace_roots(),
        ))
    }
}

impl JavaScriptToolchain for JavaScriptContributor {
    fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
        Box::pin(async move { JavaScriptContributor::discover_packages(self).await })
    }

    fn discover_package_scopes(&self) -> DiscoverPackageScopesFuture<'_> {
        Box::pin(async move { JavaScriptContributor::discover_package_scopes(self).await })
    }

    fn discover_preparsed_packages(
        &self,
        package_jsons: HashMap<AbsoluteSystemPathBuf, PackageJson>,
    ) -> DiscoverPackagesFuture<'_> {
        Box::pin(async move {
            JavaScriptContributor::discover_preparsed_packages(self, package_jsons).await
        })
    }

    fn package_manager(
        &self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<JsPackageManager, discovery::Error>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async move { JavaScriptContributor::package_manager(self).await })
    }

    fn workspace_root(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<WorkspaceRoot, Error>> + Send + '_>,
    > {
        Box::pin(async move { JavaScriptContributor::workspace_root(self).await })
    }

    fn lockfile(&self) -> Option<Arc<dyn Lockfile>> {
        JavaScriptContributor::lockfile(self)
    }

    fn workspace_manifests(&self) -> Arc<HashMap<AnchoredSystemPathBuf, PackageJson>> {
        JavaScriptContributor::workspace_manifests(self)
    }

    fn workspace_manifest_contents(&self) -> Arc<HashMap<AnchoredSystemPathBuf, String>> {
        JavaScriptContributor::workspace_manifest_contents(self)
    }

    fn external_resolution_domain(
        &self,
        knowledge: &RepositoryKnowledge,
        relationships: &RelationshipKnowledge,
        package_manager: &JsPackageManager,
    ) -> Result<ExternalResolutionDomain, ResolutionError> {
        JavaScriptContributor::external_resolution_domain(
            self,
            knowledge,
            relationships,
            package_manager,
        )
    }

    fn resolution_differ(
        &self,
        package_manager: JsPackageManager,
        root_package_json: PackageJson,
        knowledge: &RepositoryKnowledge,
        relationships: &RelationshipKnowledge,
        lockfile: Option<Arc<dyn Lockfile>>,
    ) -> Arc<dyn ResolutionDiff> {
        Arc::new(resolution_differ(
            package_manager,
            root_package_json,
            knowledge,
            relationships,
            lockfile,
        ))
    }

    fn prune_domain(
        &self,
        repo_root: &AbsoluteSystemPath,
        knowledge: &RepositoryKnowledge,
        relationships: &RelationshipKnowledge,
        package_manager: &JsPackageManager,
        root_package_json: &PackageJson,
        workspace_manifest_contents: Option<&HashMap<AnchoredSystemPathBuf, String>>,
        lockfile: Option<Arc<dyn Lockfile>>,
        resolution_domain: Option<&ExternalResolutionDomain>,
    ) -> Arc<dyn PruneDomain> {
        Arc::new(JavaScriptPruneKnowledge::new(
            repo_root,
            knowledge,
            relationships,
            package_manager,
            root_package_json,
            workspace_manifest_contents,
            lockfile,
            resolution_domain,
        ))
    }
}

#[cfg(test)]
mod tests {
    use turborepo_repository::{
        discovery::LocalPackageDiscovery,
        relationships::{DependencyKind, Relationship, RelationshipTarget},
        test_support::{
            StaticPackageDiscovery, assert_conformance_dependencies, assert_conformance_scopes,
            ecosystem_conformance_cases, materialize_conformance_files,
        },
        toolchain::ToolchainId,
    };

    use super::*;

    #[tokio::test]
    async fn javascript_matches_shared_ecosystem_conformance_cases() {
        for case in ecosystem_conformance_cases("javascript") {
            let temp = tempfile::tempdir().unwrap();
            let repo_root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
            materialize_conformance_files(&repo_root, &case.files).unwrap();
            let discovery = CachingPackageDiscovery::new(LocalPackageDiscovery::new(
                repo_root.clone(),
                JsPackageManager::npm(),
            ));
            let toolchain = JavaScriptContributor::new(
                discovery,
                repo_root.clone(),
                Some(JsPackageManager::npm()),
                Some(PackageJson::load(&repo_root.join_component("package.json")).unwrap()),
            );
            let scopes = toolchain.discover_package_scopes().await.unwrap();
            assert_conformance_scopes(&case, &repo_root, &scopes);
            if case.expected.dependencies.is_some() {
                let packages = toolchain.discover_packages().await.unwrap();
                let dependencies = packages
                    .packages()
                    .iter()
                    .filter_map(|package| {
                        let parts = package.clone().into_parts();
                        let name = parts.name?;
                        let dependencies = parts
                            .native_relationships
                            .iter()
                            .filter_map(|relationship| match relationship.target() {
                                RelationshipTarget::Internal(name) => Some(name.clone()),
                                _ => None,
                            })
                            .collect();
                        Some((name, dependencies))
                    })
                    .collect();
                assert_conformance_dependencies(&case, dependencies);
            }
        }
    }

    #[tokio::test]
    async fn javascript_discovery_reports_only_the_base_canonical_manager_root() {
        let tempdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let package_root = repo_root.join_components(&["packages", "app"]);
        std::fs::create_dir_all(package_root.as_std_path()).unwrap();
        let package_json = package_root.join_component("package.json");
        package_json
            .create_with_contents(r#"{"name":"app"}"#)
            .unwrap();
        let toolchain = JavaScriptContributor::new(
            CachingPackageDiscovery::new(StaticPackageDiscovery::from(
                discovery::DiscoveryResponse {
                    workspaces: vec![discovery::WorkspaceData::new(package_json, None).unwrap()],
                    package_manager: JsPackageManager::pnpm6(),
                },
            )),
            repo_root.clone(),
            None,
            None,
        );

        let discovered = toolchain.discover_packages().await.unwrap();
        assert_eq!(discovered.packages().len(), 1);
        assert_eq!(discovered.workspace_roots().len(), 1);
        assert_eq!(discovered.workspace_roots()[0].kind(), "pnpm");
        assert_eq!(discovered.workspace_roots()[0].path(), repo_root.as_ref());
        let contract = discovered.packages()[0]
            .clone()
            .into_parts()
            .task_contract
            .expect("JavaScript discovery supplies its task contract");
        assert_eq!(contract.toolchain(), Some(&ToolchainId::JAVASCRIPT));
        assert_eq!(
            contract.command_map_argv(&[("javascript".into(), vec!["node".into()])]),
            Some(vec!["node".into()])
        );
    }

    #[tokio::test]
    async fn javascript_discovery_classifies_relationships_and_scripts_into_tasks() {
        let tempdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let app_root = repo_root.join_components(&["packages", "app"]);
        let lib_root = repo_root.join_components(&["packages", "lib"]);
        std::fs::create_dir_all(app_root.as_std_path()).unwrap();
        std::fs::create_dir_all(lib_root.as_std_path()).unwrap();
        let app_json = app_root.join_component("package.json");
        let lib_json = lib_root.join_component("package.json");
        app_json
            .create_with_contents(
                r#"{"name":"app","version":"1.0.0","dependencies":{"lib":"workspace:*","react":"^18.0.0"},"scripts":{"build":"next build"}}"#,
            )
            .unwrap();
        lib_json
            .create_with_contents(r#"{"name":"lib","version":"1.0.0"}"#)
            .unwrap();
        let toolchain = JavaScriptContributor::new(
            CachingPackageDiscovery::new(StaticPackageDiscovery::from(
                discovery::DiscoveryResponse {
                    workspaces: vec![
                        discovery::WorkspaceData::new(app_json, None).unwrap(),
                        discovery::WorkspaceData::new(lib_json, None).unwrap(),
                    ],
                    package_manager: JsPackageManager::pnpm6(),
                },
            )),
            repo_root.clone(),
            None,
            None,
        );

        let discovered = toolchain.discover_packages().await.unwrap();
        let app = discovered
            .packages()
            .iter()
            .find(|package| package.name() == Some("app"))
            .unwrap()
            .clone()
            .into_parts();
        assert_eq!(
            app.native_relationships,
            vec![
                Relationship::internal("lib", DependencyKind::Production),
                Relationship::new(
                    "react",
                    DependencyKind::Production,
                    RelationshipTarget::UnresolvedExternal {
                        name: "react".to_string(),
                        specifier: "^18.0.0".to_string(),
                    },
                ),
            ]
        );
        let tasks = app
            .native_tasks
            .expect("JavaScript discovery supplies native tasks");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].name(), "build");
        assert_eq!(tasks[0].display(), Some("next build"));

        let lib = discovered
            .packages()
            .iter()
            .find(|package| package.name() == Some("lib"))
            .unwrap()
            .clone()
            .into_parts();
        assert!(lib.native_relationships.is_empty());
    }
}
