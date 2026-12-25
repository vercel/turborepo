#[cfg(test)]
use std::io::ErrorKind;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_lockfiles::Lockfile;

use crate::{
    bootstrap::{
        ContributorPlan, Registry, RepositoryBootstrap, RootObservation, RootObservationError,
        javascript::ResolvedJavaScript,
    },
    package_graph::{self, LazyPackageGraph, PackageGraph, PackageGraphBuilder},
    package_json::PackageJson,
    package_manager::JsPackageManager,
    repo_files::RepoFiles,
    toolchain::{ProbeEnv, ToolchainId},
};

/// Settings for building a package graph from a root observation.
#[derive(Default)]
pub struct LoadOptions {
    repo_files: RepoFiles,
    single_package: bool,
    allow_no_package_manager: bool,
    skip_external_dependencies: bool,
    prefetch_contributors: bool,
    package_manager: Option<JsPackageManager>,
    lockfile: Option<Box<dyn Lockfile>>,
    package_jsons: Option<HashMap<AbsoluteSystemPathBuf, PackageJson>>,
}

impl LoadOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_repo_files(mut self, repo_files: RepoFiles) -> Self {
        self.repo_files = repo_files;
        self
    }

    pub fn with_single_package_mode(mut self, single_package: bool) -> Self {
        self.single_package = single_package;
        self
    }

    pub fn with_allow_no_package_manager(mut self, allow_no_package_manager: bool) -> Self {
        self.allow_no_package_manager = allow_no_package_manager;
        self
    }

    pub fn without_external_dependencies(mut self) -> Self {
        self.skip_external_dependencies = true;
        self
    }

    pub fn with_contributor_prefetch(mut self, prefetch_contributors: bool) -> Self {
        self.prefetch_contributors = prefetch_contributors;
        self
    }

    pub fn with_package_manager(mut self, package_manager: JsPackageManager) -> Self {
        self.package_manager = Some(package_manager);
        self
    }

    pub fn with_lockfile(mut self, lockfile: Box<dyn Lockfile>) -> Self {
        self.lockfile = Some(lockfile);
        self
    }

    /// Supply parsed workspace manifests instead of reading them during graph
    /// construction. The map's key paths define the JavaScript workspaces.
    pub fn with_package_jsons(
        mut self,
        package_jsons: HashMap<AbsoluteSystemPathBuf, PackageJson>,
    ) -> Self {
        self.package_jsons = Some(package_jsons);
        self
    }
}

#[derive(Clone)]
struct LoadedRoot {
    plan: ContributorPlan,
    javascript: Option<ResolvedJavaScript>,
}

#[derive(Clone, Default)]
pub struct RepositoryLoader {
    registry: Registry,
    // Compatibility for load_root_package_json -> configure callers. Explicit
    // run/watch paths move the observation directly instead. Each load revalidates.
    loaded_plans: Arc<Mutex<HashMap<AbsoluteSystemPathBuf, LoadedRoot>>>,
    probe_env: ProbeEnv,
}

