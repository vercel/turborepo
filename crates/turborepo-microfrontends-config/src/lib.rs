#![allow(clippy::disallowed_macros)]

use std::collections::{HashMap, HashSet};

use itertools::Itertools;
use tracing::warn;
use turbopath::{AbsoluteSystemPath, AnchoredSystemPath, RelativeUnixPath, RelativeUnixPathBuf};
use turborepo_microfrontends::{Config, TurborepoMfeConfig as MfeConfig};
use turborepo_repository::{
    package_graph::{PackageGraph, PackageGraphNodeKind, PackageName},
    toolchain::ToolchainId,
};
use turborepo_task_id::{TaskId, TaskName};
use turborepo_turbo_json::{LoaderError, TurboJson, TurboJsonUpdater};

pub mod port;

pub use turborepo_microfrontends::{
    Application as MicrofrontendsApplication, Config as MicrofrontendsConfig, Error,
    MICROFRONTENDS_PACKAGE, PathGroup as MicrofrontendsPathGroup,
};

/// Config file names, in the order they are looked for.
pub const CONFIG_NAMES: &[&str] = &[
    turborepo_microfrontends::DEFAULT_MICROFRONTENDS_CONFIG_V1,
    turborepo_microfrontends::DEFAULT_MICROFRONTENDS_CONFIG_V1_ALT,
];

/// Loads the microfrontends configuration a directory declares, without
/// needing the rest of the workspace.
///
/// `has_mfe_dependency` selects the lenient schema when the workspace depends
/// on `@vercel/microfrontends`, and the strict Turborepo-only schema otherwise,
/// exactly as [`MicrofrontendsConfigs::from_disk`] does.
pub fn load_config(
    repo_root: &AbsoluteSystemPath,
    package_dir: &AnchoredSystemPath,
    has_mfe_dependency: bool,
) -> Result<Option<Config>, Error> {
    Ok(
        MfeConfig::load_from_dir_with_mfe_dep(repo_root, package_dir, has_mfe_dependency)?
            .map(MfeConfig::into_config),
    )
}

#[derive(Debug, Clone)]
pub struct MicrofrontendsConfigs {
    configs: HashMap<String, ConfigInfo>,
    mfe_package: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq)]
struct ConfigInfo {
    config: Config,
    tasks: HashMap<TaskId<'static>, String>,
    ports: HashMap<TaskId<'static>, u16>,
    version: &'static str,
    path: Option<RelativeUnixPathBuf>,
    use_turborepo_proxy: bool,
}

impl MicrofrontendsConfigs {
    /// Constructs a collection of configurations from disk
    #[tracing::instrument(skip_all)]
    pub fn from_disk(
        repo_root: &AbsoluteSystemPath,
        package_graph: &PackageGraph,
    ) -> Result<Option<Self>, Error> {
        tracing::debug!("MicrofrontendsConfigs::from_disk - loading configurations");

        struct PackageMetadata<'a> {
            names: HashSet<&'a str>,
            has_mfe_dep: HashMap<&'a str, bool>,
            configs: Vec<(&'a str, Result<Option<MfeConfig>, Error>)>,
        }

        let packages = microfrontend_packages(package_graph).collect::<Vec<_>>();

        let any_has_mfe_dep = packages
            .iter()
            .any(|(_, package_name, _)| has_mfe_dependency(package_graph, package_name));
        tracing::debug!(
            "from_disk - any package has @vercel/microfrontends dep: {}",
            any_has_mfe_dep
        );

        type LoadedConfig<'a> = (
            &'a str,
            PackageName,
            &'a AnchoredSystemPath,
            Result<Option<MfeConfig>, Error>,
        );
        let loaded: Vec<LoadedConfig> = turborepo_blocking::block_in_place(|| {
            use rayon::prelude::*;
            packages
                .into_par_iter()
                .map(|(name, package_name, directory)| {
                    let config_result = MfeConfig::load_from_dir_with_mfe_dep(
                        repo_root,
                        directory,
                        any_has_mfe_dep,
                    );
                    (name, package_name, directory, config_result)
                })
                .collect()
        });

        let metadata = loaded.into_iter().fold(
            PackageMetadata {
                names: HashSet::new(),
                has_mfe_dep: HashMap::new(),
                configs: Vec::new(),
            },
            |mut acc, (name, package_name, directory, config_result)| {
                let name_str = name;
                acc.names.insert(name_str);
                let has_dep = has_mfe_dependency(package_graph, &package_name);
                tracing::debug!(
                    "from_disk - package: {}, has @vercel/microfrontends dep: {}",
                    name_str,
                    has_dep
                );
                acc.has_mfe_dep.insert(name_str, has_dep);

                if let Ok(Some(ref _config)) = config_result {
                    tracing::debug!(
                        "from_disk - found config in package: {}, path: {:?}",
                        name_str,
                        directory
                    );
                } else if let Err(ref e) = config_result {
                    tracing::debug!(
                        "from_disk - error loading config from package {}: {}",
                        name_str,
                        e
                    );
                }
                acc.configs.push((name_str, config_result));
                acc
            },
        );

        tracing::debug!(
            "from_disk - loaded {} package configs",
            metadata.configs.len()
        );

