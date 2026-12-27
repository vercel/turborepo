use thiserror::Error;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_ecosystems::repository_loader::{LoadOptions, RepositoryLoader};
use turborepo_microfrontends_config::{
    MicrofrontendsConfigs,
    port::{PortResolutionError, resolve_port_for_directory},
};
use turborepo_repository::{
    package_graph::{LazyPackageGraph, PackageGraph},
    toolchain::ProbeEnv,
};
use turborepo_telemetry::events::command::CommandEventBuilder;

use crate::{
    cli::{CliCommand, Error as CliError},
    commands::{RunCtx, managed},
};

#[derive(Debug, Error)]
pub enum Error {
    #[error("Failed to get current working directory: {0}")]
    Cwd(#[from] turbopath::PathError),
    #[error("Failed to read package.json: {0}")]
    PackageJson(#[from] turborepo_repository::package_json::Error),
    #[error("Failed to build package graph: {0}")]
    PackageGraph(#[from] turborepo_repository::package_graph::Error),
    #[error("Failed to load microfrontends configuration: {0}")]
    MicrofrontendsConfig(#[from] turborepo_microfrontends::Error),
    #[error("No microfrontends configuration found")]
    NoMicrofrontendsConfig,
    #[error(transparent)]
    PortResolution(#[from] PortResolutionError),
    #[error(transparent)]
    Managed(#[from] turborepo_run::Error),
}

/// Prints the development port for the current package.
pub(crate) struct GetMfePort;

impl CliCommand for GetMfePort {
    type Context = RunCtx;
    const NAME: &'static str = "get-mfe-port";

    async fn run(self, base: RunCtx, _event: CommandEventBuilder) -> Result<i32, CliError> {
        let port = get_port_for_current_package(&base).await?;

        // Output just the port number
        turborepo_stdio::stdoutln!("{}", port);

        Ok(0)
    }
}

async fn get_port_for_current_package(base: &RunCtx) -> Result<u16, Error> {
    let cwd = AbsoluteSystemPathBuf::cwd()?;
    get_port_for_current_package_at(base, &cwd).await
}

async fn build_package_graph(base: &RunCtx) -> Result<LazyPackageGraph, Error> {
    let managed = managed::select_for_discovery(base)?;
    let probe_env = match managed {
        Some(tools) => tools
            .probe_env()
            .map_err(turborepo_run::Error::ManagedTools)?,
        None => ProbeEnv::default(),
    };
    let repo_root = &base.repo_root;
    let features = RepositoryLoader::new(&base.opts().future_flags).with_probe_env(probe_env);
    let observation = features.observe_root(repo_root)?;

    Ok(features
        .load_lazy(
            observation,
            LoadOptions::new()
                .with_single_package_mode(base.opts().run_opts.single_package)
                .with_allow_no_package_manager(base.opts().repo_opts.allow_no_package_manager),
        )
        .await?)
}

fn load_microfrontends_configs(
    base: &RunCtx,
    package_graph: &PackageGraph,
) -> Result<MicrofrontendsConfigs, Error> {
    MicrofrontendsConfigs::from_disk(&base.repo_root, package_graph)?
        .ok_or(Error::NoMicrofrontendsConfig)
}

async fn get_port_for_current_package_at(
    base: &RunCtx,
    cwd: &AbsoluteSystemPath,
) -> Result<u16, Error> {
    let package_graph = build_package_graph(base).await?;
    let mfe_configs = load_microfrontends_configs(base, package_graph.graph())?;

    Ok(resolve_port_for_directory(
        package_graph.graph(),
        &base.repo_root,
        cwd,
        &mfe_configs,
    )?)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;
    use turborepo_style::ColorConfig;

    use super::*;
    use crate::config::TurborepoConfigBuilder;

    fn setup_test_repo(tmp: &TempDir) -> AbsoluteSystemPathBuf {
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path().to_path_buf()).unwrap();

        repo_root
            .join_component("package.json")
            .create_with_contents(
                r#"{
                "name": "root",
                "packageManager": "pnpm@9.0.0",
                "workspaces": ["apps/*", "apps/*/packages/*"]
            }"#,
            )
            .unwrap();
        repo_root
            .join_component("pnpm-workspace.yaml")
            .create_with_contents("packages:\n  - 'apps/*'\n  - 'apps/*/packages/*'\n")
            .unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents(r#"{"$schema": "https://turbo.build/schema.json"}"#)
            .unwrap();

        repo_root
    }

    fn create_run_ctx(repo_root: AbsoluteSystemPathBuf) -> RunCtx {
        let config = TurborepoConfigBuilder::new(&repo_root).build().unwrap();

        RunCtx::from_config(
            &crate::cli::Args::default(),
            repo_root,
            "test-version",
            ColorConfig::new(false),
            &crate::Env::default(),
            &config,
            None,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn cli_wires_current_directory_to_the_configured_port() {
        let tmp = TempDir::new().unwrap();
        let repo_root = setup_test_repo(&tmp);
        let app_dir = repo_root.join_components(&["apps", "web"]);
        app_dir.join_component("src").create_dir_all().unwrap();
        app_dir
            .join_component("package.json")
            .create_with_contents(r#"{"name":"web"}"#)
            .unwrap();
        app_dir
            .join_component("microfrontends.json")
            .create_with_contents(
                r#"{"version":"1","applications":{"web":{"development":{"local":3001}}}}"#,
            )
            .unwrap();
        let base = create_run_ctx(repo_root);

        assert_eq!(
            get_port_for_current_package_at(&base, &app_dir.join_component("src"))
                .await
                .unwrap(),
            3001
        );
    }
}
