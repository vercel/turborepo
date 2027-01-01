use futures::StreamExt;
use tracing::Instrument;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};

use crate::{
    bootstrap::javascript::{JavaScriptWorkspace, PackageManagerFallback, ResolvedJavaScript},
    package_json::PackageJson,
    package_manager::{self, JsPackageManager},
    repo_files::RepoFiles,
};

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct WorkspaceData {
    workspace_root: AbsoluteSystemPathBuf,
    package_json: AbsoluteSystemPathBuf,
    turbo_json: Option<AbsoluteSystemPathBuf>,
}

impl WorkspaceData {
    pub fn new(
        package_json: AbsoluteSystemPathBuf,
        turbo_json: Option<AbsoluteSystemPathBuf>,
    ) -> Result<Self, Error> {
        let workspace_root = package_json.parent().ok_or_else(|| {
            Error::InvalidResponse("workspace package.json has no parent directory".into())
        })?;
        if turbo_json
            .as_deref()
            .is_some_and(|turbo_json| turbo_json.parent() != Some(workspace_root))
        {
            return Err(Error::InvalidResponse(
                "workspace turbo.json must be in the same directory as package.json".into(),
            ));
        }

        Ok(Self {
            workspace_root: workspace_root.to_owned(),
            package_json,
            turbo_json,
        })
    }

    pub fn workspace_root(&self) -> &AbsoluteSystemPath {
        &self.workspace_root
    }

    pub fn package_json(&self) -> &AbsoluteSystemPath {
        &self.package_json
    }

    pub fn turbo_json(&self) -> Option<&AbsoluteSystemPath> {
        self.turbo_json.as_deref()
    }

    pub fn into_paths(self) -> (AbsoluteSystemPathBuf, Option<AbsoluteSystemPathBuf>) {
        (self.package_json, self.turbo_json)
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveryResponse {
    pub workspaces: Vec<WorkspaceData>,
    pub package_manager: JsPackageManager,
}

#[derive(Debug)]
struct SharedPackageManagerError(std::sync::Arc<package_manager::Error>);

impl std::fmt::Display for SharedPackageManagerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for SharedPackageManagerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("Discovery unavailable")]
    Unavailable,
    #[error("Invalid discovery response: {0}")]
    InvalidResponse(String),
    #[error("Discovery failed: {0}")]
    Failed(Box<dyn std::error::Error + Send + Sync>),
}

#[derive(thiserror::Error, Debug)]
#[error(
    "Found both turbo.json and turbo.jsonc in the same directory: {directory}\nRemove either \
     turbo.json or turbo.jsonc so there is only one."
)]
pub struct MultipleTurboConfigsError {
    pub directory: String,
}

pub fn select_turbo_config_path(
    directory: &turbopath::AbsoluteSystemPath,
    turbo_json_exists: bool,
    turbo_jsonc_exists: bool,
) -> Result<Option<AbsoluteSystemPathBuf>, MultipleTurboConfigsError> {
    match (turbo_json_exists, turbo_jsonc_exists) {
        (true, true) => Err(MultipleTurboConfigsError {
            directory: directory.to_string(),
        }),
        (true, false) => Ok(Some(directory.join_component("turbo.json"))),
        (false, true) => Ok(Some(directory.join_component("turbo.jsonc"))),
        (false, false) => Ok(None),
    }
}

pub async fn discover_turbo_config_path(
    directory: &turbopath::AbsoluteSystemPath,
) -> Result<Option<AbsoluteSystemPathBuf>, Error> {
    let turbo_json = directory.join_component("turbo.json");
    let turbo_jsonc = directory.join_component("turbo.jsonc");
    let (turbo_json_exists, turbo_jsonc_exists) = tokio::join!(
        tokio::fs::try_exists(turbo_json.as_path()),
        tokio::fs::try_exists(turbo_jsonc.as_path())
    );

    select_turbo_config_path(
        directory,
        turbo_json_exists.unwrap_or_default(),
        turbo_jsonc_exists.unwrap_or_default(),
    )
    .map_err(|error| Error::Failed(Box::new(error)))
}