        Self::from_configs(
            metadata.names,
            metadata.configs.into_iter(),
            metadata.has_mfe_dep,
        )
    }

    /// Constructs a collection of configurations from a list of configurations
    pub fn from_configs<'a>(
        package_names: HashSet<&str>,
        configs: impl Iterator<Item = (&'a str, Result<Option<MfeConfig>, Error>)>,
        package_has_mfe_dependency: HashMap<&str, bool>,
    ) -> Result<Option<Self>, Error> {
        tracing::debug!("from_configs - processing configurations");
        let PackageGraphResult {
            configs,
            missing_default_apps,
            missing_applications,
            mfe_package,
            has_mfe_dependency,
        } = PackageGraphResult::new(package_names, configs, package_has_mfe_dependency)?;

        tracing::debug!(
            "from_configs - result: {} configs, mfe_package={:?}, has_mfe_dependency={}",
            configs.len(),
            mfe_package,
            has_mfe_dependency
        );

        if !missing_default_apps.is_empty() {
            warn!(
                "Missing default applications: {}",
                missing_default_apps.join(", ")
            );
        }

        if !missing_applications.is_empty() {
            warn!(
                "Unable to find packages referenced by 'packageName' in 'microfrontends.json' in \
                 workspace. Local proxy will not route to the following applications if they are \
                 running locally: {}",
                missing_applications.join(", ")
            );
        }

        if configs.is_empty() {
            tracing::debug!("from_configs - no configs found, returning None");
        } else {
            tracing::debug!(
                "from_configs - returning MicrofrontendsConfigs with packages: {:?}",
                configs.keys().collect::<Vec<_>>()
            );
        }

        Ok((!configs.is_empty()).then_some(Self {
            configs,
            mfe_package,
        }))
    }

    pub fn configs(&self) -> impl Iterator<Item = (&String, &HashMap<TaskId<'static>, String>)> {
        self.configs.iter().map(|(pkg, info)| (pkg, &info.tasks))
    }

    pub fn get(&self, package_name: &str) -> Option<&HashMap<TaskId<'static>, String>> {
        let info = self.configs.get(package_name)?;
        Some(&info.tasks)
    }

    pub fn task_has_mfe_proxy(&self, task_id: &TaskId) -> bool {
        self.configs
            .values()
            .any(|info| info.tasks.contains_key(task_id))
    }

    pub fn config_filename(&self, package_name: &str) -> Option<&RelativeUnixPath> {
        let info = self.configs.get(package_name)?;
        let path = info.path.as_ref()?;
        Some(path)
    }

    /// The configuration the local proxy serves, selected in package name order
    /// from the packages that have a discovered config file.
    pub fn proxy_config(&self) -> Option<&Config> {
        self.configs
            .iter()
            .sorted_by(|(a, _), (b, _)| a.cmp(b))
            .find_map(|(_, info)| info.path.as_ref().map(|_| &info.config))
    }

    pub fn dev_task_port(&self, task_id: &TaskId) -> Option<u16> {
        self.configs
            .values()
            .find_map(|config| config.ports.get(task_id).copied())
    }

    /// Returns the configured development port for a package referenced by a
    /// microfrontend application.
    pub fn port_for_package(&self, package_name: &str) -> Option<u16> {
        self.configs.values().find_map(|config| {
            config.tasks.iter().find_map(|(task, _)| {
                (task.package() == package_name)
                    .then(|| config.ports.get(task).copied())
                    .flatten()
            })
        })
    }

    pub fn should_use_turborepo_proxy(&self) -> bool {
        self.configs
            .values()
            .all(|config| config.use_turborepo_proxy)
    }

    pub fn has_dev_task<'a>(&self, task_ids: impl Iterator<Item = &'a TaskId<'static>>) -> bool {
        task_ids.into_iter().any(|task_id| task_id.task() == "dev")
    }

    pub fn task_uses_turborepo_proxy(&self, task_id: &TaskId) -> bool {
        self.configs
            .values()
            .any(|config| config.tasks.contains_key(task_id) && config.use_turborepo_proxy)
    }

    #[expect(
        clippy::result_large_err,
        reason = "preserve the shared LoaderError API and its structured diagnostics"
    )]
    pub fn update_turbo_json(
        &self,
        package_name: &PackageName,
        mut turbo_json: Result<Option<TurboJson>, LoaderError>,
    ) -> Result<Option<TurboJson>, LoaderError> {
        if matches!(package_name, PackageName::Root)
            && let Ok(Some(turbo_json)) = &mut turbo_json
        {
            turbo_json
                .global_deps
                .append(&mut self.configuration_file_paths());
        }
        if let Some(FindResult {
            dev,
            proxy,
            use_turborepo_proxy,
            ..
        }) = self.package_turbo_json_update(package_name)
        {
            if use_turborepo_proxy {
                return turbo_json;
            }

            let mut turbo_json = turbo_json?.unwrap_or_default();

            if proxy.package() == package_name.as_str() {
                let had_extends = !turbo_json.extends.is_empty();
                turbo_json.with_proxy(self.mfe_package);
                if matches!(package_name, PackageName::Root) && !had_extends {
                    turbo_json.extends = Default::default();
                }
            }

            if let Some(dev) = dev {
                turbo_json.with_task(
                    TaskName::from(dev.task()).into_owned(),
                    &proxy.as_task_name(),
                );
            }

            Ok(Some(turbo_json))
        } else {
            turbo_json
        }
    }

    fn package_turbo_json_update<'a>(
        &'a self,
        package_name: &PackageName,
    ) -> Option<FindResult<'a>> {
        tracing::debug!(
            "package_turbo_json_update - checking package: {}",
            package_name.as_str()
        );
        tracing::debug!(
            "package_turbo_json_update - available configs: {:?}",
            self.configs.keys().collect::<Vec<_>>()
        );

        let results = self.configs.iter().filter_map(|(config, info)| {
            let dev_task = info.tasks.iter().find_map(|(task, _app_name)| {
                (task.package() == package_name.as_str()).then(|| {
                    tracing::debug!(
                        "package_turbo_json_update - MATCH found dev task {} for package {}",
                        task,
                        package_name.as_str()
                    );
                    FindResult {
                        dev: Some(task.as_borrowed()),
                        proxy: TaskId::new(config, "proxy"),
                        version: info.version,
                        use_turborepo_proxy: info.use_turborepo_proxy,
                    }
                })
            });

            let proxy_owner = (config.as_str() == package_name.as_str()).then(|| {
                tracing::debug!(
                    "package_turbo_json_update - package {} owns the proxy config",
                    package_name.as_str()
                );
                FindResult {
                    dev: None,
                    proxy: TaskId::new(config, "proxy"),
                    version: info.version,
                    use_turborepo_proxy: info.use_turborepo_proxy,
                }
            });

            dev_task.or(proxy_owner)
        });
        results.sorted_by(|a, b| b.version.cmp(a.version)).next()
    }

    fn configuration_file_paths(&self) -> Vec<String> {
        self.configs
            .values()
            .filter_map(|info| {
                let path = info.path.as_ref()?;
                Some(path.as_str().to_string())
            })
            .collect()
    }
}

