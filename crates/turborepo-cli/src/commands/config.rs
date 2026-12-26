use camino::Utf8Path;
use serde::Serialize;
use turbopath::AbsoluteSystemPathBuf;
use turborepo_repository::repository_loader::{LoadOptions, RepositoryLoader};
use turborepo_telemetry::events::command::CommandEventBuilder;
use turborepo_turbo_json::RootConfig;
use turborepo_types::{EnvMode, UIMode};

use crate::{
    cli::{self, CliCommand},
    config::ResolvedConfig,
};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfigOutput<'a> {
    api_url: &'a str,
    login_url: &'a str,
    team_slug: Option<&'a str>,
    team_id: Option<&'a str>,
    signature: bool,
    preflight: bool,
    timeout: u64,
    upload_timeout: u64,
    enabled: bool,
    ui: UIMode,
    // Absent for a pure Cargo workspace, which has no JavaScript package
    // manager.
    #[serde(skip_serializing_if = "Option::is_none")]
    package_manager: Option<&'static str>,
    daemon: Option<bool>,
    env_mode: EnvMode,
    scm_base: Option<&'a str>,
    scm_head: Option<&'a str>,
    cache_dir: &'a Utf8Path,
    concurrency: Option<&'a str>,
}

/// Prints the resolved configuration for the current repository.
pub(crate) struct Config;

/// The repository and configuration resolved once for the invocation.
pub(crate) struct ConfigContext {
    repo_root: AbsoluteSystemPathBuf,
    config: ResolvedConfig,
    root_config: Option<RootConfig>,
}

impl ConfigContext {
    pub(crate) fn new(
        repo_root: AbsoluteSystemPathBuf,
        config: ResolvedConfig,
        root_config: Option<RootConfig>,
    ) -> Self {
        Self {
            repo_root,
            config,
            root_config,
        }
    }
}

impl CliCommand for Config {
    type Context = ConfigContext;
    const NAME: &'static str = "config";

    async fn run(
        self,
        context: ConfigContext,
        _event: CommandEventBuilder,
    ) -> Result<i32, cli::Error> {
        run(
            context.repo_root,
            &context.config,
            context.root_config.as_ref(),
        )
        .await?;
        Ok(0)
    }
}

async fn run(
    repo_root: AbsoluteSystemPathBuf,
    config: &ResolvedConfig,
    root_config: Option<&RootConfig>,
) -> Result<(), cli::Error> {
    let future_flags = root_config
        .map(RootConfig::future_flags)
        .unwrap_or_default();
    let features = RepositoryLoader::new(&future_flags);
    let observation = features.observe_root(&repo_root)?;
    let package_graph = features
        .load(
            observation,
            LoadOptions::new().with_allow_no_package_manager(config.allow_no_package_manager()),
        )
        .await?;

    let package_manager = package_graph
        .javascript()
        .package_manager()
        .map(|pm| pm.name());

    turborepo_stdio::stdoutln!(
        "{}",
        serde_json::to_string_pretty(&ConfigOutput {
            api_url: config.api_url(),
            login_url: config.login_url(),
            team_slug: config.team_slug(),
            team_id: config.team_id(),
            signature: config.signature(),
            preflight: config.preflight(),
            timeout: config.timeout(),
            upload_timeout: config.upload_timeout(),
            enabled: config.enabled(),
            ui: config.ui(),
            package_manager,
            daemon: config.configured_daemon(),
            env_mode: config.env_mode(),
            scm_base: config.scm_base(),
            scm_head: config.scm_head(),
            cache_dir: config.cache_dir(),
            concurrency: config.configured_concurrency()
        })?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use tempfile::TempDir;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_turbo_json::RootConfig;

    use crate::{Args, Env, cli::resolve_configuration_from_args_and_root};

    #[test]
    fn config_command_resolution_reuses_root_config_and_honors_custom_path_precedence() {
        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("turbo.json")
            .create_with_contents(r#"{"futureFlags": {"experimentalCargoWorkspaces": false}}"#)
            .unwrap();
        let custom = root.join_component("custom.json");
        custom
            .create_with_contents(
                r#"{"futureFlags": {"experimentalCargoWorkspaces": true}, "daemon": false}"#,
            )
            .unwrap();

        let args = Args::parse_args(
            ["turbo", "--root-turbo-json", custom.as_str(), "config"]
                .into_iter()
                .map(OsString::from)
                .collect(),
        )
        .unwrap();
        let (config, root_config) =
            resolve_configuration_from_args_and_root(&root, &args, &Env::default()).unwrap();
        let flags = root_config
            .as_ref()
            .map(RootConfig::future_flags)
            .unwrap_or_default();
        assert_eq!(root_config.unwrap().path, custom);
        assert!(flags.experimental_cargo_workspaces);
        assert_eq!(config.configured_daemon(), Some(false));
    }

    #[test]
    fn config_command_resolution_reports_invalid_root_config() {
        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        root.join_component("turbo.json")
            .create_with_contents(r#"{"futureFlags": {"notARealFlag": true}}"#)
            .unwrap();

        let args = Args::parse_args(
            ["turbo", "config"]
                .into_iter()
                .map(OsString::from)
                .collect(),
        )
        .unwrap();
        assert!(resolve_configuration_from_args_and_root(&root, &args, &Env::default()).is_err());
    }
}
