use std::{ops::Deref, time::Duration};

use turbopath::AbsoluteSystemPathBuf;
use turborepo_api_client::APIClient;
use turborepo_run::opts::{Opts, api_client_opts_from_config, repo_opts_from_config};
use turborepo_style::ColorConfig;
use turborepo_turbo_json::{FutureFlags, RootConfig};
use turborepo_types::{APIClientOpts, RepoOpts, UIMode};

use crate::{
    cli::{self, Args, resolve_configuration_from_args_and_root},
    config::{Error as ConfigError, ResolvedConfig, resolve_turbo_config_path},
    env::Env,
};

pub(crate) mod affected_query;
pub(crate) mod affected_tests;
pub(crate) mod bin;
pub(crate) mod boundaries;
pub(crate) mod completion;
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
pub(crate) mod scan;
pub(crate) mod setup;
pub(crate) mod telemetry;
pub(crate) mod trace;
pub(crate) mod unlink;
pub(crate) mod watch;

/// The repository root shared by commands that do not resolve configuration.
#[derive(Debug, Clone)]
pub(crate) struct RepoCtx {
    pub repo_root: AbsoluteSystemPathBuf,
}

/// The repository and resolved configuration read by `turbo config`.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedConfigCtx {
    pub repo_root: AbsoluteSystemPathBuf,
    pub config: ResolvedConfig,
}

/// The repository and resolved configuration shared by commands that do not
/// resolve the options of `turbo run`.
#[derive(Debug, Clone)]
pub(crate) struct ConfigCtx {
    pub repo_root: AbsoluteSystemPathBuf,
    pub color_config: ColorConfig,
    pub env: Env,
    version: &'static str,
    /// The API client options derived from the resolved configuration.
    api_client_opts: APIClientOpts,
    /// The repository options derived from the resolved configuration.
    repo_opts: RepoOpts,
    future_flags: FutureFlags,
    ui_mode: UIMode,
    /// The root configuration loaded while resolving settings. `None` when the
    /// command is constructed from options without reading configuration.
    root_config: Option<RootConfig>,
    /// The root `turbo.json` path when configuration explicitly selected it.
    configured_root_turbo_json_path: Option<AbsoluteSystemPathBuf>,
}

impl ConfigCtx {
    #[tracing::instrument(skip_all)]
    pub(crate) fn new(
        args: &Args,
        repo_root: AbsoluteSystemPathBuf,
        version: &'static str,
        color_config: ColorConfig,
        env: &Env,
    ) -> Result<Self, cli::Error> {
        let (config, root_config) =
            resolve_configuration_from_args_and_root(&repo_root, args, env)?;
        Ok(Self::from_config(
            repo_root,
            version,
            color_config,
            env,
            &config,
            root_config.as_ref(),
        ))
    }

    /// Builds the context from configuration the caller already resolved.
    pub(crate) fn from_config(
        repo_root: AbsoluteSystemPathBuf,
        version: &'static str,
        color_config: ColorConfig,
        env: &Env,
        config: &ResolvedConfig,
        root_config: Option<&RootConfig>,
    ) -> Self {
        Self {
            api_client_opts: api_client_opts_from_config(config),
            repo_opts: repo_opts_from_config(&repo_root, config),
            future_flags: config.future_flags(),
            ui_mode: config.ui(),
            repo_root,
            color_config,
            env: env.clone(),
            version,
            root_config: root_config.cloned(),
            configured_root_turbo_json_path: config.configured_root_turbo_json_path().cloned(),
        }
    }

    pub(crate) fn api_client_opts(&self) -> &APIClientOpts {
        &self.api_client_opts
    }

    pub(crate) fn repo_opts(&self) -> &RepoOpts {
        &self.repo_opts
    }

    pub(crate) fn future_flags(&self) -> FutureFlags {
        self.future_flags
    }

    pub(crate) fn ui_mode(&self) -> UIMode {
        self.ui_mode
    }

    pub(crate) fn root_config(&self) -> Option<&RootConfig> {
        self.root_config.as_ref()
    }

    pub(crate) fn configured_root_turbo_json_path(&self) -> Option<&AbsoluteSystemPathBuf> {
        self.configured_root_turbo_json_path.as_ref()
    }

    pub(crate) fn with_root_config(mut self, root_config: Option<RootConfig>) -> Self {
        self.root_config = root_config;
        self
    }

    fn local_config_path(&self) -> AbsoluteSystemPathBuf {
        self.repo_root.join_components(&[".turbo", "config.json"])
    }

    fn root_turbo_json_path(&self) -> Result<AbsoluteSystemPathBuf, ConfigError> {
        resolve_turbo_config_path(&self.repo_root)
    }

    pub(crate) fn api_client(&self) -> Result<APIClient, ConfigError> {
        let timeout = self.api_client_opts.timeout;
        let upload_timeout = self.api_client_opts.upload_timeout;

        APIClient::new(
            &self.api_client_opts.api_url,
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
            self.api_client_opts.preflight,
        )
        .map_err(ConfigError::ApiClient)
    }

    pub(crate) fn version(&self) -> &'static str {
        self.version
    }
}