/// Real package scopes backed by an authoritative package.json definition.
/// Non-package.json scopes, such as Cargo crates, and aggregate execution
/// scopes must not be probed for MFE configuration.
fn microfrontend_packages(
    package_graph: &PackageGraph,
) -> impl Iterator<Item = (&str, PackageName, &turbopath::AnchoredSystemPath)> {
    let real_package_names: HashSet<&str> = package_graph.real_package_names().collect();
    package_graph.node_views().filter_map(move |(node, view)| {
        if !matches!(
            view.kind(),
            PackageGraphNodeKind::Package | PackageGraphNodeKind::RootJavaScript
        ) || !view
            .task_contract()
            .is_some_and(|contract| contract.is_package_json_scope())
        {
            return None;
        }
        let name = match node {
            turborepo_repository::package_graph::PackageNode::Root => return None,
            turborepo_repository::package_graph::PackageNode::Workspace(PackageName::Root) => "//",
            turborepo_repository::package_graph::PackageNode::Workspace(PackageName::Other(
                name,
            )) => *real_package_names.get(name.as_str())?,
        };
        let package_name = match name {
            "//" => PackageName::Root,
            name => PackageName::Other(name.to_owned()),
        };
        Some((name, package_name, view.directory()?))
    })
}

/// Whether a package declares a dependency on `@vercel/microfrontends`, using
/// relationship knowledge rather than package manifests.
fn has_mfe_dependency(package_graph: &PackageGraph, package: &PackageName) -> bool {
    package_graph.has_dependency_declaration(package, MICROFRONTENDS_PACKAGE)
}

impl TurboJsonUpdater for MicrofrontendsConfigs {
    fn update_turbo_json(
        &self,
        package_name: &PackageName,
        turbo_json: Result<Option<TurboJson>, LoaderError>,
    ) -> Result<Option<TurboJson>, LoaderError> {
        MicrofrontendsConfigs::update_turbo_json(self, package_name, turbo_json)
    }
}

struct PackageGraphResult {
    configs: HashMap<String, ConfigInfo>,
    missing_default_apps: Vec<String>,
    missing_applications: Vec<String>,
    mfe_package: Option<&'static str>,
    has_mfe_dependency: bool,
}

