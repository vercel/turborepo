use serde::Deserialize;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, MAX_CONFIG_FILE_BYTES};
use turborepo_auth::AuthPaths;
use turborepo_secret::{Credential, CredentialOrigin};
use turborepo_types::{EnvMode, LogOrder, UIMode};

use crate::{
    ConfigLayer, ConfigLayerSource, Error, ExperimentalObservabilityOptions, LogFileConfig,
    ResolvedConfig,
};

/// The on-disk schema of `config.json`, read from both `~/.turbo/config.json`
/// and `.turbo/config.json`.
///
/// This is its own type so the keys a configuration file accepts are declared
/// separately from [`ConfigLayer`], which also carries settings that only
/// flags, environment variables, or `turbo.json` can set.
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConfigJson {
    #[serde(alias = "apiurl")]
    #[serde(alias = "ApiUrl")]
    #[serde(alias = "APIURL")]
    api_url: Option<String>,
    #[serde(alias = "loginurl")]
    #[serde(alias = "LoginUrl")]
    #[serde(alias = "LOGINURL")]
    login_url: Option<String>,
    #[serde(alias = "teamslug")]
    #[serde(alias = "TeamSlug")]
    #[serde(alias = "TEAMSLUG")]
    team_slug: Option<String>,
    #[serde(alias = "teamid")]
    #[serde(alias = "TeamId")]
    #[serde(alias = "TEAMID")]
    team_id: Option<String>,
    token: Option<Credential>,
    signature: Option<bool>,
    preflight: Option<bool>,
    timeout: Option<u64>,
    upload_timeout: Option<u64>,
    enabled: Option<bool>,
    #[serde(rename = "ui")]
    ui: Option<UIMode>,
    #[serde(rename = "dangerouslyDisablePackageManagerCheck")]
    allow_no_package_manager: Option<bool>,
    daemon: Option<bool>,
    #[serde(rename = "envMode")]
    env_mode: Option<EnvMode>,
    scm_base: Option<String>,
    scm_head: Option<String>,
    #[serde(rename = "cacheDir")]
    cache_dir: Option<camino::Utf8PathBuf>,
    #[serde(rename = "cacheMaxAge")]
    cache_max_age: Option<String>,
    #[serde(rename = "cacheMaxSize")]
    cache_max_size: Option<String>,
    force: Option<bool>,
    log_order: Option<LogOrder>,
    remote_only: Option<bool>,
    remote_cache_read_only: Option<bool>,
    run_summary: Option<bool>,
    allow_no_turbo_json: Option<bool>,
    tui_scrollback_length: Option<u64>,
    concurrency: Option<String>,
    no_update_notifier: Option<bool>,
    sso_login_callback_port: Option<u16>,
    #[serde(rename = "experimentalObservability")]
    experimental_observability: Option<ExperimentalObservabilityOptions>,
    #[serde(rename = "logFile")]
    log_file: Option<LogFileConfig>,
}

impl From<ConfigJson> for ConfigLayer {
    fn from(json: ConfigJson) -> Self {
        Self {
            api_url: json.api_url,
            login_url: json.login_url,
            team_slug: json.team_slug,
            team_id: json.team_id,
            token: json.token,
            signature: json.signature,
            preflight: json.preflight,
            timeout: json.timeout,
            upload_timeout: json.upload_timeout,
            enabled: json.enabled,
            ui: json.ui,
            allow_no_package_manager: json.allow_no_package_manager,
            daemon: json.daemon,
            env_mode: json.env_mode,
            scm_base: json.scm_base,
            scm_head: json.scm_head,
            cache_dir: json.cache_dir,
            cache_max_age: json.cache_max_age,
            cache_max_size: json.cache_max_size,
            root_turbo_json_path: None,
            force: json.force,
            log_order: json.log_order,
            cache: None,
            remote_only: json.remote_only,
            remote_cache_read_only: json.remote_cache_read_only,
            run_summary: json.run_summary,
            allow_no_turbo_json: json.allow_no_turbo_json,
            tui_scrollback_length: json.tui_scrollback_length,
            concurrency: json.concurrency,
            no_update_notifier: json.no_update_notifier,
            agent_guidance: None,
            sso_login_callback_port: json.sso_login_callback_port,
            future_flags: None,
            experimental_observability: json.experimental_observability,
            log_file: json.log_file,
            vercel_dpop_login_detected: None,
        }
    }
}