impl std::fmt::Debug for RepositoryLoader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepositoryLoader")
            .field(
                "enabled_ids",
                &self.registry.enabled_ids().collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl RepositoryLoader {
    pub fn new(future_flags: &impl serde::Serialize) -> Self {
        Self {
            registry: Registry::from_flags(future_flags),
            loaded_plans: Default::default(),
            probe_env: ProbeEnv::default(),
        }
    }

    pub fn with_probe_env(mut self, probe_env: ProbeEnv) -> Self {
        self.probe_env = probe_env;
        self
    }

    pub fn probe_env(&self) -> &ProbeEnv {
        &self.probe_env
    }

    /// Rebuilds the feature set for `future_flags` while preserving the
    /// managed-tool probe environment across watch reloads.
    pub fn with_future_flags(&self, future_flags: &impl serde::Serialize) -> Self {
        Self::new(future_flags).with_probe_env(self.probe_env.clone())
    }

    /// Whether the ecosystem with this id is switched on by these flags.
    pub fn is_enabled(&self, id: &ToolchainId) -> bool {
        self.registry.is_enabled(id)
    }

    /// Load the JavaScript root, validating every enabled native root as well.
    /// A missing package.json is valid only for a recognized native workspace;
    /// merely having a native manifest (or enabling its flag) is insufficient.
    #[allow(
        clippy::result_large_err,
        reason = "preserve the repository's typed package graph diagnostics"
    )]
    pub fn load_root_package_json(
        &self,
        repo_root: &AbsoluteSystemPath,
    ) -> Result<Option<PackageJson>, package_graph::Error> {
        // Invalidate before observing so failed revalidation cannot leave a
        // stale successful plan available to configure.
        self.loaded_plans
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(repo_root);
        let (package_json, javascript, plan) = self
            .observe_root(repo_root)?
            .into_graph_parts_with_javascript()?;
        self.loaded_plans
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(repo_root.to_owned(), LoadedRoot { plan, javascript });
        Ok(package_json)
    }

    /// Explicit generation boundary: revalidate roots using this feature set.
    /// Recreate the feature set when configuration flags change. The caller
    /// must use the returned plan, not independently probe again.
    #[allow(
        clippy::result_large_err,
        reason = "preserve the repository's typed package graph diagnostics"
    )]
    pub fn observe_root(
        &self,
        repo_root: &AbsoluteSystemPath,
    ) -> Result<RootObservation, package_graph::Error> {
        RepositoryBootstrap::new(self.registry.clone())
            .observe(repo_root)
            .map_err(|error| match error {
                RootObservationError::Bootstrap(error) => error.into(),
                RootObservationError::PackageJson(error) => error.into(),
            })
    }

    pub fn configure_with_plan<'a>(
        &self,
        builder: PackageGraphBuilder<'a>,
        plan: &ContributorPlan,
    ) -> PackageGraphBuilder<'a> {
        builder
            .with_probe_env(self.probe_env.clone())
            .with_bootstrap_plan(plan)
    }

    pub fn configure<'a>(&self, builder: PackageGraphBuilder<'a>) -> PackageGraphBuilder<'a> {
        let builder = builder.with_probe_env(self.probe_env.clone());
        let plans = self
            .loaded_plans
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match plans.get(builder.repository_root()) {
            Some(loaded) => builder
                .with_bootstrap_plan(&loaded.plan)
                .with_resolved_javascript(loaded.javascript.clone()),
            None => builder.with_bootstrap_registry(&self.registry),
        }
    }

    /// Build a full package graph from a previously observed root.
    #[allow(
        clippy::result_large_err,
        reason = "preserve the repository's typed package graph diagnostics"
    )]
    pub async fn load(
        &self,
        observation: RootObservation,
        options: LoadOptions,
    ) -> Result<PackageGraph, package_graph::Error> {
        let (root_package_json, resolved_javascript, plan) =
            observation.into_graph_parts_with_javascript()?;
        self.builder_from_plan(&plan, root_package_json, resolved_javascript, options)
            .build()
            .await
    }

    /// Build a package graph from inventory-only native observations, retaining
    /// the plan for later authoritative loading.
    #[allow(
        clippy::result_large_err,
        reason = "preserve the repository's typed package graph diagnostics"
    )]
    pub async fn load_lazy(
        &self,
        observation: RootObservation,
        options: LoadOptions,
    ) -> Result<LazyPackageGraph, package_graph::Error> {
        let (root_package_json, resolved_javascript, plan) =
            observation.into_graph_parts_with_javascript()?;
        self.builder_from_plan(&plan, root_package_json, resolved_javascript, options)
            .build_lazy()
            .await
    }

    fn builder_from_plan<'a>(
        &self,
        plan: &'a ContributorPlan,
        root_package_json: Option<PackageJson>,
        resolved_javascript: Option<ResolvedJavaScript>,
        options: LoadOptions,
    ) -> PackageGraphBuilder<'a> {
        let LoadOptions {
            repo_files,
            single_package,
            allow_no_package_manager,
            skip_external_dependencies,
            prefetch_contributors,
            package_manager,
            lockfile,
            package_jsons,
        } = options;
        let mut builder = PackageGraphBuilder::new_optional(plan.root(), root_package_json)
            .with_repo_files(repo_files)
            .with_resolved_javascript(resolved_javascript)
            .with_allow_no_package_manager(allow_no_package_manager)
            .with_single_package_mode(single_package)
            .with_package_jsons(package_jsons);
        if let Some(package_manager) = package_manager {
            builder = builder.with_package_manager(package_manager);
        }
        if let Some(lockfile) = lockfile {
            builder = builder.with_lockfile(Some(lockfile));
        }
        if skip_external_dependencies {
            builder = builder.without_external_dependencies();
        }
        self.configure_with_plan(builder, plan)
            .with_contributor_prefetch(prefetch_contributors)
    }
}

