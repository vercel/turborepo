use std::{ffi::OsStr, path::Path, sync::Arc};

use tokio::{
    sync::{broadcast, watch},
    task::JoinHandle,
};
use turborepo_config::{CONFIG_FILE, resolve_turbo_config_path};
use turborepo_ecosystems::repository_loader::{LoadOptions, RepositoryLoader};
use turborepo_filewatch::WatchScope;
use turborepo_repository::package_graph::{PackageGraph, RepositoryDiscoverySnapshot};
use turborepo_turbo_json::RootConfig;

use crate::{
    PackageChangeEvent, PackageChangesWatcher, PackageChangesWatcherArgs, RepositoryDiscoveryError,
};

pub struct RediscoveringPackageChangesWatcher {
    _handle: JoinHandle<()>,
    package_changes_rx: broadcast::Receiver<PackageChangeEvent>,
    repository_discovery_rx: watch::Receiver<Option<Arc<RepositoryDiscoverySnapshot>>>,
}

impl RediscoveringPackageChangesWatcher {
    pub fn new(args: PackageChangesWatcherArgs) -> Self {
        let (package_changes_tx, package_changes_rx) = broadcast::channel(16);
        let (repository_discovery_tx, repository_discovery_rx) = watch::channel(None);
        let _handle = tokio::spawn(async move {
            if let Some(snapshot) = repository_discovery_snapshot(&args).await {
                repository_discovery_tx.send_replace(Some(Arc::new(snapshot)));
            }

            let scope = WatchScope::predicate(should_rediscover);
            let Ok(mut events) = args.file_events.subscribe(scope).await else {
                return;
            };

            loop {
                match events.recv().await {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        if let Some(snapshot) = repository_discovery_snapshot(&args).await {
                            repository_discovery_tx.send_replace(Some(Arc::new(snapshot)));
                        }
                        let _ = package_changes_tx.send(PackageChangeEvent::Rediscover);
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });

        Self {
            _handle,
            package_changes_rx,
            repository_discovery_rx,
        }
    }
}

async fn repository_discovery_snapshot(
    args: &PackageChangesWatcherArgs,
) -> Option<RepositoryDiscoverySnapshot> {
    repository_graph(
        &args.repo_root,
        args.custom_turbo_json_path.as_ref(),
        args.allow_no_package_manager,
    )
    .await
    .map(|graph| graph.repository_discovery_snapshot())
}

async fn repository_graph(
    repo_root: &turbopath::AbsoluteSystemPath,
    custom_turbo_json_path: Option<&turbopath::AbsoluteSystemPathBuf>,
    allow_no_package_manager: bool,
) -> Option<PackageGraph> {
    let config_path = match custom_turbo_json_path {
        Some(path) => path.clone(),
        None => resolve_turbo_config_path(repo_root)
            .unwrap_or_else(|_| repo_root.join_component(CONFIG_FILE)),
    };
    let future_flags = match RootConfig::read(repo_root, &config_path) {
        Ok(Some(root)) => root.future_flags(),
        Ok(None) => Default::default(),
        Err(error) => {
            tracing::debug!(
                ?error,
                "root turbo config unavailable to daemon discovery; using default future flags"
            );
            Default::default()
        }
    };
    let graph_features = RepositoryLoader::new(&future_flags);
    let observation = match graph_features.observe_root(repo_root) {
        Ok(observation) => observation,
        Err(error) => {
            tracing::debug!(?error, "root packages unavailable to daemon discovery");
            return None;
        }
    };
    graph_features
        .load(
            observation,
            LoadOptions::new().with_allow_no_package_manager(allow_no_package_manager),
        )
        .await
        .ok()
}

fn should_rediscover(path: &Path) -> bool {
    !path.components().any(|component| {
        component.as_os_str() == OsStr::new(".git") || component.as_os_str() == OsStr::new(".turbo")
    })
}

impl PackageChangesWatcher for RediscoveringPackageChangesWatcher {
    async fn package_changes(&self) -> broadcast::Receiver<PackageChangeEvent> {
        self.package_changes_rx.resubscribe()
    }

    async fn repository_discovery(
        &self,
    ) -> Option<Result<Arc<RepositoryDiscoverySnapshot>, RepositoryDiscoveryError>> {
        self.repository_discovery_rx.borrow().clone().map(Ok)
    }

    async fn repository_discovery_blocking(
        &self,
    ) -> Result<Arc<RepositoryDiscoverySnapshot>, RepositoryDiscoveryError> {
        let mut receiver = self.repository_discovery_rx.clone();
        loop {
            if let Some(snapshot) = receiver.borrow_and_update().clone() {
                return Ok(snapshot);
            }
            receiver
                .changed()
                .await
                .map_err(|_| RepositoryDiscoveryError::Unavailable)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, path::Path};

    use turbopath::AbsoluteSystemPathBuf;

    use super::*;

    #[test]
    fn ignores_daemon_and_git_files() {
        assert!(!super::should_rediscover(Path::new(
            "repo/.turbo/cookies/1"
        )));
        assert!(!super::should_rediscover(Path::new("repo/.git/index")));
        assert!(super::should_rediscover(Path::new(
            "repo/apps/web/package.json"
        )));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn native_packages_require_enabled_future_flags() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::new(temp.path().to_string_lossy().to_string())
            .unwrap()
            .to_realpath()
            .unwrap();
        write(
            &root,
            "package.json",
            r#"{"name":"root","packageManager":"npm@10.5.0","workspaces":["packages/*"]}"#,
        );
        write(&root, "package-lock.json", r#"{"lockfileVersion":3}"#);
        write(&root, "packages/web/package.json", r#"{"name":"web"}"#);
        write(
            &root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \
             \"2\"\n\n[workspace.metadata]\nname = \"native\"\n",
        );
        write(
            &root,
            "crates/app/Cargo.toml",
            "[package]\nname = \"native-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&root, "crates/app/src/lib.rs", "");
        write(
            &root,
            "Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"native-app\"\nversion = \"0.1.0\"\n",
        );

        let packages = |graph: PackageGraph| -> BTreeSet<String> {
            graph
                .package_task_contexts()
                .map(|context| context.package().as_str().to_string())
                .collect()
        };

        let disabled = super::repository_graph(&root, None, false)
            .await
            .expect("JavaScript repository still loads without the Cargo flag");
        let disabled = packages(disabled);
        assert!(
            disabled.contains("web"),
            "JavaScript member missing: {disabled:?}"
        );
        assert!(
            !disabled.contains("native-app") && !disabled.contains("native"),
            "Cargo packages require the flag: {disabled:?}"
        );

        write(
            &root,
            "turbo.json",
            r#"{"globalEnv":["$FOO"],"futureFlags":{"experimentalCargoWorkspaces":true}}"#,
        );
        let enabled = super::repository_graph(&root, None, false)
            .await
            .expect("unrelated root config errors must not block discovery");
        let enabled = packages(enabled);
        assert!(
            enabled.contains("web"),
            "JavaScript member missing: {enabled:?}"
        );
        assert!(
            enabled.contains("native-app") && enabled.contains("native"),
            "future flags still apply when unrelated config fields are invalid: {enabled:?}"
        );

        root.join_component("turbo.json")
            .create_with_contents("{")
            .unwrap();
        let malformed = super::repository_graph(&root, None, false)
            .await
            .expect("malformed turbo.json must not block package discovery");
        let malformed = packages(malformed);
        assert!(
            malformed.contains("web"),
            "JavaScript member missing with malformed root config: {malformed:?}"
        );
        assert!(
            !malformed.contains("native-app") && !malformed.contains("native"),
            "malformed root config must use default flags: {malformed:?}"
        );
    }

    fn write(root: &turbopath::AbsoluteSystemPath, path: &str, contents: &str) {
        let path = root.join_components(&path.split('/').collect::<Vec<_>>());
        path.ensure_dir()
            .and_then(|()| path.create_with_contents(contents))
            .unwrap();
    }
}