/// Explicit paths for the global configuration and authentication sources.
/// Repository-local config and the selected root turbo.json are resolved from
/// the resolver's repository root and configuration options.
#[derive(Debug, Clone)]
pub struct ConfigurationFileInputs {
    pub global_config_path: AbsoluteSystemPathBuf,
    pub global_auth_path: AbsoluteSystemPathBuf,
    pub legacy_auth_path: Option<AbsoluteSystemPathBuf>,
}

impl ConfigurationFileInputs {
    /// Resolves the default global configuration and authentication paths from
    /// the current process environment. Production adapters can pass the
    /// resulting paths to the pure configuration resolver.
    pub fn from_process_environment() -> Result<Self, Error> {
        let paths = AuthPaths::from_environment()?;
        let (Some(global_config_path), Some(global_auth_path)) =
            (paths.turbo_config_path(), paths.turbo_auth_path())
        else {
            return Err(Error::NoGlobalConfigPath);
        };

        Ok(Self {
            global_config_path: global_config_path.to_owned(),
            global_auth_path: global_auth_path.to_owned(),
            legacy_auth_path: paths.legacy_auth_path().map(ToOwned::to_owned),
        })
    }
}

pub(crate) struct ConfigFile {
    path: AbsoluteSystemPathBuf,
    credential_origin: CredentialOrigin,
}

impl ConfigFile {
    pub(crate) fn from_path(path: AbsoluteSystemPathBuf) -> Self {
        Self {
            path,
            credential_origin: CredentialOrigin::TurboConfigFile,
        }
    }

    pub(crate) fn global_config(
        override_path: Option<AbsoluteSystemPathBuf>,
    ) -> Result<Self, Error> {
        let path = match override_path {
            Some(path) => path,
            None => AuthPaths::turbo_from_environment()?
                .turbo_config_path()
                .ok_or(Error::NoGlobalConfigPath)?
                .to_owned(),
        };
        Ok(Self::from_path(path))
    }

    pub(crate) fn local_config(repo_root: &AbsoluteSystemPath) -> Self {
        let path = repo_root.join_components(&[".turbo", "config.json"]);
        Self {
            path,
            credential_origin: CredentialOrigin::LocalConfigFile,
        }
    }
}

impl ConfigLayerSource for ConfigFile {
    fn layer(&self, _existing_config: &ResolvedConfig) -> Result<ConfigLayer, Error> {
        let contents = self
            .path
            .read_existing_to_string_bounded(MAX_CONFIG_FILE_BYTES)
            .map_err(|error| Error::FailedToReadConfig {
                config_path: self.path.clone(),
                error,
            })?
            .filter(|s| !s.is_empty());

        let json: ConfigJson = contents
            .as_deref()
            .map_or_else(|| Ok(ConfigJson::default()), serde_json::from_str)?;
        let mut config = ConfigLayer::from(json);
        config.token = config
            .token
            .map(|token| token.with_origin(self.credential_origin));
        Ok(config)
    }
}

pub(crate) struct AuthFile {
    path: Option<AbsoluteSystemPathBuf>,
    fallback: Option<Credential>,
    legacy_path: Option<AbsoluteSystemPathBuf>,
}

impl AuthFile {
    pub(crate) fn from_paths(
        path: AbsoluteSystemPathBuf,
        fallback: Option<Credential>,
        legacy_path: Option<AbsoluteSystemPathBuf>,
    ) -> Self {
        Self {
            path: Some(path),
            fallback,
            legacy_path,
        }
    }

    pub(crate) fn global_auth(
        override_path: Option<AbsoluteSystemPathBuf>,
        fallback: Option<Credential>,
    ) -> Result<Self, Error> {
        match override_path {
            Some(_) => Ok(Self {
                path: None,
                fallback,
                legacy_path: None,
            }),
            None => {
                let paths = AuthPaths::from_environment()?;
                Ok(Self {
                    path: Some(
                        paths
                            .turbo_auth_path()
                            .ok_or(Error::NoGlobalConfigPath)?
                            .to_owned(),
                    ),
                    fallback,
                    legacy_path: paths.legacy_auth_path().map(ToOwned::to_owned),
                })
            }
        }
    }
}

