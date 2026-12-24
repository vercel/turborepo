use std::str::FromStr;

use camino::Utf8PathBuf;
use turbopath::{AbsoluteSystemPath, MAX_CONFIG_FILE_BYTES, RelativeUnixPath};
use turborepo_turbo_json::{
    RawExperimentalObservability, RawObservabilityOtel, RawRemoteCacheOptions, RawTurboJson,
    RootConfig,
};

use crate::{
    ConfigurationOptions, Error, ExperimentalObservabilityOptions, ExperimentalOtelMetricsOptions,
    ExperimentalOtelOptions, ExperimentalOtelProtocol, ExperimentalOtelRunAttributesOptions,
    ExperimentalOtelTaskAttributesOptions,
};

pub struct TurboJsonReader<'a> {
    repo_root: &'a AbsoluteSystemPath,
}

impl From<&RawRemoteCacheOptions> for ConfigurationOptions {
    fn from(remote_cache_opts: &RawRemoteCacheOptions) -> Self {
        Self {
            api_url: remote_cache_opts
                .api_url
                .as_ref()
                .map(|s| s.as_inner().clone()),
            login_url: remote_cache_opts
                .login_url
                .as_ref()
                .map(|s| s.as_inner().clone()),
            team_slug: remote_cache_opts
                .team_slug
                .as_ref()
                .map(|s| s.as_inner().clone()),
            team_id: remote_cache_opts
                .team_id
                .as_ref()
                .map(|s| s.as_inner().clone()),
            signature: remote_cache_opts.signature.as_ref().map(|s| *s.as_inner()),
            preflight: remote_cache_opts.preflight.as_ref().map(|s| *s.as_inner()),
            timeout: remote_cache_opts.timeout.as_ref().map(|s| *s.as_inner()),
            upload_timeout: remote_cache_opts
                .upload_timeout
                .as_ref()
                .map(|s| *s.as_inner()),
            enabled: remote_cache_opts.enabled.as_ref().map(|s| *s.as_inner()),
            ..Self::default()
        }
    }
}

impl<'a> TurboJsonReader<'a> {
    pub fn new(repo_root: &'a AbsoluteSystemPath) -> Self {
        Self { repo_root }
    }

    /// Derives settings from a borrowed root configuration, cloning only the
    /// small fields settings read rather than the whole value (for example the
    /// task pipeline). The root is already flattened by [`RootConfig::load`],
    /// so the `global` key has been resolved into the top-level fields.
    fn turbo_json_to_config_options(
        turbo_json: &RawTurboJson,
    ) -> Result<ConfigurationOptions, Error> {
        let mut opts = if let Some(remote_cache_options) = &turbo_json.remote_cache {
            remote_cache_options.into()
        } else {
            ConfigurationOptions::default()
        };

        let cache_dir = if let Some(cache_dir) = &turbo_json.cache_dir {
            let cache_dir_str: &str = cache_dir;
            let cache_dir_unix = RelativeUnixPath::new(cache_dir_str).map_err(|_| {
                let (span, text) = cache_dir.span_and_text("turbo.json");
                Error::TurboJsonError(turborepo_turbo_json::Error::AbsoluteCacheDir { span, text })
            })?;
            // Convert the relative unix path to an anchored system path
            // For unix/macos this is a no-op
            let cache_dir_system = cache_dir_unix.to_anchored_system_path_buf();
            Some(Utf8PathBuf::from(cache_dir_system.to_string()))
        } else {
            None
        };

        // Don't allow token to be set for shared config.
        opts.token = None;
        opts.ui = turbo_json.ui.as_ref().map(|ui| *ui.as_inner());
        opts.allow_no_package_manager = turbo_json
            .allow_no_package_manager
            .as_ref()
            .map(|allow| *allow.as_inner());
        opts.daemon = turbo_json.daemon.as_ref().map(|daemon| *daemon.as_inner());
        opts.env_mode = turbo_json.env_mode.as_ref().map(|mode| *mode.as_inner());
        opts.no_update_notifier = turbo_json
            .no_update_notifier
            .as_ref()
            .map(|flag| *flag.as_inner());
        opts.cache_dir = cache_dir;
        opts.cache_max_age = turbo_json
            .cache_max_age
            .clone()
            .map(|age| age.into_inner().to_string());
        opts.cache_max_size = turbo_json
            .cache_max_size
            .clone()
            .map(|size| size.into_inner().to_string());
        opts.concurrency = turbo_json
            .concurrency
            .as_ref()
            .map(|c| c.as_inner().clone());
        opts.agent_guidance = turbo_json
            .agent_guidance
            .as_ref()
            .map(|enabled| *enabled.as_inner());

        opts.future_flags = turbo_json.future_flags.as_ref().map(|f| *f.as_inner());

        if let Some(raw_observability) = turbo_json.experimental_observability.clone() {
            let otel_enabled = opts
                .future_flags
                .map(|f| f.experimental_observability)
                .unwrap_or(false);

            let converted = convert_raw_observability(raw_observability)?;

            let effective = ExperimentalObservabilityOptions {
                otel: if otel_enabled { converted.otel } else { None },
            };

            if effective.otel.is_some() {
                opts.experimental_observability = Some(effective);
            }
        }

        Ok(opts)
    }