/// The future returned by a [`PackageDiscovery`] call.
pub type DiscoveryFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<DiscoveryResponse, Error>> + Send + 'a>,
>;

/// Defines a strategy for discovering packages on the filesystem.
pub trait PackageDiscovery {
    /// Discover packages on the filesystem. In the event that this would block,
    /// some strategies may return `Err(Error::Unavailable)`. If you want to
    /// wait, use `discover_packages_blocking` which will wait for the result.
    fn discover_packages(&self) -> DiscoveryFuture<'_>;

    /// Discover packages on the filesystem, blocking until the result is ready.
    fn discover_packages_blocking(&self) -> DiscoveryFuture<'_>;
}

/// A closure is a discovery strategy when both discovery modes can return the
/// same result (for example, in-memory test inputs). Strategies that
/// distinguish non-blocking from blocking discovery should implement the trait
/// directly.
impl<F, Fut> PackageDiscovery for F
where
    F: Fn() -> Fut + Send + Sync,
    Fut: std::future::Future<Output = Result<DiscoveryResponse, Error>> + Send + 'static,
{
    fn discover_packages(&self) -> DiscoveryFuture<'_> {
        Box::pin(self())
    }

    fn discover_packages_blocking(&self) -> DiscoveryFuture<'_> {
        self.discover_packages()
    }
}

pub trait PackageDiscoveryBuilder {
    type Output: PackageDiscovery;
    type Error: std::error::Error;

    fn build(self) -> Result<Self::Output, Self::Error>;

    /// Share a workspace resolution already performed for this graph, so
    /// discovery does not resolve the package manager or globs again.
    fn with_resolved_javascript(self, _resolved: Option<ResolvedJavaScript>) -> Self
    where
        Self: Sized,
    {
        self
    }
}

pub struct LocalPackageDiscovery {
    repo_root: AbsoluteSystemPathBuf,
    package_manager: JsPackageManager,
    resolved: Option<ResolvedJavaScript>,
    discover_turbo_json: bool,
    repo_files: RepoFiles,
}

impl LocalPackageDiscovery {
    pub fn new(repo_root: AbsoluteSystemPathBuf, package_manager: JsPackageManager) -> Self {
        Self {
            repo_root,
            package_manager,
            resolved: None,
            discover_turbo_json: true,
            repo_files: RepoFiles::new(),
        }
    }

    /// The workspace globs this discovery resolved, or reads them from the
    /// package manager when the discovery was built without a resolution.
    pub fn workspace_globs(&self) -> Result<crate::workspaces::WorkspaceGlobs, String> {
        match self.resolved.as_ref().map(ResolvedJavaScript::globs) {
            Some(Ok(globs)) => Ok(globs.clone()),
            Some(Err(error)) => Err(error.to_string()),
            None => self
                .package_manager
                .get_workspace_globs(&self.repo_root, &self.repo_files)
                .map_err(|error| error.to_string()),
        }
    }
}

pub struct LocalPackageDiscoveryBuilder {
    repo_root: AbsoluteSystemPathBuf,
    package_manager: Option<JsPackageManager>,
    resolved_javascript: Option<ResolvedJavaScript>,
    package_json: Option<PackageJson>,
    allow_missing_package_manager: bool,
    discover_turbo_json: bool,
    repo_files: RepoFiles,
}

impl LocalPackageDiscoveryBuilder {
    pub fn new(
        repo_root: AbsoluteSystemPathBuf,
        package_manager: Option<JsPackageManager>,
        package_json: Option<PackageJson>,
    ) -> Self {
        Self {
            repo_root,
            package_manager,
            resolved_javascript: None,
            package_json,
            allow_missing_package_manager: false,
            discover_turbo_json: true,
            repo_files: RepoFiles::new(),
        }
    }