impl ConfigLayerSource for AuthFile {
    fn layer(&self, existing_config: &ResolvedConfig) -> Result<ConfigLayer, Error> {
        let load_token =
            |path: &AbsoluteSystemPath| -> Result<Option<turborepo_auth::Token>, Error> {
                let contents =
                    path.read_existing_to_string()
                        .map_err(|error| Error::FailedToReadConfig {
                            config_path: path.to_owned(),
                            error,
                        })?;

                if contents.as_deref().is_none_or(str::is_empty) {
                    return Ok(None);
                }

                match turborepo_auth::Token::from_file(path) {
                    Ok(token) if !token.into_inner().expose().is_empty() => Ok(Some(token)),
                    Ok(_)
                    | Err(turborepo_auth::Error::TokenNotFound)
                    | Err(turborepo_auth::Error::InvalidTokenFileFormat { .. }) => Ok(None),
                    Err(e) => Err(e.into()),
                }
            };

        let (mut token, suppress_legacy_fallback) = match self.path.as_deref() {
            Some(path) => match turborepo_auth::read_auth_file_state(path) {
                Ok(turborepo_auth::AuthFileState::Tokens(tokens)) => (tokens.token, false),
                Ok(turborepo_auth::AuthFileState::LoggedOut) => (None, true),
                Ok(turborepo_auth::AuthFileState::AbsentOrInvalid) => (None, false),
                Err(turborepo_auth::Error::Io(io)) => {
                    return Err(Error::FailedToReadConfig {
                        config_path: path.to_owned(),
                        error: io.into_io_error(),
                    });
                }
                Err(e) => return Err(e.into()),
            },
            None => (None, false),
        };

        if token.is_none() {
            token = self.fallback.clone();
        }

        if token.is_none()
            && !suppress_legacy_fallback
            && let Some(path) = self.legacy_path.as_ref()
        {
            token = load_token(path)?.map(|token| {
                Credential::saved_vercel(token.into_inner().expose().into())
                    .with_origin(CredentialOrigin::LegacyVercelAuthFile)
            });
        }

        if let Some(token) = token {
            return Ok(ConfigLayer {
                token: Some(token),
                ..Default::default()
            });
        }

        let vercel_dpop_login_detected = existing_config.credential().is_none()
            && turborepo_api_client::is_vercel_url(existing_config.api_url())
            && self
                .legacy_path
                .as_deref()
                .and_then(AbsoluteSystemPath::parent)
                .is_some_and(turborepo_auth::has_vercel_dpop_login_in_dir);

        Ok(ConfigLayer {
            vercel_dpop_login_detected: vercel_dpop_login_detected.then_some(true),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod test {
    use tempfile::TempDir;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_types::LogOrder;

    use super::*;

    fn read_config(contents: &str) -> Result<ConfigLayer, Error> {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.json");
        std::fs::write(&path, contents).unwrap();
        let path = AbsoluteSystemPathBuf::try_from(path).unwrap();
        ConfigFile::from_path(path).layer(&ResolvedConfig::default())
    }

    #[test]
    fn config_json_accepts_valid_values_and_aliases() {
        let layer = read_config(
            r#"{
                "APIURL": "https://api.example",
                "teamSlug": "acme",
                "timeout": 42,
                "cacheMaxAge": "7d",
                "logOrder": "grouped",
                "force": true
            }"#,
        )
        .unwrap();

        assert_eq!(layer.api_url.as_deref(), Some("https://api.example"));
        assert_eq!(layer.team_slug.as_deref(), Some("acme"));
        assert_eq!(layer.timeout, Some(42));
        assert_eq!(layer.cache_max_age.as_deref(), Some("7d"));
        assert_eq!(layer.log_order, Some(LogOrder::Grouped));
        assert_eq!(layer.force, Some(true));
    }

    #[test]
    fn config_json_reports_an_invalid_value() {
        let error = read_config(r#"{"timeout": "soon"}"#).unwrap_err();

        assert!(matches!(error, Error::SerdeJson(_)), "{error:?}");
        assert!(
            error
                .to_string()
                .contains("invalid type: string \"soon\", expected u64"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn config_json_leaves_other_sources_to_the_layer() {
        let layer = read_config(
            r#"{
                "futureFlags": { "experimentalSetup": true },
                "agentGuidance": true,
                "cache": "local:rw",
                "rootTurboJsonPath": "custom.json"
            }"#,
        )
        .unwrap();

        assert_eq!(layer.future_flags, None);
        assert_eq!(layer.agent_guidance, None);
        assert_eq!(layer.cache, None);
        assert_eq!(layer.root_turbo_json_path, None);
    }
}