    /// Loads the root configuration using the already-merged higher-priority
    /// settings to resolve the config path, returning `None` when no root
    /// configuration file exists at that path.
    ///
    /// The config path is resolved from `existing_config` rather than the
    /// repository root alone, so a `--root-turbo-json` flag or
    /// `TURBO_ROOT_TURBO_JSON` environment variable is honored before the file
    /// is read.
    pub fn load_root_config(
        &self,
        existing_config: &ConfigurationOptions,
    ) -> Result<Option<RootConfig>, Error> {
        let turbo_json_path = existing_config.root_turbo_json_path(self.repo_root)?;
        let Some(contents) =
            turbo_json_path.read_existing_to_string_bounded(MAX_CONFIG_FILE_BYTES)?
        else {
            return Ok(None);
        };
        Ok(Some(RootConfig::load(
            self.repo_root,
            &turbo_json_path,
            &contents,
        )?))
    }

    /// Derives configuration options from a previously loaded root config,
    /// falling back to defaults when no root config is present.
    pub fn configuration_options_from_root(
        root: Option<&RootConfig>,
    ) -> Result<ConfigurationOptions, Error> {
        match root {
            Some(root) => Self::turbo_json_to_config_options(&root.raw),
            None => Self::turbo_json_to_config_options(&RawTurboJson::default()),
        }
    }
}

fn convert_raw_observability(
    raw: RawExperimentalObservability,
) -> Result<ExperimentalObservabilityOptions, Error> {
    Ok(ExperimentalObservabilityOptions {
        otel: raw.otel.map(convert_raw_observability_otel).transpose()?,
    })
}

fn convert_raw_observability_otel(
    raw: RawObservabilityOtel,
) -> Result<ExperimentalOtelOptions, Error> {
    let protocol = if let Some(protocol) = raw.protocol {
        let proto_str = protocol.as_inner().as_str();
        Some(ExperimentalOtelProtocol::from_str(proto_str).map_err(|e| {
            Error::InvalidExperimentalOtelConfig {
                message: e.to_string(),
            }
        })?)
    } else {
        None
    };

    let metrics = raw.metrics.map(|metrics| ExperimentalOtelMetricsOptions {
        run_summary: metrics.run_summary.map(|flag| *flag.as_inner()),
        task_details: metrics.task_details.map(|flag| *flag.as_inner()),
        run_attributes: metrics
            .run_attributes
            .map(|attrs| ExperimentalOtelRunAttributesOptions {
                id: attrs.id.map(|flag| *flag.as_inner()),
                scm_revision: attrs.scm_revision.map(|flag| *flag.as_inner()),
            }),
        task_attributes: metrics.task_attributes.map(|attrs| {
            ExperimentalOtelTaskAttributesOptions {
                id: attrs.id.map(|flag| *flag.as_inner()),
                hashes: attrs.hashes.map(|flag| *flag.as_inner()),
            }
        }),
    });

    Ok(ExperimentalOtelOptions {
        enabled: raw.enabled.map(|flag| *flag.as_inner()),
        protocol,
        endpoint: raw.endpoint.map(|endpoint| endpoint.into_inner().into()),
        headers: raw.headers,
        timeout_ms: raw.timeout_ms.map(|timeout| *timeout.as_inner()),
        interval_ms: raw.interval_ms.map(|interval| *interval.as_inner()),
        resource: raw.resource,
        metrics,
        use_remote_cache_token: raw.use_remote_cache_token.map(|flag| *flag.as_inner()),
    })
}