    pub fn with_allow_no_package_manager(&mut self, allow_missing_package_manager: bool) {
        self.allow_missing_package_manager = allow_missing_package_manager;
    }

    pub fn with_package_manager(&mut self, package_manager: Option<JsPackageManager>) -> &mut Self {
        self.package_manager = package_manager;
        self
    }

    pub(crate) fn with_turbo_json_discovery(&mut self, discover_turbo_json: bool) -> &mut Self {
        self.discover_turbo_json = discover_turbo_json;
        self
    }

    /// Share the calling invocation's parsed repository files.
    pub fn with_repo_files(&mut self, repo_files: RepoFiles) -> &mut Self {
        self.repo_files = repo_files;
        self
    }
}

impl PackageDiscoveryBuilder for LocalPackageDiscoveryBuilder {
    type Output = LocalPackageDiscovery;
    type Error = package_manager::Error;

    fn build(self) -> Result<Self::Output, Self::Error> {
        let fallback = if self.allow_missing_package_manager {
            PackageManagerFallback::Detect
        } else {
            PackageManagerFallback::DeclarationOnly
        };
        let (package_manager, resolved) = match (self.package_manager, self.resolved_javascript) {
            (Some(package_manager), resolved) => (package_manager, resolved),
            (None, Some(resolved)) => {
                if self.allow_missing_package_manager {
                    (*resolved.package_manager(), Some(resolved))
                } else {
                    let package_json = self.package_json.map(Ok).unwrap_or_else(|| {
                        PackageJson::load(&self.repo_root.join_component("package.json"))
                    })?;
                    let strict =
                        JsPackageManager::get_package_manager(&self.repo_root, &package_json)?;
                    (strict, Some(resolved))
                }
            }
            (None, None) => {
                let package_json = self.package_json.map(Ok).unwrap_or_else(|| {
                    PackageJson::load(&self.repo_root.join_component("package.json"))
                })?;
                let resolved = JavaScriptWorkspace::resolve(
                    &self.repo_root,
                    &package_json,
                    &self.repo_files,
                    fallback,
                )?;
                (*resolved.package_manager(), Some(resolved))
            }
        };

        Ok(LocalPackageDiscovery {
            repo_root: self.repo_root,
            package_manager,
            resolved,
            discover_turbo_json: self.discover_turbo_json,
            repo_files: self.repo_files,
        })
    }

    fn with_resolved_javascript(mut self, resolved: Option<ResolvedJavaScript>) -> Self {
        self.resolved_javascript = resolved;
        self
    }
}

impl PackageDiscovery for LocalPackageDiscovery {
    #[expect(
        clippy::expect_used,
        reason = "globbed package.json paths have a parent directory"
    )]
    fn discover_packages(&self) -> DiscoveryFuture<'_> {
        Box::pin(async move {
            tracing::debug!("discovering packages using local strategy");

            let glob_span = tracing::info_span!("workspace_glob_walk").entered();
            let package_paths = match self.resolved.as_ref().map(ResolvedJavaScript::globs) {
                Some(Ok(globs)) => match globs.get_package_jsons(&self.repo_root) {
                    Ok(packages) => packages.collect::<Vec<_>>(),
                    Err(error) => {
                        return Err(Error::Failed(Box::new(
                            package_manager::Error::WorkspaceGlob(error),
                        )));
                    }
                },
                Some(Err(error)) => match error.as_ref() {
                    package_manager::Error::Workspace(_) => {
                        return Ok(DiscoveryResponse {
                            workspaces: vec![],
                            package_manager: self.package_manager,
                        });
                    }
                    _ => {
                        return Err(Error::Failed(Box::new(SharedPackageManagerError(
                            std::sync::Arc::clone(error),
                        ))));
                    }
                },
                None => match self
                    .package_manager
                    .get_package_jsons(&self.repo_root, &self.repo_files)
                {
                    Ok(packages) => packages.collect::<Vec<_>>(),
                    Err(package_manager::Error::Workspace(_)) => {
                        return Ok(DiscoveryResponse {
                            workspaces: vec![],
                            package_manager: self.package_manager,
                        });
                    }
                    Err(e) => return Err(Error::Failed(Box::new(e))),
                },
            };

            drop(glob_span);

            if !self.discover_turbo_json {
                return Ok(DiscoveryResponse {
                    workspaces: package_paths
                        .into_iter()
                        .map(|package_json| WorkspaceData::new(package_json, None))
                        .collect::<Result<_, _>>()?,
                    package_manager: self.package_manager,
                });
            }

            futures::stream::iter(package_paths.into_iter().map(|path| async move {
                let package_dir = path.parent().expect("non-root");
                let turbo_json = discover_turbo_config_path(package_dir).await?;

                WorkspaceData::new(path, turbo_json)
            }))
            .buffered(64)
            .collect::<Vec<Result<WorkspaceData, Error>>>()
            .instrument(tracing::info_span!("turbo_json_stat_stream"))
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .map(|workspaces| DiscoveryResponse {
                workspaces,
                package_manager: self.package_manager,
            })
        })
    }

    fn discover_packages_blocking(&self) -> DiscoveryFuture<'_> {
        self.discover_packages()
    }
}

