use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    str::FromStr,
};

use tracing::warn;
use turbopath::AbsoluteSystemPathBuf;
use turborepo_cache::CacheConfig;
use turborepo_secret::{Credential, CredentialOrigin};
use turborepo_types::{EnvMode, LogOrder, UIMode};

use crate::{
    ConfigLayer, ConfigLayerSource, Error, ExperimentalObservabilityOptions,
    ExperimentalOtelOptions, LogFileConfig, ResolvedConfig,
};

/// Reads configuration variables from a lowercased environment snapshot.
///
/// Variable names are declared in their uppercase form and looked up in
/// lowercase. Each reader returns a typed value or a diagnostic naming the
/// variable and the value it could not parse.
pub(crate) struct EnvReader<'a> {
    vars: &'a HashMap<OsString, OsString>,
}

impl<'a> EnvReader<'a> {
    pub(crate) fn new(vars: &'a HashMap<OsString, OsString>) -> Self {
        Self { vars }
    }

    pub(crate) fn raw(&self, name: &'static str) -> Result<Option<&'a str>, Error> {
        let Some(value) = self.vars.get(OsStr::new(&name.to_ascii_lowercase())) else {
            return Ok(None);
        };
        value
            .to_str()
            .map(Some)
            .ok_or_else(|| Error::Encoding(name.to_owned()))
    }

    pub(crate) fn non_empty(&self, name: &'static str) -> Result<Option<&'a str>, Error> {
        Ok(self.raw(name)?.filter(|value| !value.is_empty()))
    }

    pub(crate) fn string(&self, name: &'static str) -> Result<Option<String>, Error> {
        Ok(self.raw(name)?.map(str::to_owned))
    }

    pub(crate) fn non_empty_string(&self, name: &'static str) -> Result<Option<String>, Error> {
        Ok(self.non_empty(name)?.map(str::to_owned))
    }

    pub(crate) fn bool(&self, name: &'static str) -> Result<Option<bool>, Error> {
        let Some(value) = self.non_empty(name)? else {
            return Ok(None);
        };
        truth_env_var(value)
            .map(Some)
            .ok_or_else(|| Error::InvalidEnvVar {
                name,
                value: value.to_owned(),
                expected: "true, false, 1, or 0",
            })
    }

    pub(crate) fn parse<T>(
        &self,
        name: &'static str,
        expected: &'static str,
    ) -> Result<Option<T>, Error>
    where
        T: FromStr,
    {
        let Some(value) = self.non_empty(name)? else {
            return Ok(None);
        };
        value.parse().map(Some).map_err(|_| Error::InvalidEnvVar {
            name,
            value: value.to_owned(),
            expected,
        })
    }
}

pub(crate) struct EnvVars<'a> {
    environment: &'a HashMap<OsString, OsString>,
}

impl<'a> EnvVars<'a> {
    pub(crate) fn new(environment: &'a HashMap<OsString, OsString>) -> Self {
        Self { environment }
    }
}

impl ConfigLayerSource for EnvVars<'_> {
    fn layer(&self, _existing_config: &ResolvedConfig) -> Result<ConfigLayer, Error> {
        let env = EnvReader::new(self.environment);

        let preflight = env.bool("TURBO_PREFLIGHT")?;
        let force = env.bool("TURBO_FORCE")?;
        let mut remote_only = env.bool("TURBO_REMOTE_ONLY")?;
        let mut remote_cache_read_only = env.bool("TURBO_REMOTE_CACHE_READ_ONLY")?;
        let run_summary = env.bool("TURBO_RUN_SUMMARY")?;
        let allow_no_turbo_json = env.bool("TURBO_ALLOW_NO_TURBO_JSON")?;
        let mut cache: Option<CacheConfig> = env
            .raw("TURBO_CACHE")?
            .map(|value| value.parse())
            .transpose()?;

        if remote_only.is_some_and(|t| t)
            && let Some(cache) = cache
            && cache == CacheConfig::remote_only()
        {
            remote_only = None;
        }
        if remote_cache_read_only.is_some_and(|t| t)
            && let Some(cache) = cache
            && cache == CacheConfig::remote_read_only()
        {
            remote_cache_read_only = None;
        }

        if force.is_some_and(|t| t) {
            cache = None;
        }

        if remote_only.is_some() {
            warn!(
                "TURBO_REMOTE_ONLY is deprecated and will be removed in a future major version. \
                 Use TURBO_CACHE=remote:rw"
            );
        }

        if remote_cache_read_only.is_some() {
            warn!(
                "TURBO_REMOTE_CACHE_READ_ONLY is deprecated and will be removed in a future major \
                 version. Use TURBO_CACHE=remote:r"
            );
        }

        let timeout = env.parse::<u64>("TURBO_REMOTE_CACHE_TIMEOUT", "a number of seconds")?;
        let upload_timeout =
            env.parse::<u64>("TURBO_REMOTE_CACHE_UPLOAD_TIMEOUT", "a number of seconds")?;
        let tui_scrollback_length =
            env.parse::<u64>("TURBO_TUI_SCROLLBACK_LENGTH", "a number of lines")?;

        let ui = env
            .bool("TURBO_UI")?
            .map(|ui| if ui { UIMode::Tui } else { UIMode::Stream });
        let allow_no_package_manager =
            env.bool("TURBO_DANGEROUSLY_DISABLE_PACKAGE_MANAGER_CHECK")?;
        let no_update_notifier = env.bool("TURBO_NO_UPDATE_NOTIFIER")?;
        let daemon = env.bool("TURBO_DAEMON")?;
        let env_mode = env.parse::<EnvMode>("TURBO_ENV_MODE", "loose or strict")?;
        let cache_dir = env.non_empty_string("TURBO_CACHE_DIR")?.map(Into::into);
        let cache_max_age = env.non_empty_string("TURBO_CACHE_MAX_AGE")?;
        let cache_max_size = env.non_empty_string("TURBO_CACHE_MAX_SIZE")?;
        let root_turbo_json_path = env
            .non_empty("TURBO_ROOT_TURBO_JSON")?
            .map(AbsoluteSystemPathBuf::from_cwd)
            .transpose()?;
        let log_order = env.parse::<LogOrder>("TURBO_LOG_ORDER", "auto, stream, or grouped")?;
        let concurrency = env.non_empty_string("TURBO_CONCURRENCY")?;
        let sso_login_callback_port =
            env.parse::<u16>("TURBO_SSO_LOGIN_CALLBACK_PORT", "a port number")?;
        let experimental_otel = ExperimentalOtelOptions::from_env(&env)?;

        let log_file = env.non_empty("TURBO_LOG_FILE")?.map(|value| match value {
            "1" | "true" => LogFileConfig::Enabled,
            path => LogFileConfig::Path(path.to_owned()),
        });

        let experimental_observability =
            experimental_otel.map(|otel| ExperimentalObservabilityOptions { otel: Some(otel) });

        let output = ConfigLayer {
            api_url: env.string("TURBO_API")?,
            login_url: env.string("TURBO_LOGIN")?,
            team_slug: env.string("TURBO_TEAM")?,
            team_id: env.string("TURBO_TEAMID")?,
            token: env.string("TURBO_TOKEN")?.map(|token| {
                Credential::from(token)
                    .with_origin(CredentialOrigin::EnvironmentVariable("TURBO_TOKEN"))
            }),
            scm_base: env.string("TURBO_SCM_BASE")?,
            scm_head: env.string("TURBO_SCM_HEAD")?,
            concurrency,
            cache,
            signature: None,
            preflight,
            enabled: None,
            ui,
            allow_no_package_manager,
            daemon,
            force,
            remote_only,
            remote_cache_read_only,
            run_summary,
            allow_no_turbo_json,
            no_update_notifier,
            agent_guidance: None,
            sso_login_callback_port,

            timeout,
            upload_timeout,
            tui_scrollback_length,

            env_mode,
            cache_dir,
            cache_max_age,
            cache_max_size,
            root_turbo_json_path,
            log_order,
            future_flags: None,
            experimental_observability,
            log_file,
            vercel_dpop_login_detected: None,
        };

        Ok(output)
    }
}