#[cfg(test)]
mod tests {
    use turborepo_turbo_json::FutureFlags;

    use super::*;

    fn all_native_features() -> RepositoryLoader {
        RepositoryLoader::new(&FutureFlags {
            experimental_cargo_workspaces: true,
            experimental_python_workspaces: true,
            experimental_go_workspaces: true,
            ..FutureFlags::default()
        })
    }

    struct CountingBootstrap {
        probes: Arc<std::sync::atomic::AtomicUsize>,
        root: turbopath::AbsoluteSystemPathBuf,
    }

    impl crate::bootstrap::ToolchainBootstrap for CountingBootstrap {
        fn id(&self) -> ToolchainId {
            ToolchainId::new("fake")
        }
        fn probe(
            &self,
            root: &AbsoluteSystemPath,
        ) -> Result<Option<crate::bootstrap::BootstrapWorkspace>, crate::bootstrap::BootstrapError>
        {
            self.probes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Some(crate::bootstrap::BootstrapWorkspace::new(
                root.to_owned(),
                root.join_component("fake.workspace"),
                Arc::new(EmptyContributor(self.root.clone())),
            )))
        }
        fn contributor(
            &self,
            _: &AbsoluteSystemPath,
            _: crate::bootstrap::ContributorOptions,
        ) -> Option<Arc<dyn crate::toolchain::RepositoryContributor>> {
            Some(Arc::new(EmptyContributor(self.root.clone())))
        }
    }

    struct EmptyContributor(turbopath::AbsoluteSystemPathBuf);
    impl crate::toolchain::RepositoryContributor for EmptyContributor {
        fn id(&self) -> ToolchainId {
            ToolchainId::new("fake")
        }
        fn discover_packages(&self) -> crate::toolchain::DiscoverPackagesFuture<'_> {
            panic!("lazy construction must not invoke full discovery")
        }
        fn discover_package_scopes(&self) -> crate::toolchain::DiscoverPackageScopesFuture<'_> {
            Box::pin(async {
                Ok(crate::toolchain::DiscoveredPackageScopes::new(
                    Vec::new(),
                    vec![crate::toolchain::WorkspaceRoot::new("fake", self.0.clone())],
                ))
            })
        }
    }

    #[tokio::test]
    async fn optional_root_loading_and_configuration_share_one_recognition() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let features = RepositoryLoader {
            registry: Registry::default().with_adapter(Arc::new(CountingBootstrap {
                probes: probes.clone(),
                root: root.to_owned(),
            })),
            ..RepositoryLoader::default()
        };
        // Neither a package.json nor a real native manifest is a prerequisite.
        let javascript = features.load_root_package_json(root).unwrap();
        assert!(javascript.is_none());
        features
            .clone()
            .configure(PackageGraphBuilder::new_optional(root, javascript))
            .build_lazy()
            .await
            .unwrap();
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Loading again is an explicit generation boundary, not a stale cache hit.
        features.load_root_package_json(root).unwrap();
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn typed_flags_enable_registry_ids() {
        let disabled = RepositoryLoader::default();
        assert!(
            !disabled.is_enabled(&ToolchainId::RUST)
                && !disabled.is_enabled(&ToolchainId::PYTHON)
                && !disabled.is_enabled(&ToolchainId::GO)
        );
        let enabled = all_native_features();
        assert!(enabled.is_enabled(&ToolchainId::RUST));
        assert!(enabled.is_enabled(&ToolchainId::PYTHON));
        assert!(enabled.is_enabled(&ToolchainId::GO));
    }

    /// A descriptor's declared flag is the only link between `turbo.json` and
    /// an ecosystem, and a field renamed in `FutureFlags` turns that ecosystem
    /// off with no error. Every declaration must name a live flag.
    #[test]
    fn every_descriptor_flag_is_a_live_future_flag() {
        let defaults = serde_json::to_value(FutureFlags::default()).unwrap();
        let defaults = defaults
            .as_object()
            .expect("FutureFlags serializes to an object");
        for descriptor in crate::bootstrap::ecosystem_descriptors() {
            let flag = descriptor
                .future_flag()
                .expect("a built-in descriptor declares a flag");
            assert!(
                defaults.contains_key(flag),
                "{flag} is not a FutureFlags field"
            );
            let flags = [(flag.to_owned(), serde_json::Value::Bool(true))]
                .into_iter()
                .collect::<serde_json::Map<_, _>>();
            assert_eq!(
                crate::bootstrap::Registry::from_flags(&flags)
                    .enabled_ids()
                    .collect::<Vec<_>>(),
                [descriptor.id()],
                "{flag} must enable exactly its own ecosystem"
            );
        }
    }

    #[test]
    fn optional_root_requires_an_enabled_native_workspace() {
        for (manifest, contents) in [
            ("Cargo.toml", "[workspace]\nmembers = []\n"),
            ("pyproject.toml", "[tool.uv.workspace]\nmembers = []\n"),
            ("go.work", "go 1.22\nuse ()\n"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
            let enabled = all_native_features();
            assert!(matches!(
                enabled.load_root_package_json(root),
                Err(package_graph::Error::PackageJson(crate::package_json::Error::Io { source: io, .. }))
                    if io.kind() == ErrorKind::NotFound
            ));
            root.join_component(manifest)
                .create_with_contents(contents)
                .unwrap();
            assert!(enabled.load_root_package_json(root).unwrap().is_none());
            assert!(matches!(
                RepositoryLoader::default().load_root_package_json(root),
                Err(package_graph::Error::PackageJson(_))
            ));
        }
    }

    #[test]
    fn standalone_native_manifests_are_not_workspace_roots() {
        for (manifest, contents) in [
            (
                "Cargo.toml",
                "[package]\nname = \"standalone\"\nversion = \"0.1.0\"\n",
            ),
            (
                "pyproject.toml",
                "[project]\nname = \"standalone\"\nversion = \"0.1.0\"\n",
            ),
            ("go.mod", "module example.com/standalone\ngo 1.22\n"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
            root.join_component(manifest)
                .create_with_contents(contents)
                .unwrap();
            assert!(matches!(
                all_native_features().load_root_package_json(root),
                Err(package_graph::Error::PackageJson(_))
            ));
        }
    }

    #[tokio::test]
    async fn load_and_load_lazy_share_javascript_membership_and_edges() {
        use std::collections::BTreeSet;

        use crate::package_graph::{PackageName, PackageNode};

        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        root.join_component("package.json")
            .create_with_contents(
                r#"{"name":"root","private":true,"packageManager":"npm@10.5.0","workspaces":["packages/*"]}"#,
            )
            .unwrap();
        for (name, dependency) in [("shared", ""), ("web", r#","dependencies":{"shared":"*"}"#)] {
            let dir = root.join_components(&["packages", name]);
            dir.create_dir_all().unwrap();
            dir.join_component("package.json")
                .create_with_contents(format!(
                    r#"{{"name":"{name}","version":"0.0.0"{dependency}}}"#
                ))
                .unwrap();
        }
        root.join_component("package-lock.json")
            .create_with_contents(
                r#"{"name":"root","lockfileVersion":3,"packages":{"":{"name":"root","workspaces":["packages/*"]},"packages/shared":{"name":"shared","version":"0.0.0"},"packages/web":{"name":"web","version":"0.0.0"},"node_modules/shared":{"resolved":"packages/shared","link":true}}}"#,
            )
            .unwrap();

        let loader = RepositoryLoader::new(&FutureFlags::default());
        let full = loader
            .load(loader.observe_root(root).unwrap(), LoadOptions::new())
            .await
            .unwrap();
        let lazy = loader
            .load_lazy(loader.observe_root(root).unwrap(), LoadOptions::new())
            .await
            .unwrap();

        for graph in [&full, lazy.graph()] {
            let members: BTreeSet<String> = graph
                .package_task_contexts()
                .map(|context| context.package().as_str().to_string())
                .collect();
            assert_eq!(
                members,
                BTreeSet::from(["//".to_string(), "shared".to_string(), "web".to_string(),])
            );
            let dependencies: BTreeSet<String> = graph
                .immediate_dependencies(&PackageNode::Workspace(PackageName::from("web")))
                .unwrap()
                .into_iter()
                .filter_map(|node| match node {
                    PackageNode::Workspace(package) => Some(package.as_str().to_string()),
                    PackageNode::Root => None,
                })
                .collect();
            assert_eq!(dependencies, BTreeSet::from(["shared".to_string()]));
        }
    }

    /// Injected manifests replace filesystem discovery identically in both
    /// graph-construction paths, so a shared policy cannot drift between them.
    #[tokio::test]
    async fn injected_manifests_replace_discovery_for_load_and_load_lazy() {
        use std::collections::BTreeSet;

        use crate::package_graph::{PackageName, PackageNode};

        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        root.join_component("package.json")
            .create_with_contents(
                r#"{"name":"root","private":true,"packageManager":"npm@10.5.0","workspaces":["packages/*"]}"#,
            )
            .unwrap();
        let on_disk = root.join_components(&["packages", "on-disk", "package.json"]);
        on_disk.ensure_dir().unwrap();
        on_disk
            .create_with_contents(r#"{"name":"on-disk","version":"0.0.0"}"#)
            .unwrap();

        let shared = root.join_components(&["packages", "shared", "package.json"]);
        let web = root.join_components(&["packages", "web", "package.json"]);
        let manifests = HashMap::from([
            (
                shared,
                PackageJson::from_value(serde_json::json!({
                    "name": "shared",
                    "version": "0.0.0"
                }))
                .unwrap(),
            ),
            (
                web,
                PackageJson::from_value(serde_json::json!({
                    "name": "web",
                    "version": "0.0.0",
                    "dependencies": { "shared": "workspace:*" }
                }))
                .unwrap(),
            ),
        ]);

        let loader = RepositoryLoader::new(&FutureFlags::default());
        let full = loader
            .load(
                loader.observe_root(root).unwrap(),
                LoadOptions::new()
                    .without_external_dependencies()
                    .with_package_jsons(manifests.clone()),
            )
            .await
            .unwrap();
        let lazy = loader
            .load_lazy(
                loader.observe_root(root).unwrap(),
                LoadOptions::new()
                    .without_external_dependencies()
                    .with_package_jsons(manifests),
            )
            .await
            .unwrap();

        for graph in [&full, lazy.graph()] {
            let members: BTreeSet<String> = graph
                .package_task_contexts()
                .map(|context| context.package().as_str().to_string())
                .collect();
            assert_eq!(
                members,
                BTreeSet::from(["//".to_string(), "shared".to_string(), "web".to_string()])
            );
            let dependencies: BTreeSet<String> = graph
                .immediate_dependencies(&PackageNode::Workspace(PackageName::from("web")))
                .unwrap()
                .into_iter()
                .filter_map(|node| match node {
                    PackageNode::Workspace(package) => Some(package.as_str().to_string()),
                    PackageNode::Root => None,
                })
                .collect();
            assert_eq!(dependencies, BTreeSet::from(["shared".to_string()]));
        }
    }

    #[tokio::test]
    async fn single_package_native_registry_keeps_lazy_inventory() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        root.join_component("Cargo.toml")
            .create_with_contents(
                "[workspace]\nmembers = [\"member\"]\n[workspace.metadata]\nname = \
                 \"native-workspace\"\n",
            )
            .unwrap();
        let member = root.join_component("member");
        member.create_dir_all().unwrap();
        member
            .join_component("Cargo.toml")
            .create_with_contents("[package]\nname = \"native-lib\"\nversion = \"0.1.0\"\n")
            .unwrap();
        let features = all_native_features();
        let root_package_json = features.load_root_package_json(root).unwrap();
        let graph = features
            .configure(
                PackageGraphBuilder::new_optional(root, root_package_json)
                    .with_single_package_mode(true),
            )
            .build_lazy()
            .await
            .unwrap();
        for name in ["native-workspace", "native-lib"] {
            let package = package_graph::PackageName::from(name);
            assert_eq!(
                graph.graph().unloaded_scope_owner(&package),
                Some(&ToolchainId::RUST)
            );
        }
        assert!(!graph.graph().has_root_javascript_scope());
    }

    #[test]
    fn bootstrap_and_package_json_errors_keep_their_sources() {
        for (manifest, id) in [
            ("Cargo.toml", ToolchainId::RUST),
            ("pyproject.toml", ToolchainId::PYTHON),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
            let path = root.join_component(manifest);
            path.create_with_contents("[broken").unwrap();
            for javascript in [false, true] {
                if javascript {
                    root.join_component("package.json")
                        .create_with_contents("{}")
                        .unwrap();
                }
                let error = all_native_features()
                    .load_root_package_json(root)
                    .unwrap_err();
                let package_graph::Error::Bootstrap(error) = error else {
                    panic!("expected bootstrap error, got {error}");
                };
                assert_eq!(error.toolchain, id);
                assert_eq!(error.path, path);
                assert!(std::error::Error::source(&error).is_some());
            }
            assert!(
                RepositoryLoader::default()
                    .load_root_package_json(root)
                    .unwrap()
                    .is_some()
            );
            root.join_component("package.json")
                .create_with_contents("{")
                .unwrap();
            assert!(matches!(
                all_native_features().load_root_package_json(root),
                Err(package_graph::Error::PackageJson(_))
            ));
        }
    }

    #[tokio::test]
    async fn root_resolution_is_passed_to_graph_construction() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        root.join_component("package.json")
            .create_with_contents(
                r#"{"name":"root","packageManager":"npm@10.0.0","workspaces":["packages/*"]}"#,
            )
            .unwrap();
        root.join_component("package-lock.json")
            .create_with_contents("{}")
            .unwrap();
        let member = root.join_components(&["packages", "a"]);
        member.create_dir_all().unwrap();
        member
            .join_component("package.json")
            .create_with_contents(r#"{"name":"a"}"#)
            .unwrap();

        let features = RepositoryLoader::new(&FutureFlags::default());
        let package_json = features.load_root_package_json(root).unwrap();
        assert!(package_json.is_some());
        let observation = features.observe_root(root).unwrap();
        let graph = features
            .load(observation, LoadOptions::new())
            .await
            .unwrap();
        assert_eq!(
            graph.javascript().package_manager(),
            Some(&crate::package_manager::JsPackageManager::npm())
        );
        assert!(
            graph
                .package_task_contexts()
                .any(|context| context.package().as_str() == "a")
        );
    }

    #[test]
    fn with_future_flags_preserves_probe_env() {
        let managed_bin = std::path::Path::new(if cfg!(windows) {
            r"C:\managed\bin"
        } else {
            "/managed/bin"
        });
        let other_bin = std::path::Path::new(if cfg!(windows) {
            r"C:\Windows\System32"
        } else {
            "/usr/bin"
        });
        let path = std::env::join_paths([managed_bin, other_bin])
            .unwrap()
            .into_string()
            .unwrap();
        let probe_env = ProbeEnv::from_managed_overrides([
            ("PATH".to_string(), path),
            ("CARGO_HOME".to_string(), "/managed/cargo".to_string()),
        ]);
        let initial = RepositoryLoader::new(&FutureFlags {
            experimental_cargo_workspaces: true,
            ..FutureFlags::default()
        })
        .with_probe_env(probe_env);

        let reloaded = initial.with_future_flags(&FutureFlags {
            experimental_go_workspaces: true,
            ..FutureFlags::default()
        });

        assert!(!reloaded.is_enabled(&ToolchainId::RUST));
        assert!(reloaded.is_enabled(&ToolchainId::GO));
        assert_eq!(
            reloaded.probe_env().get("CARGO_HOME"),
            Some("/managed/cargo")
        );
        assert_eq!(reloaded.probe_env().trusted_bin(), Some(managed_bin));
    }
}
