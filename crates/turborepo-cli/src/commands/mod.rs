use std::time::Duration;

use turbopath::AbsoluteSystemPathBuf;
use turborepo_api_client::APIClient;
use turborepo_run::opts::Opts;
use turborepo_style::ColorConfig;
use turborepo_turbo_json::RootConfig;

use crate::{
    Args,
    cli::{self, resolve_configuration_from_args_and_root},
    config::{ConfigurationOptions, Error as ConfigError, resolve_turbo_config_path},
    env::Env,
};

pub(crate) mod affected_tests;
pub(crate) mod bin;
pub(crate) mod boundaries;
pub(crate) mod config;
pub(crate) mod daemon;
pub(crate) mod devtools;
pub(crate) mod docs;
pub(crate) mod exec;
pub(crate) mod generate;
pub(crate) mod get_mfe_port;
pub(crate) mod hook;
pub(crate) mod info;
pub(crate) mod link;
pub(crate) mod login;
pub(crate) mod logout;
pub(crate) mod ls;
pub(crate) mod managed;
pub(crate) mod prune;
pub(crate) mod query;
pub(crate) mod run;
pub(crate) mod setup;
pub(crate) mod telemetry;
pub(crate) mod trace;
pub(crate) mod unlink;

#[derive(Debug, Clone)]
pub struct CommandBase {
    pub repo_root: AbsoluteSystemPathBuf,
    pub color_config: ColorConfig,
    pub opts: Opts,
    pub env: Env,
    version: &'static str,
    /// The root configuration loaded while resolving settings. `None` when the
    /// command is constructed from options without reading configuration.
    root_config: Option<RootConfig>,
}

impl CommandBase {
    #[tracing::instrument(skip_all)]
    pub fn new(
        args: &Args,
        repo_root: AbsoluteSystemPathBuf,
        version: &'static str,
        color_config: ColorConfig,
        env: &Env,
    ) -> Result<Self, cli::Error> {
        let (config, root_config) =
            resolve_configuration_from_args_and_root(&repo_root, args, env)?;
        Self::from_config(
            args,
            repo_root,
            version,
            color_config,
            env,
            &config,
            root_config.as_ref(),
        )
    }

    /// Builds the command state from configuration the caller already resolved.
    pub fn from_config(
        args: &Args,
        repo_root: AbsoluteSystemPathBuf,
        version: &'static str,
        color_config: ColorConfig,
        env: &Env,
        config: &ConfigurationOptions,
        root_config: Option<&RootConfig>,
    ) -> Result<Self, cli::Error> {
        let invocation = args.run_invocation();
        let opts = Opts::new(&repo_root, &invocation, config.clone(), env.ambient())?;

        Ok(Self {
            repo_root,
            color_config,
            opts,
            env: env.clone(),
            version,
            root_config: root_config.cloned(),
        })
    }

    // Used by devtools, which resolves fresh options for every rebuild, and by
    // link's in-module API integration test to inject a mock client.
    pub fn from_opts(
        opts: Opts,
        repo_root: AbsoluteSystemPathBuf,
        version: &'static str,
        color_config: ColorConfig,
        env: Env,
    ) -> Self {
        Self {
            repo_root,
            color_config,
            version,
            opts,
            env,
            root_config: None,
        }
    }

    pub fn opts(&self) -> &Opts {
        &self.opts
    }

    pub fn root_config(&self) -> Option<&RootConfig> {
        self.root_config.as_ref()
    }

    pub fn with_root_config(mut self, root_config: Option<RootConfig>) -> Self {
        self.root_config = root_config;
        self
    }

    pub fn run_builder_input(&self) -> turborepo_run::RunBuilderInput {
        turborepo_run::RunBuilderInput {
            repo_root: self.repo_root.clone(),
            color_config: self.color_config,
            opts: self.opts.clone(),
            version: self.version,
            managed_environment: None,
            root_config: self.root_config.clone(),
        }
    }

    pub fn managed_builder_input(&self) -> Result<turborepo_run::RunBuilderInput, cli::Error> {
        let managed = managed::select(self)?;
        let mut input = self.run_builder_input();
        input.managed_environment = managed;
        Ok(input)
    }

    pub fn discovery_builder_input(&self) -> Result<turborepo_run::RunBuilderInput, cli::Error> {
        let managed = managed::select_for_discovery(self)?;
        let mut input = self.run_builder_input();
        input.managed_environment = managed;
        Ok(input)
    }

    fn local_config_path(&self) -> AbsoluteSystemPathBuf {
        self.repo_root.join_components(&[".turbo", "config.json"])
    }
    fn root_turbo_json_path(&self) -> Result<AbsoluteSystemPathBuf, ConfigError> {
        resolve_turbo_config_path(&self.repo_root)
    }

    pub fn api_client(&self) -> Result<APIClient, ConfigError> {
        let timeout = self.opts.api_client_opts.timeout;
        let upload_timeout = self.opts.api_client_opts.upload_timeout;

        APIClient::new(
            &self.opts.api_client_opts.api_url,
            if timeout > 0 {
                Some(Duration::from_secs(timeout))
            } else {
                None
            },
            if upload_timeout > 0 {
                Some(Duration::from_secs(upload_timeout))
            } else {
                None
            },
            self.version,
            self.opts.api_client_opts.preflight,
        )
        .map_err(ConfigError::ApiClient)
    }

    pub fn version(&self) -> &'static str {
        self.version
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use tempfile::TempDir;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_run::opts::RemoteCacheDisabledReason;
    use turborepo_style::ColorConfig;
    use turborepo_types::{ResolvedLogOrder, ResolvedLogPrefix};

    use super::CommandBase;
    use crate::{Args, Env};

    fn run_args() -> Args {
        Args::parse_args(
            ["turbo", "run", "build"]
                .into_iter()
                .map(OsString::from)
                .collect(),
        )
        .expect("parse run args")
    }

    fn snapshot_env(pairs: &[(&str, &str)]) -> Env {
        Env::from_vars(
            pairs
                .iter()
                .map(|(key, value)| (OsString::from(key), OsString::from(value))),
        )
    }

    #[test]
    fn command_base_resolves_turbo_token_and_ci_vendor_from_captured_env() {
        let tmp = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents("{}")
            .unwrap();

        let with_ambient = CommandBase::new(
            &run_args(),
            repo_root.clone(),
            "test",
            ColorConfig::new(false),
            &snapshot_env(&[("TURBO_TOKEN", "sentinel"), ("GITHUB_ACTIONS", "true")]),
        )
        .unwrap();
        assert_eq!(
            with_ambient.opts.remote_cache_disabled_reason,
            Some(RemoteCacheDisabledReason::TokenWithoutTeam)
        );
        assert!(with_ambient.opts.run_opts.is_github_actions);
        assert_eq!(
            with_ambient.opts.run_opts.output.log_order,
            ResolvedLogOrder::Grouped
        );
        assert!(matches!(
            with_ambient.opts.run_opts.log_prefix,
            ResolvedLogPrefix::None
        ));

        let clean = CommandBase::new(
            &run_args(),
            repo_root,
            "test",
            ColorConfig::new(false),
            &Env::default(),
        )
        .unwrap();
        assert_ne!(
            clean.opts.remote_cache_disabled_reason,
            Some(RemoteCacheDisabledReason::TokenWithoutTeam)
        );
        assert!(!clean.opts.run_opts.is_github_actions);
        assert_eq!(
            clean.opts.run_opts.output.log_order,
            ResolvedLogOrder::Stream
        );
    }
}