pub(crate) fn truth_env_var(s: &str) -> Option<bool> {
    match s {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod test {
    use camino::Utf8PathBuf;
    use turborepo_types::LogOrder;

    use super::*;

    fn env_with(pairs: &[(&str, &str)]) -> HashMap<OsString, OsString> {
        pairs
            .iter()
            .map(|(key, value)| (OsString::from(*key), OsString::from(*value)))
            .collect()
    }

    fn read_layer(pairs: &[(&str, &str)]) -> ConfigLayer {
        EnvVars::new(&env_with(pairs))
            .layer(&ResolvedConfig::default())
            .unwrap()
    }

    #[test]
    fn test_env_setting() {
        let mut env: HashMap<OsString, OsString> = HashMap::new();

        let turbo_api = "https://example.com/api";
        let turbo_login = "https://example.com/login";
        let turbo_team = "vercel";
        let turbo_teamid = "team_nLlpyC6REAqxydlFKbrMDlud";
        let turbo_token = "abcdef1234567890abcdef";
        let cache_dir = Utf8PathBuf::from("nebulo9");
        let turbo_remote_cache_timeout = 200;
        let root_turbo_json = if cfg!(windows) {
            "C:\\some\\dir\\yolo.json"
        } else {
            "/some/dir/yolo.json"
        };

        env.insert("turbo_api".into(), turbo_api.into());
        env.insert("turbo_login".into(), turbo_login.into());
        env.insert("turbo_team".into(), turbo_team.into());
        env.insert("turbo_teamid".into(), turbo_teamid.into());
        env.insert("turbo_token".into(), turbo_token.into());
        env.insert(
            "turbo_remote_cache_timeout".into(),
            turbo_remote_cache_timeout.to_string().into(),
        );
        env.insert("turbo_ui".into(), "true".into());
        env.insert(
            "turbo_dangerously_disable_package_manager_check".into(),
            "true".into(),
        );
        env.insert("turbo_daemon".into(), "true".into());
        env.insert("turbo_preflight".into(), "true".into());
        env.insert("turbo_env_mode".into(), "strict".into());
        env.insert("turbo_cache_dir".into(), cache_dir.clone().into());
        env.insert("turbo_root_turbo_json".into(), root_turbo_json.into());
        env.insert("turbo_force".into(), "1".into());
        env.insert("turbo_log_order".into(), "grouped".into());
        env.insert("turbo_remote_only".into(), "1".into());
        env.insert("turbo_remote_cache_read_only".into(), "1".into());
        env.insert("turbo_run_summary".into(), "true".into());
        env.insert("turbo_allow_no_turbo_json".into(), "true".into());
        env.insert("turbo_remote_cache_upload_timeout".into(), "200".into());
        env.insert("turbo_tui_scrollback_length".into(), "2048".into());
        env.insert("turbo_concurrency".into(), "50%".into());
        env.insert("turbo_cache_max_age".into(), "7d".into());
        env.insert("turbo_cache_max_size".into(), "10GB".into());
        env.insert("turbo_no_update_notifier".into(), "true".into());
        env.insert("turbo_sso_login_callback_port".into(), "9789".into());
        env.insert("turbo_scm_base".into(), "main".into());
        env.insert("turbo_scm_head".into(), "HEAD".into());
        env.insert("turbo_log_file".into(), "turbo.log".into());
        let config = EnvVars::new(&env)
            .layer(&ResolvedConfig::default())
            .unwrap();
        assert_eq!(config.preflight, Some(true));
        assert_eq!(config.force, Some(true));
        assert_eq!(config.log_order, Some(LogOrder::Grouped));
        assert_eq!(config.remote_only, Some(true));
        assert_eq!(config.remote_cache_read_only, Some(true));
        assert_eq!(config.run_summary, Some(true));
        assert_eq!(config.allow_no_turbo_json, Some(true));
        assert_eq!(config.upload_timeout, Some(200));
        assert_eq!(Some(turbo_api.to_owned()), config.api_url);
        assert_eq!(Some(turbo_login.to_owned()), config.login_url);
        assert_eq!(Some(turbo_team.to_owned()), config.team_slug);
        assert_eq!(Some(turbo_teamid.to_owned()), config.team_id);
        assert_eq!(turbo_token, config.token.as_ref().unwrap().expose());
        assert_eq!(Some(turbo_remote_cache_timeout), config.timeout);
        assert_eq!(Some(UIMode::Tui), config.ui);
        assert_eq!(Some(true), config.allow_no_package_manager);
        assert_eq!(Some(true), config.daemon);
        assert_eq!(Some(EnvMode::Strict), config.env_mode);
        assert_eq!(Some(cache_dir), config.cache_dir);
        assert_eq!(
            config.root_turbo_json_path,
            Some(AbsoluteSystemPathBuf::new(root_turbo_json).unwrap())
        );
        assert_eq!(Some("50%".to_owned()), config.concurrency);
        assert_eq!(Some("7d".to_owned()), config.cache_max_age);
        assert_eq!(Some("10GB".to_owned()), config.cache_max_size);
        assert_eq!(Some(true), config.no_update_notifier);
        assert_eq!(Some(9789), config.sso_login_callback_port);
        assert_eq!(Some("main".to_owned()), config.scm_base);
        assert_eq!(Some("HEAD".to_owned()), config.scm_head);
        assert_eq!(
            Some(LogFileConfig::Path("turbo.log".to_owned())),
            config.log_file
        );
    }

    #[test]
    fn cache_and_log_file_env_interactions() {
        let forced = read_layer(&[("turbo_cache", "local:rw"), ("turbo_force", "1")]);
        assert_eq!(forced.force, Some(true));
        assert_eq!(forced.cache, None);

        let remote_only = read_layer(&[("turbo_cache", "remote:rw"), ("turbo_remote_only", "1")]);
        assert_eq!(remote_only.cache, Some(CacheConfig::remote_only()));
        assert_eq!(remote_only.remote_only, None);

        let remote_ro = read_layer(&[
            ("turbo_cache", "remote:r"),
            ("turbo_remote_cache_read_only", "true"),
        ]);
        assert_eq!(remote_ro.cache, Some(CacheConfig::remote_read_only()));
        assert_eq!(remote_ro.remote_cache_read_only, None);

        for flag in ["1", "true"] {
            assert_eq!(
                read_layer(&[("turbo_log_file", flag)]).log_file,
                Some(LogFileConfig::Enabled)
            );
        }
    }

    #[test]
    fn test_log_order_stream_env_setting() {
        let config = read_layer(&[("turbo_log_order", "StReAm")]);

        assert_eq!(config.log_order, Some(LogOrder::Stream));
    }

    #[test]
    fn test_log_order_invalid_env_setting_is_rejected() {
        let error = EnvVars::new(&env_with(&[("turbo_log_order", "sideways")]))
            .layer(&ResolvedConfig::default())
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Invalid value for TURBO_LOG_ORDER: `sideways`. Expected auto, stream, or grouped."
        );
    }

    #[test]
    fn test_env_mode_invalid_env_setting_is_rejected() {
        let error = EnvVars::new(&env_with(&[("turbo_env_mode", "sideways")]))
            .layer(&ResolvedConfig::default())
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Invalid value for TURBO_ENV_MODE: `sideways`. Expected loose or strict."
        );
    }

    #[test]
    fn bool_env_settings_accept_documented_values_and_reject_others() {
        let config = read_layer(&[
            ("turbo_force", "true"),
            ("turbo_preflight", "0"),
            ("turbo_ui", "1"),
            ("turbo_daemon", "false"),
        ]);
        assert_eq!(config.force, Some(true));
        assert_eq!(config.preflight, Some(false));
        assert_eq!(config.ui, Some(UIMode::Tui));
        assert_eq!(config.daemon, Some(false));

        for (key, name) in [
            ("turbo_force", "TURBO_FORCE"),
            ("turbo_preflight", "TURBO_PREFLIGHT"),
            ("turbo_ui", "TURBO_UI"),
            ("turbo_daemon", "TURBO_DAEMON"),
        ] {
            let error = EnvVars::new(&env_with(&[(key, "maybe")]))
                .layer(&ResolvedConfig::default())
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("Invalid value for {name}: `maybe`. Expected true, false, 1, or 0.")
            );
        }
    }

    #[test]
    fn numeric_env_settings_parse_and_report_invalid_values() {
        let config = read_layer(&[
            ("turbo_remote_cache_timeout", "45"),
            ("turbo_remote_cache_upload_timeout", "90"),
            ("turbo_tui_scrollback_length", "1024"),
            ("turbo_sso_login_callback_port", "9789"),
        ]);
        assert_eq!(config.timeout, Some(45));
        assert_eq!(config.upload_timeout, Some(90));
        assert_eq!(config.tui_scrollback_length, Some(1024));
        assert_eq!(config.sso_login_callback_port, Some(9789));

        for (key, name, expected) in [
            (
                "turbo_remote_cache_timeout",
                "TURBO_REMOTE_CACHE_TIMEOUT",
                "a number of seconds",
            ),
            (
                "turbo_remote_cache_upload_timeout",
                "TURBO_REMOTE_CACHE_UPLOAD_TIMEOUT",
                "a number of seconds",
            ),
            (
                "turbo_tui_scrollback_length",
                "TURBO_TUI_SCROLLBACK_LENGTH",
                "a number of lines",
            ),
            (
                "turbo_sso_login_callback_port",
                "TURBO_SSO_LOGIN_CALLBACK_PORT",
                "a port number",
            ),
        ] {
            let error = EnvVars::new(&env_with(&[(key, "soon")]))
                .layer(&ResolvedConfig::default())
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("Invalid value for {name}: `soon`. Expected {expected}.")
            );
        }
    }

    #[test]
    fn signature_env_var_is_not_read() {
        let config = read_layer(&[("turbo_signature", "maybe")]);
        assert_eq!(config.signature, None);
    }

    #[test]
    fn test_empty_env_setting() {
        let layer = read_layer(&[
            ("turbo_api", ""),
            ("turbo_login", ""),
            ("turbo_team", ""),
            ("turbo_teamid", ""),
            ("turbo_token", ""),
            ("turbo_ui", ""),
            ("turbo_daemon", ""),
            ("turbo_env_mode", ""),
            ("turbo_preflight", ""),
            ("turbo_scm_head", ""),
            ("turbo_scm_base", ""),
            ("turbo_root_turbo_json", ""),
            ("turbo_force", ""),
            ("turbo_log_order", ""),
            ("turbo_remote_only", ""),
            ("turbo_remote_cache_read_only", ""),
            ("turbo_run_summary", ""),
            ("turbo_allow_no_turbo_json", ""),
            ("turbo_remote_cache_timeout", ""),
            ("turbo_remote_cache_upload_timeout", ""),
            ("turbo_tui_scrollback_length", ""),
            ("turbo_sso_login_callback_port", ""),
            ("turbo_concurrency", ""),
            ("turbo_cache_dir", ""),
            ("turbo_cache_max_age", ""),
            ("turbo_cache_max_size", ""),
            ("turbo_no_update_notifier", ""),
            ("turbo_log_file", ""),
        ]);
        assert_eq!(layer.timeout, None);
        assert_eq!(layer.upload_timeout, None);
        assert_eq!(layer.tui_scrollback_length, None);
        assert_eq!(layer.sso_login_callback_port, None);
        assert_eq!(layer.concurrency, None);
        assert_eq!(layer.cache_dir, None);
        assert_eq!(layer.cache_max_age, None);
        assert_eq!(layer.cache_max_size, None);
        assert_eq!(layer.force, None);
        assert_eq!(layer.preflight, None);
        assert_eq!(layer.ui, None);
        assert_eq!(layer.daemon, None);
        assert_eq!(layer.env_mode, None);
        assert_eq!(layer.root_turbo_json_path, None);
        assert_eq!(layer.log_order, None);
        assert_eq!(layer.remote_only, None);
        assert_eq!(layer.remote_cache_read_only, None);
        assert_eq!(layer.run_summary, None);
        assert_eq!(layer.allow_no_turbo_json, None);
        assert_eq!(layer.no_update_notifier, None);
        assert_eq!(layer.log_file, None);

        let config: ResolvedConfig = layer.into();
        assert_eq!(config.api_url(), crate::DEFAULT_API_URL);
        assert_eq!(config.login_url(), crate::DEFAULT_LOGIN_URL);
        assert_eq!(config.team_slug(), None);
        assert_eq!(config.team_id(), None);
        assert_eq!(config.token(), None);
        assert_eq!(config.scm_base(), None);
        assert_eq!(config.scm_head(), None);
        assert_eq!(
            config.tui_scrollback_length(),
            crate::DEFAULT_TUI_SCROLLBACK_LENGTH
        );
    }
}