impl<T: PackageDiscovery> PackageDiscoveryBuilder for T {
    type Output = T;
    type Error = std::convert::Infallible;

    fn build(self) -> Result<Self::Output, Self::Error> {
        Ok(self)
    }
}

pub struct CachingPackageDiscovery {
    primary: Box<dyn PackageDiscovery + Send + Sync>,
    data: async_once_cell::OnceCell<DiscoveryResponse>,
}

impl CachingPackageDiscovery {
    pub fn new<P: PackageDiscovery + Send + Sync + 'static>(primary: P) -> Self {
        Self::from_boxed(Box::new(primary))
    }

    pub fn from_boxed(primary: Box<dyn PackageDiscovery + Send + Sync>) -> Self {
        Self {
            primary,
            data: Default::default(),
        }
    }
}

impl PackageDiscovery for CachingPackageDiscovery {
    fn discover_packages(&self) -> DiscoveryFuture<'_> {
        Box::pin(async move {
            tracing::debug!("discovering packages using caching strategy");
            self.data
                .get_or_try_init(async {
                    tracing::debug!("discovering packages using primary strategy");
                    self.primary.discover_packages().await
                })
                .await
                .map(ToOwned::to_owned)
        })
    }

    fn discover_packages_blocking(&self) -> DiscoveryFuture<'_> {
        Box::pin(async move {
            tracing::debug!("discovering packages using caching strategy");
            self.data
                .get_or_try_init(async {
                    tracing::debug!("discovering packages using primary strategy");
                    self.primary.discover_packages_blocking().await
                })
                .await
                .map(ToOwned::to_owned)
        })
    }
}

#[cfg(test)]
mod local_tests {
    use tempfile::TempDir;
    use turbopath::AbsoluteSystemPath;

    use super::*;

    #[test]
    fn workspace_data_owns_valid_workspace_paths() {
        let (_dir, repo_root) = npm_workspace();
        let workspace_root = repo_root.join_components(&["apps", "web"]);
        let package_json = workspace_root.join_component("package.json");
        let turbo_json = workspace_root.join_component("turbo.json");

        let workspace = WorkspaceData::new(package_json.clone(), Some(turbo_json.clone())).unwrap();
        assert_eq!(workspace.workspace_root(), &*workspace_root);
        assert_eq!(workspace.package_json(), &*package_json);
        assert_eq!(workspace.turbo_json(), Some(&*turbo_json));

        let other_turbo_json = repo_root.join_components(&["apps", "other", "turbo.json"]);
        assert!(WorkspaceData::new(package_json, Some(other_turbo_json)).is_err());

        let other_manifest = workspace_root.join_component("pyproject.toml");
        assert!(WorkspaceData::new(other_manifest, None).is_ok());
    }