/// The resolved options of one run, with the configuration they came from.
#[derive(Debug, Clone)]
pub(crate) struct RunCtx {
    ctx: ConfigCtx,
    pub opts: Opts,
}

impl RunCtx {
    #[cfg(any(test, feature = "test-support"))]
    #[tracing::instrument(skip_all)]
    pub(crate) fn new(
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

    /// Builds the run context from configuration the caller already resolved.
    pub(crate) fn from_config(
        args: &Args,
        repo_root: AbsoluteSystemPathBuf,
        version: &'static str,
        color_config: ColorConfig,
        env: &Env,
        config: &ResolvedConfig,
        root_config: Option<&RootConfig>,
    ) -> Result<Self, cli::Error> {
        let invocation = args.run_invocation();
        let opts = Opts::new(&repo_root, &invocation, config.clone(), env.ambient())?;
        Ok(Self {
            ctx: ConfigCtx::from_config(repo_root, version, color_config, env, config, root_config),
            opts,
        })
    }

    pub(crate) fn opts(&self) -> &Opts {
        &self.opts
    }

    /// The UI mode this run resolves to. `--json` forces streaming over the
    /// mode the configuration selects.
    pub(crate) fn ui_mode(&self) -> UIMode {
        self.opts.run_opts.output.presenter
    }

    pub(crate) fn with_root_config(mut self, root_config: Option<RootConfig>) -> Self {
        self.ctx = self.ctx.with_root_config(root_config);
        self
    }

    pub(crate) fn run_builder_input(&self) -> turborepo_run::RunBuilderInput {
        turborepo_run::RunBuilderInput {
            repo_root: self.repo_root.clone(),
            color_config: self.color_config,
            opts: self.opts.clone(),
            version: self.version(),
            managed_environment: None,
            root_config: self.root_config().cloned(),
            credential_provider: Some(std::sync::Arc::new(turborepo_auth::AuthCredentialProvider)),
        }
    }

    pub(crate) fn managed_builder_input(
        &self,
    ) -> Result<turborepo_run::RunBuilderInput, cli::Error> {
        let managed = managed::select(self)?;
        let mut input = self.run_builder_input();
        input.managed_environment = managed;
        Ok(input)
    }

    pub(crate) fn discovery_builder_input(
        &self,
    ) -> Result<turborepo_run::RunBuilderInput, cli::Error> {
        let managed = managed::select_for_discovery(self)?;
        let mut input = self.run_builder_input();
        input.managed_environment = managed;
        Ok(input)
    }
}

impl Deref for RunCtx {
    type Target = ConfigCtx;

    fn deref(&self) -> &Self::Target {
        &self.ctx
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

    use super::{ConfigCtx, RunCtx};
    use crate::{Env, cli::Args};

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
    fn run_ctx_resolves_turbo_token_and_ci_vendor_from_captured_env() {
        let tmp = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents("{}")
            .unwrap();

        let with_ambient = RunCtx::new(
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

        let clean = RunCtx::new(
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
        assert!(clean.run_builder_input().credential_provider.is_some());
    }

    #[test]
    fn config_ctx_exposes_only_an_explicit_root_turbo_json_path() {
        let tmp = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let default_config = repo_root.join_component("turbo.json");
        default_config.create_with_contents("{}").unwrap();
        let custom_config = repo_root.join_component("custom.json");
        custom_config.create_with_contents("{}").unwrap();
        let env = Env::default();

        let default_args = Args::parse_args(
            ["turbo", "devtools"]
                .into_iter()
                .map(OsString::from)
                .collect(),
        )
        .expect("parse devtools args");
        let default_ctx = ConfigCtx::new(
            &default_args,
            repo_root.clone(),
            "test",
            ColorConfig::new(false),
            &env,
        )
        .unwrap();
        assert_eq!(default_ctx.configured_root_turbo_json_path(), None);

        let custom_args = Args::parse_args(vec![
            OsString::from("turbo"),
            OsString::from(format!("--root-turbo-json={}", custom_config.as_str())),
            OsString::from("devtools"),
        ])
        .expect("parse devtools args with root turbo json");
        let custom_ctx = ConfigCtx::new(
            &custom_args,
            repo_root,
            "test",
            ColorConfig::new(false),
            &env,
        )
        .unwrap();
        assert_eq!(
            custom_ctx.configured_root_turbo_json_path(),
            Some(&custom_config)
        );
    }

    #[test]
    fn config_ctx_does_not_validate_run_options() {
        let tmp = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents("{}")
            .unwrap();
        let env = snapshot_env(&[("TURBO_CONCURRENCY", "invalid")]);
        let args = Args::parse_args(
            ["turbo", "logout"]
                .into_iter()
                .map(OsString::from)
                .collect(),
        )
        .expect("parse logout args");

        let config = ConfigCtx::new(
            &args,
            repo_root.clone(),
            "test",
            ColorConfig::new(false),
            &env,
        )
        .expect("commands without run options do not validate them");
        assert_eq!(
            config.repo_opts().root_turbo_json_path,
            repo_root.join_component("turbo.json")
        );

        assert!(
            RunCtx::new(
                &run_args(),
                repo_root,
                "test",
                ColorConfig::new(false),
                &env
            )
            .is_err(),
            "run options still validate their concurrency"
        );
    }
}