#[cfg(test)]
mod test {
    use serde_json::json;
    use tempfile::tempdir;
    use test_case::test_case;
    use turborepo_turbo_json::RawRootTurboJson;

    use super::*;
    use crate::CONFIG_FILE;

    #[test]
    fn test_reads_from_default() {
        let tmpdir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmpdir.path().to_str().unwrap()).unwrap();

        let existing_config = ConfigurationOptions {
            ..Default::default()
        };
        repo_root
            .join_component(CONFIG_FILE)
            .create_with_contents(
                serde_json::to_string_pretty(&serde_json::json!({
                    "daemon": false
                }))
                .unwrap(),
            )
            .unwrap();

        let reader = TurboJsonReader::new(repo_root);
        let root = reader.load_root_config(&existing_config).unwrap();
        let config = TurboJsonReader::configuration_options_from_root(root.as_ref()).unwrap();
        // The raw field is populated from turbo.json
        assert_eq!(config.daemon, Some(false));
        // But the getter always returns None since daemon is deprecated for turbo run
        assert_eq!(config.daemon(), None);
    }

    #[test]
    fn test_respects_root_turbo_json_config() {
        let tmpdir = tempdir().unwrap();
        let tmpdir_path = AbsoluteSystemPath::new(tmpdir.path().to_str().unwrap()).unwrap();
        let root_turbo_json_path = tmpdir_path.join_component("yolo.json");
        let repo_root = AbsoluteSystemPath::new(if cfg!(windows) {
            "C:\\my\\repo"
        } else {
            "/my/repo"
        })
        .unwrap();
        let existing_config = ConfigurationOptions {
            root_turbo_json_path: Some(root_turbo_json_path.to_owned()),
            ..Default::default()
        };
        root_turbo_json_path
            .create_with_contents(
                serde_json::to_string_pretty(&json!({
                    "daemon": false
                }))
                .unwrap(),
            )
            .unwrap();

        let reader = TurboJsonReader::new(repo_root);
        let root = reader.load_root_config(&existing_config).unwrap();
        let config = TurboJsonReader::configuration_options_from_root(root.as_ref()).unwrap();
        // The raw field is populated from the custom turbo.json path
        assert_eq!(config.daemon, Some(false));
        // But the getter always returns None since daemon is deprecated for turbo run
        assert_eq!(config.daemon(), None);
    }

    #[test]
    fn test_load_root_config_returns_none_when_absent() {
        let tmpdir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmpdir.path().to_str().unwrap()).unwrap();

        let reader = TurboJsonReader::new(repo_root);
        let root = reader
            .load_root_config(&ConfigurationOptions::default())
            .unwrap();
        assert!(root.is_none());

        // A missing root falls back to defaults rather than erroring.
        let config = TurboJsonReader::configuration_options_from_root(root.as_ref()).unwrap();
        assert_eq!(config.daemon, None);
    }

    #[test]
    fn test_load_root_config_retains_source_path() {
        let tmpdir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmpdir.path().to_str().unwrap()).unwrap();
        let path = repo_root.join_component(CONFIG_FILE);
        path.create_with_contents(r#"{"daemon": false}"#).unwrap();

        let reader = TurboJsonReader::new(repo_root);
        let root = reader
            .load_root_config(&ConfigurationOptions::default())
            .unwrap()
            .expect("expected a root config");
        assert_eq!(root.path, path);

        // Deriving options from the loaded value reuses the parse.
        let config = TurboJsonReader::configuration_options_from_root(Some(&root)).unwrap();
        assert_eq!(config.daemon, Some(false));
    }

    #[test]
    fn test_load_root_config_reports_invalid_diagnostics() {
        let tmpdir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmpdir.path().to_str().unwrap()).unwrap();
        repo_root
            .join_component(CONFIG_FILE)
            .create_with_contents("{ not valid json")
            .unwrap();

        let reader = TurboJsonReader::new(repo_root);
        let err = reader
            .load_root_config(&ConfigurationOptions::default())
            .unwrap_err();
        assert!(
            err.to_string().contains("Failed to parse turbo.json"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_load_root_config_preserves_io_error_on_invalid_utf8() {
        let tmpdir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmpdir.path().to_str().unwrap()).unwrap();
        let path = repo_root.join_component(CONFIG_FILE);
        // Invalid UTF-8 makes the read fail; the error must remain
        // config::Error::Io rather than being rewritten into a parse error.
        std::fs::write(path.as_std_path(), [0xFF, 0xFE, 0x80]).unwrap();

        let reader = TurboJsonReader::new(repo_root);
        let err = reader
            .load_root_config(&ConfigurationOptions::default())
            .unwrap_err();
        assert!(matches!(err, Error::Io(_)), "unexpected error: {err:?}");
    }

    #[test]
    fn test_load_root_config_rejects_oversized_file() {
        let tmpdir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmpdir.path().to_str().unwrap()).unwrap();
        let path = repo_root.join_component(CONFIG_FILE);
        let padding = " ".repeat(MAX_CONFIG_FILE_BYTES as usize + 1);
        std::fs::write(path.as_std_path(), format!("{{{padding}}}")).unwrap();

        let reader = TurboJsonReader::new(repo_root);
        let err = reader
            .load_root_config(&ConfigurationOptions::default())
            .unwrap_err();
        assert!(matches!(err, Error::Io(_)), "unexpected error: {err:?}");
    }

    #[test]
    fn test_load_root_config_reuses_loaded_value_without_reparse() {
        let tmpdir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmpdir.path().to_str().unwrap()).unwrap();
        repo_root
            .join_component(CONFIG_FILE)
            .create_with_contents(r#"{"concurrency": "4"}"#)
            .unwrap();

        let reader = TurboJsonReader::new(repo_root);
        let root = reader
            .load_root_config(&ConfigurationOptions::default())
            .unwrap();
        // Deriving twice from the same loaded root yields identical options and
        // never touches the file again.
        let first = TurboJsonReader::configuration_options_from_root(root.as_ref()).unwrap();
        let second = TurboJsonReader::configuration_options_from_root(root.as_ref()).unwrap();
        assert_eq!(first.concurrency, second.concurrency);
        assert_eq!(first.concurrency.as_deref(), Some("4"));
    }

    #[test]
    fn test_remote_cache_options() {
        let timeout = 100;
        let upload_timeout = 200;
        let api_url = "localhost:3000";
        let login_url = "localhost:3001";
        let team_slug = "acme-packers";
        let team_id = "id-123";
        let turbo_json = RawRootTurboJson::parse(
            &serde_json::to_string_pretty(&json!({
                "remoteCache": {
                    "enabled": true,
                    "timeout": timeout,
                    "uploadTimeout": upload_timeout,
                    "apiUrl": api_url,
                    "loginUrl": login_url,
                    "teamSlug": team_slug,
                    "teamId": team_id,
                    "signature": true,
                    "preflight": true
                }
            }))
            .unwrap(),
            "junk",
        )
        .unwrap()
        .try_into()
        .unwrap();
        let config = TurboJsonReader::turbo_json_to_config_options(&turbo_json).unwrap();
        assert!(config.enabled());
        assert_eq!(config.timeout(), timeout);
        assert_eq!(config.upload_timeout(), upload_timeout);
        assert_eq!(config.api_url(), api_url);
        assert_eq!(config.login_url(), login_url);
        assert_eq!(config.team_slug(), Some(team_slug));
        assert_eq!(config.team_id(), Some(team_id));
        assert!(config.signature());
        assert!(config.preflight());
    }

    #[test_case(None, false)]
    #[test_case(Some(false), false)]
    #[test_case(Some(true), true)]
    fn test_dangerously_disable_package_manager_check(value: Option<bool>, expected: bool) {
        let turbo_json = RawRootTurboJson::parse(
            &serde_json::to_string_pretty(
                &(if let Some(value) = value {
                    json!({
                        "dangerouslyDisablePackageManagerCheck": value
                    })
                } else {
                    json!({})
                }),
            )
            .unwrap(),
            "turbo.json",
        )
        .unwrap()
        .try_into()
        .unwrap();
        let config = TurboJsonReader::turbo_json_to_config_options(&turbo_json).unwrap();
        assert_eq!(config.allow_no_package_manager(), expected);
    }

    #[test]
    fn test_no_update_notifier() {
        let turbo_json = RawRootTurboJson::parse(
            &serde_json::to_string_pretty(&json!({
                "noUpdateNotifier": true
            }))
            .unwrap(),
            "turbo.json",
        )
        .unwrap()
        .try_into()
        .unwrap();
        let config = TurboJsonReader::turbo_json_to_config_options(&turbo_json).unwrap();

        assert!(config.no_update_notifier());
    }

    #[test]
    fn test_agent_guidance_defaults_to_disabled() {
        let turbo_json = RawRootTurboJson::parse("{}", "turbo.json")
            .unwrap()
            .try_into()
            .unwrap();
        let config = TurboJsonReader::turbo_json_to_config_options(&turbo_json).unwrap();

        assert!(!config.agent_guidance());
    }

    #[test_case("turbo.json", r#"{"agentGuidance": false}"#)]
    #[test_case(
        "turbo.jsonc",
        r#"{ // comment
          "agentGuidance": false
        }"#
    )]
    fn test_agent_guidance_opt_out_is_read_from_root_config(file_name: &str, contents: &str) {
        let tmpdir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmpdir.path().to_str().unwrap()).unwrap();
        repo_root
            .join_component(file_name)
            .create_with_contents(contents)
            .unwrap();

        let reader = TurboJsonReader::new(repo_root);
        let root = reader
            .load_root_config(&ConfigurationOptions::default())
            .unwrap();
        let config = TurboJsonReader::configuration_options_from_root(root.as_ref()).unwrap();
        assert!(!config.agent_guidance());
    }

    #[test]
    fn test_experimental_observability_otel_with_future_flag_disabled() {
        let turbo_json = RawRootTurboJson::parse(
            &serde_json::to_string_pretty(&json!({
                "futureFlags": {
                    "experimentalObservability": false
                },
                "experimentalObservability": {
                    "otel": {
                        "enabled": true,
                        "endpoint": "https://example.com/otel"
                    }
                }
            }))
            .unwrap(),
            "turbo.json",
        )
        .unwrap()
        .try_into()
        .unwrap();
        let config = TurboJsonReader::turbo_json_to_config_options(&turbo_json).unwrap();
        // Should be None because future flag is disabled
        assert_eq!(config.experimental_observability(), None);
    }

    #[test]
    fn test_experimental_observability_otel_with_future_flag_enabled() {
        let endpoint = "https://example.com/otel";
        let turbo_json = RawRootTurboJson::parse(
            &serde_json::to_string_pretty(&json!({
                "futureFlags": {
                    "experimentalObservability": true
                },
                "experimentalObservability": {
                    "otel": {
                        "enabled": true,
                        "endpoint": endpoint,
                        "protocol": "grpc",
                        "timeoutMs": 5000,
                        "metrics": {
                            "taskAttributes": {
                                "id": true,
                                "hashes": false
                            }
                        }
                    }
                }
            }))
            .unwrap(),
            "turbo.json",
        )
        .unwrap()
        .try_into()
        .unwrap();
        let config = TurboJsonReader::turbo_json_to_config_options(&turbo_json).unwrap();
        let observability_config = config.experimental_observability();
        assert!(observability_config.is_some());
        let otel_config = observability_config.unwrap().otel.as_ref().unwrap();
        assert_eq!(otel_config.enabled, Some(true));
        assert_eq!(otel_config.endpoint.as_ref(), Some(&endpoint.to_string()));
        assert_eq!(otel_config.protocol, Some(ExperimentalOtelProtocol::Grpc));
        assert_eq!(otel_config.timeout_ms, Some(5000));
        let task_attributes = otel_config
            .metrics
            .as_ref()
            .and_then(|metrics| metrics.task_attributes.as_ref())
            .expect("expected taskAttributes config");
        assert_eq!(task_attributes.id, Some(true));
        assert_eq!(task_attributes.hashes, Some(false));
    }

    #[test]
    fn test_experimental_observability_without_future_flag() {
        let turbo_json = RawRootTurboJson::parse(
            &serde_json::to_string_pretty(&json!({
                "experimentalObservability": {
                    "otel": {
                        "enabled": true,
                        "endpoint": "https://example.com/otel"
                    }
                }
            }))
            .unwrap(),
            "turbo.json",
        )
        .unwrap()
        .try_into()
        .unwrap();
        let config = TurboJsonReader::turbo_json_to_config_options(&turbo_json).unwrap();
        // Should be None because future flag is not set (defaults to false)
        assert_eq!(config.experimental_observability(), None);
    }

    #[test]
    fn test_experimental_observability_otel_with_headers_and_resource() {
        let turbo_json = RawRootTurboJson::parse(
            &serde_json::to_string_pretty(&json!({
                "futureFlags": {
                    "experimentalObservability": true
                },
                "experimentalObservability": {
                    "otel": {
                        "enabled": true,
                        "endpoint": "https://example.com/otel",
                        "headers": {
                            "Authorization": "Bearer token123",
                            "X-Custom-Header": "custom-value"
                        },
                        "resource": {
                            "service.name": "turborepo",
                            "service.version": "1.0.0"
                        }
                    }
                }
            }))
            .unwrap(),
            "turbo.json",
        )
        .unwrap()
        .try_into()
        .unwrap();
        let config = TurboJsonReader::turbo_json_to_config_options(&turbo_json).unwrap();
        let observability_config = config.experimental_observability();
        assert!(observability_config.is_some());
        let otel_config = observability_config.unwrap().otel.as_ref().unwrap();
        assert_eq!(otel_config.enabled, Some(true));

        // Verify headers are parsed correctly
        let headers = otel_config.headers.as_ref().unwrap();
        assert_eq!(
            headers.get("Authorization"),
            Some(&"Bearer token123".to_string())
        );
        assert_eq!(
            headers.get("X-Custom-Header"),
            Some(&"custom-value".to_string())
        );

        // Verify resource is parsed correctly
        let resource = otel_config.resource.as_ref().unwrap();
        assert_eq!(resource.get("service.name"), Some(&"turborepo".to_string()));
        assert_eq!(resource.get("service.version"), Some(&"1.0.0".to_string()));
    }

    #[test]
    fn test_otel_prune_roundtrip_omits_none_fields() {
        let input = json!({
            "futureFlags": {
                "experimentalObservability": true
            },
            "experimentalObservability": {
                "otel": {
                    "enabled": true,
                    "protocol": "http/protobuf",
                    "endpoint": "https://example.com/v1/metrics",
                    "timeoutMs": 10000,
                    "intervalMs": 15000,
                    "resource": {
                        "service.name": "turborepo"
                    },
                    "metrics": {
                        "runSummary": true,
                        "taskDetails": true,
                        "taskAttributes": {
                            "id": true,
                            "hashes": true
                        }
                    },
                    "useRemoteCacheToken": true
                }
            }
        });

        let turbo_json: turborepo_turbo_json::RawTurboJson =
            RawRootTurboJson::parse(&serde_json::to_string_pretty(&input).unwrap(), "turbo.json")
                .unwrap()
                .try_into()
                .unwrap();

        let serialized = serde_json::to_string_pretty(&turbo_json).unwrap();

        assert!(
            !serialized.contains("null"),
            "serialized output should not contain null for omitted fields, got:\n{serialized}"
        );

        // Re-parse must succeed (this is the turbo prune round-trip scenario)
        let reparsed: turborepo_turbo_json::RawTurboJson =
            RawRootTurboJson::parse(&serialized, "turbo.json")
                .unwrap()
                .try_into()
                .unwrap();

        let config = TurboJsonReader::turbo_json_to_config_options(&reparsed).unwrap();
        let otel = config
            .experimental_observability()
            .and_then(|obs| obs.otel.as_ref())
            .expect("otel config should survive round-trip");
        assert_eq!(otel.enabled, Some(true));
        assert_eq!(otel.headers, None);
        assert_eq!(
            otel.endpoint.as_deref(),
            Some("https://example.com/v1/metrics")
        );
    }

    #[test]
    fn test_cache_max_age_from_turbo_json() {
        let turbo_json = RawRootTurboJson::parse(
            &serde_json::to_string_pretty(&json!({
                "cacheMaxAge": "7d"
            }))
            .unwrap(),
            "turbo.json",
        )
        .unwrap()
        .try_into()
        .unwrap();
        let config = TurboJsonReader::turbo_json_to_config_options(&turbo_json).unwrap();
        assert_eq!(config.cache_max_age(), Some("7d"));
    }

    #[test]
    fn test_cache_max_age_from_global_config() {
        let mut turbo_json: RawTurboJson = RawRootTurboJson::parse(
            &serde_json::to_string_pretty(&json!({
                "futureFlags": {
                    "globalConfiguration": true
                },
                "global": {
                    "cacheMaxAge": "24h"
                }
            }))
            .unwrap(),
            "turbo.json",
        )
        .unwrap()
        .try_into()
        .unwrap();
        // `RootConfig::load` flattens the `global` key; mirror that here.
        turbo_json.resolve_global_config();
        let config = TurboJsonReader::turbo_json_to_config_options(&turbo_json).unwrap();
        assert_eq!(config.cache_max_age(), Some("24h"));
    }

    #[test]
    fn test_cache_max_age_not_set() {
        let turbo_json = RawRootTurboJson::parse(
            &serde_json::to_string_pretty(&json!({})).unwrap(),
            "turbo.json",
        )
        .unwrap()
        .try_into()
        .unwrap();
        let config = TurboJsonReader::turbo_json_to_config_options(&turbo_json).unwrap();
        assert_eq!(config.cache_max_age(), None);
    }

    #[test]
    fn test_cache_max_size_from_turbo_json() {
        let turbo_json = RawRootTurboJson::parse(
            &serde_json::to_string_pretty(&json!({
                "cacheMaxSize": "10GB"
            }))
            .unwrap(),
            "turbo.json",
        )
        .unwrap()
        .try_into()
        .unwrap();
        let config = TurboJsonReader::turbo_json_to_config_options(&turbo_json).unwrap();
        assert_eq!(config.cache_max_size(), Some("10GB"));
    }

    #[test]
    fn test_cache_max_size_from_global_config() {
        let mut turbo_json: RawTurboJson = RawRootTurboJson::parse(
            &serde_json::to_string_pretty(&json!({
                "futureFlags": {
                    "globalConfiguration": true
                },
                "global": {
                    "cacheMaxSize": "5GB"
                }
            }))
            .unwrap(),
            "turbo.json",
        )
        .unwrap()
        .try_into()
        .unwrap();
        // `RootConfig::load` flattens the `global` key; mirror that here.
        turbo_json.resolve_global_config();
        let config = TurboJsonReader::turbo_json_to_config_options(&turbo_json).unwrap();
        assert_eq!(config.cache_max_size(), Some("5GB"));
    }
}