    fn npm_workspace() -> (TempDir, AbsoluteSystemPathBuf) {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("apps/web")).unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"workspaces":["apps/*"]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("apps/web/package.json"),
            r#"{"name":"web"}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("apps/web/turbo.json"), "{}").unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(dir.path())
            .unwrap()
            .to_owned();
        (dir, repo_root)
    }

    #[tokio::test]
    async fn turbo_json_discovery_can_be_disabled() {
        let (_dir, repo_root) = npm_workspace();

        let with_turbo_json =
            LocalPackageDiscovery::new(repo_root.clone(), JsPackageManager::npm())
                .discover_packages()
                .await
                .unwrap();
        assert_eq!(with_turbo_json.workspaces.len(), 1);
        assert!(with_turbo_json.workspaces[0].turbo_json.is_some());

        let mut builder =
            LocalPackageDiscoveryBuilder::new(repo_root, Some(JsPackageManager::npm()), None);
        builder.with_turbo_json_discovery(false);
        let without_turbo_json = builder.build().unwrap().discover_packages().await.unwrap();
        assert_eq!(without_turbo_json.workspaces.len(), 1);
        assert!(without_turbo_json.workspaces[0].turbo_json.is_none());
    }

    #[tokio::test]
    async fn discovers_turbo_jsonc_and_rejects_duplicate_configs() {
        let (_dir, repo_root) = npm_workspace();
        let workspace_dir = repo_root.join_components(&["apps", "web"]);
        let turbo_json = workspace_dir.join_component("turbo.json");
        let turbo_jsonc = workspace_dir.join_component("turbo.jsonc");

        turbo_json.remove_file().unwrap();
        turbo_jsonc.create_with_contents("{}").unwrap();

        let discovery = LocalPackageDiscovery::new(repo_root.clone(), JsPackageManager::npm())
            .discover_packages()
            .await
            .unwrap();
        assert_eq!(discovery.workspaces[0].turbo_json, Some(turbo_jsonc));

        turbo_json.create_with_contents("{}").unwrap();

        let error = LocalPackageDiscovery::new(repo_root, JsPackageManager::npm())
            .discover_packages()
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Found both turbo.json and turbo.jsonc")
        );
    }

    #[tokio::test]
    async fn discovers_expected_nested_member_paths_and_handles_no_manifest_and_single_package() {
        // Isolated empty root (no package.json) fails cleanly at build time.
        let empty_dir = TempDir::new().unwrap();
        let empty_root = AbsoluteSystemPathBuf::try_from(empty_dir.path()).unwrap();
        assert!(matches!(
            LocalPackageDiscoveryBuilder::new(empty_root, None, None).build(),
            Err(package_manager::Error::PackageJson(_))
        ));

        // Single-package root without workspaces discovers zero child workspaces.
        let single_dir = TempDir::new().unwrap();
        let single_root = AbsoluteSystemPathBuf::try_from(single_dir.path()).unwrap();
        single_root
            .join_component("package.json")
            .create_with_contents(r#"{"name":"single","packageManager":"npm@10.0.0"}"#)
            .unwrap();
        let single = LocalPackageDiscovery::new(single_root, JsPackageManager::npm())
            .discover_packages()
            .await
            .unwrap();
        assert!(single.workspaces.is_empty());
        assert_eq!(single.package_manager, JsPackageManager::npm());

        // Multi-package root with nested members, exclusions, and an isolated sibling
        // root.
        let repo_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_dir.path()).unwrap();
        let sibling_dir = TempDir::new().unwrap();
        let sibling_root = AbsoluteSystemPathBuf::try_from(sibling_dir.path()).unwrap();
        sibling_root
            .join_component("package.json")
            .create_with_contents(r#"{"name":"sibling"}"#)
            .unwrap();

        repo_root
            .join_component("package.json")
            .create_with_contents(
                r#"{"name":"root","packageManager":"npm@10.0.0","workspaces":["apps/*","packages/*","!packages/excluded"]}"#,
            )
            .unwrap();

        let web_dir = repo_root.join_components(&["apps", "web"]);
        let ui_dir = repo_root.join_components(&["packages", "ui"]);
        let excluded_dir = repo_root.join_components(&["packages", "excluded"]);
        for (dir, name) in [
            (&web_dir, "web"),
            (&ui_dir, "ui"),
            (&excluded_dir, "excluded"),
        ] {
            dir.create_dir_all().unwrap();
            dir.join_component("package.json")
                .create_with_contents(format!(r#"{{"name":"{name}"}}"#))
                .unwrap();
        }
        let web_turbo = web_dir.join_component("turbo.json");
        let ui_turbo = ui_dir.join_component("turbo.jsonc");
        web_turbo.create_with_contents("{}").unwrap();
        ui_turbo.create_with_contents("{}").unwrap();

        #[cfg(unix)]
        let linked_pkg_dir = {
            // In-repo symlinked workspace member is discovered with its turbo.json.
            let target = repo_root.join_components(&["vendor", "linked"]);
            target.create_dir_all().unwrap();
            target
                .join_component("package.json")
                .create_with_contents(r#"{"name":"linked"}"#)
                .unwrap();
            target
                .join_component("turbo.json")
                .create_with_contents("{}")
                .unwrap();
            let linked = repo_root.join_components(&["packages", "linked"]);
            std::os::unix::fs::symlink(target.as_std_path(), linked.as_std_path()).unwrap();
            linked
        };

        let discovery = LocalPackageDiscovery::new(repo_root.clone(), JsPackageManager::npm())
            .discover_packages()
            .await
            .unwrap();
        let mut actual: Vec<_> = discovery
            .workspaces
            .into_iter()
            .map(|ws| {
                (
                    ws.workspace_root().to_owned(),
                    ws.package_json().to_owned(),
                    ws.turbo_json().map(ToOwned::to_owned),
                )
            })
            .collect();
        actual.sort();

        let mut expected = vec![
            (
                web_dir.clone(),
                web_dir.join_component("package.json"),
                Some(web_turbo),
            ),
            (
                ui_dir.clone(),
                ui_dir.join_component("package.json"),
                Some(ui_turbo),
            ),
        ];
        #[cfg(unix)]
        expected.push((
            linked_pkg_dir.clone(),
            linked_pkg_dir.join_component("package.json"),
            Some(linked_pkg_dir.join_component("turbo.json")),
        ));
        expected.sort();

        assert_eq!(actual, expected);

        // A symlink escaping outside the isolated repo root is explicitly rejected.
        #[cfg(unix)]
        {
            let escaped = repo_root.join_components(&["packages", "escaped"]);
            std::os::unix::fs::symlink(sibling_root.as_std_path(), escaped.as_std_path()).unwrap();
            let err = LocalPackageDiscovery::new(repo_root, JsPackageManager::npm())
                .discover_packages()
                .await
                .unwrap_err();
            assert!(
                matches!(err, Error::Failed(_)) && err.to_string().contains("escaped"),
                "expected WorkspacePackageOutsideRepo error for escaped symlink, got: {err:?}"
            );
        }
    }
}

#[cfg(test)]
mod caching_tests {
    use tokio::runtime::Runtime;

    use super::*;
    use crate::test_support::StaticPackageDiscovery;

    #[test]
    fn test_caching_package_discovery() {
        let rt = Runtime::new().unwrap();
        rt.block_on(async {
            let primary = StaticPackageDiscovery::empty(JsPackageManager::npm());
            let observed = primary.clone();
            let discovery = CachingPackageDiscovery::new(primary);

            let _first_result = discovery.discover_packages().await.unwrap();
            assert_eq!(observed.calls(), 1);

            let _second_result = discovery.discover_packages().await.unwrap();
            assert_eq!(observed.calls(), 1);
        });
    }
}