impl PackageGraphResult {
    fn new<'a>(
        packages_in_graph: HashSet<&str>,
        packages: impl Iterator<Item = (&'a str, Result<Option<MfeConfig>, Error>)>,
        package_has_mfe_dependency: HashMap<&str, bool>,
    ) -> Result<Self, Error> {
        let mut configs = HashMap::new();
        let mut referenced_default_apps = HashSet::new();
        let mut referenced_packages = HashSet::new();
        let mut mfe_package = None;
        let mut has_mfe_dependency = false;
        let sorted_packages = packages.sorted_by(|(a, _), (b, _)| a.cmp(b));
        for (package_name, config) in sorted_packages {
            if package_name == MICROFRONTENDS_PACKAGE {
                mfe_package = Some(MICROFRONTENDS_PACKAGE);
            }

            if package_has_mfe_dependency
                .get(package_name)
                .copied()
                .unwrap_or(false)
            {
                has_mfe_dependency = true;
            }

            let Some(config) = config.or_else(|err| match &err {
                turborepo_microfrontends::Error::UnsupportedVersion(_) => {
                    warn!("Ignoring microfrontends config in {package_name}: {err}");
                    Ok(None)
                }
                turborepo_microfrontends::Error::ChildConfig { reference } => {
                    referenced_default_apps
                        .insert(application_package(&packages_in_graph, reference).to_owned());
                    Ok(None)
                }
                turborepo_microfrontends::Error::JsonParse(msg)
                    if msg.contains("Found an unknown key") =>
                {
                    let has_mfe_dep = package_has_mfe_dependency
                        .get(package_name)
                        .copied()
                        .unwrap_or(false);
                    if has_mfe_dep { Ok(None) } else { Err(err) }
                }
                _ => Err(err),
            })?
            else {
                continue;
            };
            let mut info = ConfigInfo::new(config, &packages_in_graph);
            let pkg_has_mfe_dep = package_has_mfe_dependency
                .get(package_name)
                .copied()
                .unwrap_or(false);
            info.use_turborepo_proxy = mfe_package.is_none() && !pkg_has_mfe_dep;
            referenced_packages.extend(
                info.tasks
                    .iter()
                    .filter(|&(task, application)| task.package() != application)
                    .map(|(task, _)| task.package().to_string()),
            );

            configs.insert(package_name.to_string(), info);
        }
        let default_apps_found = configs.keys().cloned().collect();
        let mut missing_default_apps = referenced_default_apps
            .difference(&default_apps_found)
            .cloned()
            .collect::<Vec<_>>();
        missing_default_apps.sort();
        let mut missing_applications = referenced_packages
            .into_iter()
            .filter(|package| !packages_in_graph.contains(package.as_str()))
            .collect::<Vec<_>>();
        missing_applications.sort();
        Ok(Self {
            configs,
            missing_default_apps,
            missing_applications,
            mfe_package,
            has_mfe_dependency,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
struct FindResult<'a> {
    dev: Option<TaskId<'a>>,
    proxy: TaskId<'a>,
    version: &'static str,
    use_turborepo_proxy: bool,
}

fn application_package<'a>(packages: &HashSet<&'a str>, name: &'a str) -> &'a str {
    packages
        .get(name)
        .or_else(|| {
            let qualified = format!("{}:{name}", ToolchainId::JAVASCRIPT);
            packages.get(qualified.as_str())
        })
        .copied()
        .unwrap_or(name)
}

impl ConfigInfo {
    fn new(config: MfeConfig, packages: &HashSet<&str>) -> Self {
        let mut ports = HashMap::new();
        let mut tasks = HashMap::new();
        tracing::debug!("ConfigInfo::new - creating config info");
        for dev_task in config.development_tasks() {
            let task_name = dev_task.task.unwrap_or("dev");
            let package = application_package(packages, dev_task.package);
            let task = TaskId::new(package, task_name).into_owned();

            if let Some(port) = config.port(dev_task.application_name) {
                ports.insert(task.clone(), port);
                tracing::debug!("ConfigInfo::new - added port {} for task {}", port, task);
            }

            tasks.insert(task.clone(), dev_task.application_name.to_owned());
        }
        let version = config.version();
        let path = config.path().map(|path| path.to_unix());
        Self {
            config: config.into_config(),
            tasks,
            version,
            ports,
            path,
            use_turborepo_proxy: false,
        }
    }
}

#[cfg(test)]
#[allow(dead_code)]
#[path = "../../turborepo-microfrontends/tests/support/config_cases.rs"]
mod config_cases;

#[cfg(test)]
mod test {
    use std::collections::HashMap;

    use serde_json::json;
    use tempfile::TempDir;
    use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPath};
    use turborepo_microfrontends::MICROFRONTENDS_PACKAGE;
    use turborepo_repository::{package_json::PackageJson, package_manager::JsPackageManager};
    use turborepo_turbo_json::{TurboJsonLoader, TurboJsonReader};

    use super::*;

    fn temp_root(tmp: &TempDir) -> AbsoluteSystemPathBuf {
        AbsoluteSystemPathBuf::try_from(tmp.path().to_path_buf()).unwrap()
    }

    fn write_mfe_config(root: &AbsoluteSystemPath, package: &str) {
        root.join_component("microfrontends.json")
            .create_with_contents(format!(
                r#"{{"version":"1","applications":{{"{package}":{{"development":{{"local":3000}}}}}}}}"#
            ))
            .unwrap();
    }

    #[tokio::test]
    async fn from_disk_probes_the_authoritative_javascript_root() {
        let tmp = TempDir::new().unwrap();
        let root = temp_root(&tmp);
        let root_package_json = PackageJson::from_value(json!({
            "name": "root-app",
            "packageManager": "pnpm@9.0.0"
        }))
        .unwrap();
        root.join_component("package.json")
            .create_with_contents(r#"{"name":"root-app","packageManager":"pnpm@9.0.0"}"#)
            .unwrap();
        write_mfe_config(&root, "root-app");
        let graph = turborepo_javascript::graph_builder(&root, root_package_json)
            .with_single_package_mode(true)
            .build()
            .await
            .unwrap();

        let configs = MicrofrontendsConfigs::from_disk(&root, &graph)
            .unwrap()
            .expect("root config should be loaded");
        assert!(
            configs
                .config_filename(PackageName::Root.as_str())
                .is_some()
        );
    }

    #[tokio::test]
    async fn proxy_config_keeps_the_discovered_parse_without_rereading_disk() {
        let tmp = TempDir::new().unwrap();
        let root = temp_root(&tmp);
        let root_package_json = PackageJson::from_value(json!({
            "name": "root-app",
            "packageManager": "pnpm@9.0.0"
        }))
        .unwrap();
        root.join_component("package.json")
            .create_with_contents(r#"{"name":"root-app","packageManager":"pnpm@9.0.0"}"#)
            .unwrap();
        let config_path = root.join_component("microfrontends.json");
        config_path
            .create_with_contents(
                r#"{
                    "version": "1",
                    "options": {"localProxyPort": 4100},
                    "applications": {
                        "root-app": {"development": {"local": 3000}},
                        "docs": {"routing": [{"paths": ["/docs"]}]}
                    }
                }"#,
            )
            .unwrap();
        let graph = turborepo_javascript::graph_builder(&root, root_package_json)
            .with_single_package_mode(true)
            .build()
            .await
            .unwrap();

        let configs = MicrofrontendsConfigs::from_disk(&root, &graph)
            .unwrap()
            .expect("root config should be loaded");
        config_path
            .create_with_contents(
                r#"{
                    "version": "1",
                    "options": {"localProxyPort": 4111},
                    "applications": {
                        "root-app": {"development": {"local": 3100}}
                    }
                }"#,
            )
            .unwrap();

        let config = configs.proxy_config().expect("proxy config should exist");
        assert_eq!(config.filename(), "microfrontends.json");
        assert_eq!(config.local_proxy_port(), Some(4100));
        assert_eq!(config.port("root-app"), Some(3000));
        assert!(config.routing("docs").is_some());
    }

    #[tokio::test]
    async fn from_disk_rejects_an_invalid_local_value_with_its_diagnostic() {
        let tmp = TempDir::new().unwrap();
        let root = temp_root(&tmp);
        let root_package_json = PackageJson::from_value(json!({
            "name": "root-app",
            "packageManager": "pnpm@9.0.0"
        }))
        .unwrap();
        root.join_component("package.json")
            .create_with_contents(r#"{"name":"root-app","packageManager":"pnpm@9.0.0"}"#)
            .unwrap();
        root.join_component("microfrontends.json")
            .create_with_contents(
                r#"{"version":"1","applications":{"root-app":{"development":{"local":true}}}}"#,
            )
            .unwrap();
        let graph = turborepo_javascript::graph_builder(&root, root_package_json)
            .with_single_package_mode(true)
            .build()
            .await
            .unwrap();

        let Err(Error::JsonParse(message)) = MicrofrontendsConfigs::from_disk(&root, &graph) else {
            panic!("invalid local value should fail discovery");
        };
        assert!(
            message.contains("Expected a number, string, or object for 'local'"),
            "{message}"
        );
    }

    #[test]
    fn proxy_config_uses_the_first_package_with_a_config_path_in_name_order() {
        let config = |package: &str, port: u16, with_path: bool| {
            let mut config = MfeConfig::from_str(
                &format!(
                    r#"{{"version":"1","options":{{"localProxyPort":{port}}},"applications":{{"{package}":{{}}}}}}"#
                ),
                "microfrontends.json",
            )
            .unwrap();
            if with_path {
                config.set_path(AnchoredSystemPath::new(package).unwrap());
            }
            config
        };
        let configs = MicrofrontendsConfigs::from_configs(
            ["alpha", "beta", "web"].iter().copied().collect(),
            [
                ("alpha", Ok(Some(config("alpha", 3001, false)))),
                ("beta", Ok(Some(config("beta", 3002, true)))),
                ("web", Ok(Some(config("web", 3003, true)))),
            ]
            .into_iter(),
            HashMap::new(),
        )
        .unwrap()
        .expect("configs should load");

        assert_eq!(
            configs.proxy_config().unwrap().local_proxy_port(),
            Some(3002)
        );
    }

    #[tokio::test]
    async fn proxy_config_keeps_a_lenient_config_accepted_at_discovery() {
        let tmp = TempDir::new().unwrap();
        let root = temp_root(&tmp);
        root.join_component("package.json")
            .create_with_contents(
                r#"{"name":"root-app","packageManager":"npm@10.0.0","workspaces":["apps/*"]}"#,
            )
            .unwrap();
        let web = root.join_components(&["apps", "web"]);
        web.create_dir_all().unwrap();
        web.join_component("package.json")
            .create_with_contents(r#"{"name":"web"}"#)
            .unwrap();
        web.join_component("microfrontends.json")
            .create_with_contents(
                r#"{"version":"1","applications":{"web":{"development":{"local":3000,"task":"serve"}}}}"#,
            )
            .unwrap();
        let other = root.join_components(&["apps", "other"]);
        other.create_dir_all().unwrap();
        other
            .join_component("package.json")
            .create_with_contents(
                r#"{"name":"other","dependencies":{"@vercel/microfrontends":"1.0.0"}}"#,
            )
            .unwrap();
        let root_package_json = PackageJson::from_value(json!({
            "name": "root-app",
            "packageManager": "npm@10.0.0",
            "workspaces": ["apps/*"]
        }))
        .unwrap();
        let graph = turborepo_javascript::graph_builder(&root, root_package_json)
            .with_package_manager(JsPackageManager::npm())
            .build()
            .await
            .unwrap();

        let configs = MicrofrontendsConfigs::from_disk(&root, &graph)
            .unwrap()
            .expect("web config should be loaded");
        assert!(configs.should_use_turborepo_proxy());
        assert_eq!(configs.proxy_config().unwrap().port("web"), Some(3000));
    }

    fn write_cargo_workspace(root: &AbsoluteSystemPath) {
        root.join_component("Cargo.toml")
            .create_with_contents(
                "[workspace]\nmembers = [\"member\"]\n\n[workspace.metadata]\nname = \
                 \"aggregate\"\n",
            )
            .unwrap();
        root.join_components(&["member", "src"])
            .create_dir_all()
            .unwrap();
        root.join_components(&["member", "Cargo.toml"])
            .create_with_contents(
                "[package]\nname = \"member\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )
            .unwrap();
        root.join_components(&["member", "src", "lib.rs"])
            .create_with_contents("")
            .unwrap();
        root.join_component("Cargo.lock")
            .create_with_contents(
                "version = 4\n\n[[package]]\nname = \"member\"\nversion = \"0.1.0\"\n",
            )
            .unwrap();
    }

    #[tokio::test]
    async fn from_disk_maps_package_name_to_the_javascript_task_on_collision() {
        let tmp = TempDir::new().unwrap();
        let root = temp_root(&tmp);
        write_cargo_workspace(&root);
        root.join_component("microfrontends.json")
            .create_with_contents(r#"{"version":"1","applications":{"web":{"packageName":"member","development":{"local":3000}}}}"#)
            .unwrap();
        let manifest = PackageJson::from_value(json!({"name": "member"})).unwrap();
        let path = root.join_components(&["packages", "web", "package.json"]);
        let graph = turborepo_javascript::graph_builder(&root, PackageJson::default())
            .with_package_manager(JsPackageManager::npm())
            .with_package_jsons(Some(HashMap::from([(path, manifest)])))
            .with_bootstrap_registry(&turborepo_ecosystems::registry([ToolchainId::RUST]))
            .build_lazy()
            .await
            .unwrap()
            .into_parts()
            .0;
        let configs = MicrofrontendsConfigs::from_disk(&root, &graph)
            .unwrap()
            .unwrap();
        let dev = TaskId::new("javascript:member", "dev");
        assert_eq!(configs.dev_task_port(&dev), Some(3000));
        assert_eq!(
            port::resolve_port_for_directory(
                &graph,
                &root,
                &root.join_components(&["packages", "web"]),
                &configs
            )
            .unwrap(),
            3000
        );
        assert_eq!(
            configs.get("//").unwrap().get(&dev).map(String::as_str),
            Some("web")
        );
        assert!(!configs.task_has_mfe_proxy(&TaskId::new("rust:member", "dev")));
    }

    #[tokio::test]
    async fn from_disk_does_not_probe_cargo_scopes_as_packages() {
        let tmp = TempDir::new().unwrap();
        let root = temp_root(&tmp);
        write_cargo_workspace(&root);
        write_mfe_config(&root, "aggregate");
        write_mfe_config(&root.join_component("member"), "member");

        let graph = turborepo_javascript::graph_builder_optional(&root, None)
            .with_bootstrap_registry(&turborepo_ecosystems::registry([ToolchainId::RUST]))
            .build()
            .await
            .unwrap();

        assert!(
            MicrofrontendsConfigs::from_disk(&root, &graph)
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn mfe_dependency_detection_uses_declaration_names() {
        for (manifest, expected) in [
            (
                json!({ "dependencies": { (MICROFRONTENDS_PACKAGE): "1.0.0" } }),
                true,
            ),
            (
                json!({ "devDependencies": { (MICROFRONTENDS_PACKAGE): "1.0.0" } }),
                true,
            ),
            (
                json!({ "optionalDependencies": { (MICROFRONTENDS_PACKAGE): "1.0.0" } }),
                true,
            ),
            (
                json!({ "peerDependencies": { (MICROFRONTENDS_PACKAGE): "1.0.0" } }),
                true,
            ),
            (
                json!({
                    "dependencies": {
                        "mfe-alias": "npm:@vercel/microfrontends@1.0.0"
                    }
                }),
                false,
            ),
            (json!({}), false),
        ] {
            let tmp = TempDir::new().unwrap();
            let root = temp_root(&tmp);
            let mut root_manifest = json!({
                "name": "root-app",
                "packageManager": "npm@10.0.0",
            });
            root_manifest
                .as_object_mut()
                .unwrap()
                .extend(manifest.as_object().unwrap().clone());
            let root_package_json = PackageJson::from_value(root_manifest).unwrap();
            let graph = turborepo_javascript::graph_builder(&root, root_package_json)
                .with_single_package_mode(true)
                .build()
                .await
                .unwrap();

            assert_eq!(has_mfe_dependency(&graph, &PackageName::Root), expected);
            assert!(
                !graph.has_dependency_declaration(
                    &PackageName::from("missing"),
                    MICROFRONTENDS_PACKAGE
                )
            );
        }
    }

    #[tokio::test]
    async fn mfe_dependency_detection_includes_internal_workspaces() {
        let tmp = TempDir::new().unwrap();
        let root = temp_root(&tmp);
        let root_package_json = PackageJson::from_value(json!({
            "name": "root-app",
            "packageManager": "npm@10.0.0",
            "workspaces": ["packages/*"],
            "dependencies": { (MICROFRONTENDS_PACKAGE): "workspace:*" },
        }))
        .unwrap();
        let mfe_package_json = PackageJson::from_value(json!({
            "name": MICROFRONTENDS_PACKAGE,
            "version": "1.0.0",
        }))
        .unwrap();
        let package_path = root.join_components(&["packages", "mfe", "package.json"]);
        let graph = turborepo_javascript::graph_builder(&root, root_package_json)
            .with_package_manager(JsPackageManager::npm())
            .with_package_jsons(Some(HashMap::from([(package_path, mfe_package_json)])))
            .build()
            .await
            .unwrap();

        assert!(has_mfe_dependency(&graph, &PackageName::Root));
    }

    use crate::config_cases::{CONFIG_CASES, REFERENCE_CASES, SchemaMode};

    #[test]
    fn shared_config_cases_derive_tasks_ports_and_missing_applications() {
        for case in CONFIG_CASES {
            let lenient = case.schema == SchemaMode::LenientOnly;
            let config = MfeConfig::from_str_with_mfe_dep(case.input, case.filename, lenient)
                .unwrap_or_else(|err| panic!("{}: parse failed: {err}", case.name));

            let declared_packages = case
                .apps
                .iter()
                .map(|app| app.package)
                .collect::<HashSet<_>>();
            let configs = MicrofrontendsConfigs::from_configs(
                declared_packages.clone(),
                [("owner", Ok(Some(config.clone())))].into_iter(),
                HashMap::new(),
            )
            .unwrap_or_else(|err| panic!("{}: from_configs failed: {err}", case.name))
            .expect("config should produce MicrofrontendsConfigs");

            let expected_tasks = case
                .apps
                .iter()
                .map(|app| {
                    let task = TaskId::new(app.package, app.development_task.unwrap_or("dev"))
                        .into_owned();
                    (task, app.application_name.to_owned())
                })
                .collect::<HashMap<_, _>>();
            assert_eq!(
                configs.get("owner"),
                Some(&expected_tasks),
                "{}: derived task map",
                case.name
            );

            for app in case.apps {
                let task_id = TaskId::new(app.package, app.development_task.unwrap_or("dev"));
                assert_eq!(
                    configs.dev_task_port(&task_id),
                    Some(app.expected_port),
                    "{}: dev_task_port({task_id})",
                    case.name
                );
                assert_eq!(
                    configs.port_for_package(app.package),
                    Some(app.expected_port),
                    "{}: port_for_package({})",
                    case.name,
                    app.package
                );
                assert_eq!(
                    port::resolve_port_for_package(&configs, app.package).unwrap(),
                    app.expected_port,
                    "{}: resolve_port_for_package({})",
                    case.name,
                    app.package
                );
                assert!(
                    configs.task_has_mfe_proxy(&task_id),
                    "{}: task_has_mfe_proxy({task_id})",
                    case.name
                );
                assert!(
                    configs.task_uses_turborepo_proxy(&task_id),
                    "{}: task_uses_turborepo_proxy({task_id})",
                    case.name
                );

                let non_mfe_task = TaskId::new(app.package, "build");
                assert_eq!(
                    configs.dev_task_port(&non_mfe_task),
                    None,
                    "{}: non-MFE task should not have a port",
                    case.name
                );
                assert!(
                    !configs.task_has_mfe_proxy(&non_mfe_task),
                    "{}: non-MFE task should not have MFE proxy",
                    case.name
                );
                assert!(
                    !configs.task_uses_turborepo_proxy(&non_mfe_task),
                    "{}: non-MFE task should not use Turborepo proxy",
                    case.name
                );

                if app.explicit_package_name && !declared_packages.contains(app.application_name) {
                    assert!(
                        matches!(
                            port::resolve_port_for_package(&configs, app.application_name),
                            Err(port::PortResolutionError::PackageNotInConfig(ref name))
                                if name == app.application_name
                        ),
                        "{}: raw application key '{}' should not resolve as a package name when \
                         packageName is '{}'",
                        case.name,
                        app.application_name,
                        app.package
                    );
                }
            }

            let mut expected_missing = case
                .apps
                .iter()
                .filter(|app| app.explicit_package_name)
                .map(|app| app.package.to_owned())
                .collect::<Vec<_>>();
            expected_missing.sort();
            expected_missing.dedup();

            let missing_result = PackageGraphResult::new(
                HashSet::default(),
                [("owner", Ok(Some(config.clone())))].into_iter(),
                HashMap::new(),
            )
            .unwrap();
            assert_eq!(
                missing_result.missing_applications, expected_missing,
                "{}: only missing explicit packageName entries should be reported",
                case.name
            );

            let present_result = PackageGraphResult::new(
                declared_packages,
                [("owner", Ok(Some(config.clone())))].into_iter(),
                HashMap::new(),
            )
            .unwrap();
            assert!(
                present_result.missing_applications.is_empty(),
                "{}: expected no missing applications when packages exist: {:?}",
                case.name,
                present_result.missing_applications
            );

            let qualified_names = case
                .apps
                .iter()
                .map(|app| format!("{}:{}", ToolchainId::JAVASCRIPT, app.package))
                .collect::<Vec<_>>();
            let qualified_set = qualified_names
                .iter()
                .map(String::as_str)
                .collect::<HashSet<_>>();
            let qualified_result = PackageGraphResult::new(
                qualified_set,
                [("owner", Ok(Some(config)))].into_iter(),
                HashMap::new(),
            )
            .unwrap();
            assert!(
                qualified_result.missing_applications.is_empty(),
                "{}: qualified javascript package names should resolve",
                case.name
            );
            for app in case.apps {
                let qualified_pkg = format!("{}:{}", ToolchainId::JAVASCRIPT, app.package);
                let qualified_task = TaskId::new(
                    qualified_pkg.as_str(),
                    app.development_task.unwrap_or("dev"),
                );
                assert_eq!(
                    qualified_result.configs["owner"]
                        .ports
                        .get(&qualified_task)
                        .copied(),
                    Some(app.expected_port),
                    "{}: qualified task port for {qualified_task}",
                    case.name
                );
            }
        }
    }

    #[test]
    fn shared_reference_cases_track_missing_and_resolved_default_apps() {
        for case in REFERENCE_CASES {
            let child_result = || {
                MfeConfig::from_str_with_mfe_dep(case.input, "microfrontends.json", true).map(Some)
            };

            let missing = PackageGraphResult::new(
                HashSet::default(),
                [("child", child_result())].into_iter(),
                HashMap::new(),
            )
            .unwrap();
            assert_eq!(missing.configs, HashMap::new(), "{}: missing", case.name);
            assert_eq!(
                missing.missing_default_apps,
                vec![case.expected_reference.to_owned()],
                "{}: missing default app should be reported",
                case.name
            );

            let default_config = MfeConfig::from_str(
                &format!(
                    r#"{{"version":"1","applications":{{"{}":{{"development":{{"local":3000}}}}}}}}"#,
                    case.expected_reference
                ),
                "microfrontends.json",
            )
            .unwrap();
            let resolved = PackageGraphResult::new(
                HashSet::from_iter([case.expected_reference, "child"]),
                [
                    ("child", child_result()),
                    (case.expected_reference, Ok(Some(default_config.clone()))),
                ]
                .into_iter(),
                HashMap::new(),
            )
            .unwrap();
            assert!(
                resolved.missing_default_apps.is_empty(),
                "{}: resolved default app should not be reported missing",
                case.name
            );
            assert!(resolved.configs.contains_key(case.expected_reference));

            let qualified_ref = format!("{}:{}", ToolchainId::JAVASCRIPT, case.expected_reference);
            let qualified_missing = PackageGraphResult::new(
                HashSet::from_iter([qualified_ref.as_str(), "child"]),
                [("child", child_result())].into_iter(),
                HashMap::new(),
            )
            .unwrap();
            assert_eq!(
                qualified_missing.missing_default_apps,
                vec![qualified_ref.clone()],
                "{}: missing qualified default app should report qualified package name",
                case.name
            );

            let qualified_resolved = PackageGraphResult::new(
                HashSet::from_iter([qualified_ref.as_str(), "child"]),
                [
                    ("child", child_result()),
                    (qualified_ref.as_str(), Ok(Some(default_config))),
                ]
                .into_iter(),
                HashMap::new(),
            )
            .unwrap();
            assert!(
                qualified_resolved.missing_default_apps.is_empty(),
                "{}: resolved qualified default app should not be reported missing",
                case.name
            );
        }
    }

    #[test]
    fn test_turborepo_proxy_selection_respects_mfe_package_and_dependencies() {
        let config = MfeConfig::from_str(
            r#"{"applications":{"web":{},"docs":{"routing":[{"paths":["/docs","/docs/:path*"]}]}}}"#,
            "microfrontends.json",
        )
        .unwrap();
        let web_dev = TaskId::new("web", "dev");

        let no_mfe = PackageGraphResult::new(
            HashSet::from_iter(["web", "docs"]),
            [("web", Ok(Some(config.clone()))), ("bar", Ok(None))].into_iter(),
            HashMap::new(),
        )
        .unwrap();
        assert_eq!(no_mfe.mfe_package, None);
        assert!(!no_mfe.has_mfe_dependency);
        let no_mfe_configs = MicrofrontendsConfigs {
            configs: no_mfe.configs,
            mfe_package: no_mfe.mfe_package,
        };
        assert!(no_mfe_configs.should_use_turborepo_proxy());
        assert!(no_mfe_configs.task_uses_turborepo_proxy(&web_dev));

        let with_mfe_pkg = PackageGraphResult::new(
            HashSet::from_iter(["web", "docs", MICROFRONTENDS_PACKAGE]),
            [
                (MICROFRONTENDS_PACKAGE, Ok(None)),
                ("web", Ok(Some(config.clone()))),
            ]
            .into_iter(),
            HashMap::new(),
        )
        .unwrap();
        assert_eq!(with_mfe_pkg.mfe_package, Some(MICROFRONTENDS_PACKAGE));
        let with_mfe_pkg_configs = MicrofrontendsConfigs {
            configs: with_mfe_pkg.configs,
            mfe_package: with_mfe_pkg.mfe_package,
        };
        assert!(!with_mfe_pkg_configs.should_use_turborepo_proxy());
        assert!(!with_mfe_pkg_configs.task_uses_turborepo_proxy(&web_dev));

        let with_mfe_dep = PackageGraphResult::new(
            HashSet::from_iter(["web", "docs"]),
            [("web", Ok(Some(config)))].into_iter(),
            HashMap::from([("web", true)]),
        )
        .unwrap();
        assert_eq!(with_mfe_dep.mfe_package, None);
        assert!(with_mfe_dep.has_mfe_dependency);
        let with_mfe_dep_configs = MicrofrontendsConfigs {
            configs: with_mfe_dep.configs,
            mfe_package: with_mfe_dep.mfe_package,
        };
        assert!(!with_mfe_dep_configs.should_use_turborepo_proxy());
        assert!(!with_mfe_dep_configs.task_uses_turborepo_proxy(&web_dev));
    }

    #[test]
    fn test_unsupported_version_skips_only_unsupported_package() {
        let config = MfeConfig::from_str(
            r#"{"version":"1","applications":{"web":{}}}"#,
            "microfrontends.json",
        )
        .unwrap();
        let result = PackageGraphResult::new(
            HashSet::default(),
            [
                ("legacy", Err(Error::UnsupportedVersion("2".into()))),
                ("web", Ok(Some(config))),
            ]
            .into_iter(),
            HashMap::new(),
        )
        .unwrap();

        assert!(!result.configs.contains_key("legacy"));
        assert!(result.configs.contains_key("web"));
    }

    #[test]
    fn test_io_err_stops_traversal() {
        let result = PackageGraphResult::new(
            HashSet::default(),
            vec![
                (
                    "a",
                    Err(Error::Io {
                        operation: "test",
                        source: std::io::Error::other("something"),
                    }),
                ),
                (
                    "b",
                    Err(Error::ChildConfig {
                        reference: "main".into(),
                    }),
                ),
            ]
            .into_iter(),
            HashMap::new(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_has_dev_task() {
        let configs = MicrofrontendsConfigs {
            configs: HashMap::new(),
            mfe_package: None,
        };

        let cases: &[(&[TaskId<'static>], bool)] = &[
            (
                &[TaskId::new("web", "dev"), TaskId::new("docs", "build")],
                true,
            ),
            (
                &[TaskId::new("web", "build"), TaskId::new("docs", "lint")],
                false,
            ),
            (&[TaskId::new("web", "dev")], true),
            (&[], false),
        ];

        for (task_ids, expected) in cases {
            assert_eq!(configs.has_dev_task(task_ids.iter()), *expected);
        }
    }

    #[test]
    fn test_config_in_any_package() {
        let config = MfeConfig::from_str(
            r#"{"applications":{"web":{},"docs":{"routing":[{"paths":["/docs","/docs/:path*"]}]}}}"#,
            "microfrontends.json",
        )
        .unwrap();
        let expected_tasks = HashMap::from([
            (TaskId::new("web", "dev"), "web".to_owned()),
            (TaskId::new("docs", "dev"), "docs".to_owned()),
        ]);

        for owner in ["web", "docs"] {
            let configs = MicrofrontendsConfigs::from_configs(
                HashSet::from_iter(["web", "docs"]),
                [(owner, Ok(Some(config.clone())))].into_iter(),
                HashMap::new(),
            )
            .unwrap()
            .expect("config should load from any workspace package");
            assert_eq!(configs.get(owner), Some(&expected_tasks));
        }
    }

    #[test]
    fn test_unknown_key_parse_error_depends_on_mfe_dependency() {
        let strict_error = || {
            MfeConfig::from_str(
                r#"{"version":"1","applications":{"web":{"development":{"local":3000,"task":"dev"}}}}"#,
                "microfrontends.json",
            )
            .map(Some)
        };

        let without_dep = PackageGraphResult::new(
            HashSet::from_iter(["web"]),
            [("web", strict_error())].into_iter(),
            HashMap::new(),
        );
        assert!(
            matches!(without_dep, Err(Error::JsonParse(ref msg)) if msg.contains("Found an unknown key")),
            "strict unknown-key error should propagate without @vercel/microfrontends dependency"
        );

        let with_dep = PackageGraphResult::new(
            HashSet::from_iter(["web"]),
            [("web", strict_error())].into_iter(),
            HashMap::from([("web", true)]),
        )
        .expect(
            "unknown-key error should be ignored when package depends on @vercel/microfrontends",
        );
        assert!(with_dep.configs.is_empty());
    }

    #[test]
    fn test_no_turbo_json_with_mfe() {
        let root_dir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();

        let package_scripts = HashMap::from([
            (PackageName::Root, Vec::new()),
            (
                PackageName::from("web"),
                vec!["dev".to_owned(), "build".to_owned()],
            ),
            (
                PackageName::from("docs"),
                vec!["dev".to_owned(), "build".to_owned()],
            ),
        ]);
        let web_dir = AnchoredSystemPath::new("apps/web").unwrap();
        let docs_dir = AnchoredSystemPath::new("apps/docs").unwrap();

        let microfrontends_configs = MicrofrontendsConfigs::from_configs(
            HashSet::from_iter(["web", "docs"].iter().copied()),
            vec![
                (
                    "web",
                    turborepo_microfrontends::TurborepoMfeConfig::from_str(
                        r#"{"version": "1", "applications": {"web": {}, "docs": {"routing": [{"paths": ["/docs"]}]}}}"#,
                        "mfe.json",
                    )
                    .map(Some),
                ),
                (
                    "docs",
                    Err(turborepo_microfrontends::Error::ChildConfig {
                        reference: "web".into(),
                    }),
                ),
            ]
            .into_iter(),
            {
                let mut deps = std::collections::HashMap::new();
                deps.insert("web", true);
                deps
            },
        )
        .unwrap()
        .expect("configs should be discovered");

        let reader = TurboJsonReader::new(repo_root.to_owned());
        let loader = TurboJsonLoader::workspace_no_turbo_json_with_updater(
            reader,
            [
                (PackageName::from("web"), web_dir),
                (PackageName::from("docs"), docs_dir),
            ]
            .into_iter(),
            package_scripts,
            microfrontends_configs,
        );

        {
            let web_json = loader.load(&PackageName::from("web")).unwrap().unwrap();
            for task_name in ["dev", "build", "proxy"] {
                if let Some(def) = web_json.tasks.get(&TaskName::from(task_name)) {
                    assert_eq!(
                        def.cache.as_ref().map(|cache| *cache.as_inner()),
                        Some(false)
                    );
                    if task_name == "dev" {
                        assert!(
                            def.with
                                .as_ref()
                                .unwrap()
                                .iter()
                                .any(|t| t.as_inner().as_str() == "web#proxy")
                        );
                    }
                } else {
                    panic!("didn't find {task_name}");
                }
            }
        }

        {
            let docs_json = loader.load(&PackageName::from("docs")).unwrap().unwrap();
            for task_name in ["dev"] {
                if let Some(def) = docs_json.tasks.get(&TaskName::from(task_name)) {
                    assert_eq!(
                        def.cache.as_ref().map(|cache| *cache.as_inner()),
                        Some(false)
                    );
                    assert!(
                        def.with
                            .as_ref()
                            .unwrap()
                            .iter()
                            .any(|t| t.as_inner().as_str() == "web#proxy")
                    );
                } else {
                    panic!("didn't find {task_name}");
                }
            }
        }
    }
}
