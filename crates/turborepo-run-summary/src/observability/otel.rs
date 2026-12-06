use std::{
    net::{Ipv4Addr, Ipv6Addr},
    sync::Arc,
    time::Duration,
};

use turborepo_config::{ExperimentalOtelMetricsOptions, ExperimentalOtelOptions};
use turborepo_otel::{RunMetricsPayload, TaskCacheStatus, TaskMetricsPayload};
use url::{Host, Url};

use super::{Handle, RunObserver};
use crate::{
    RunSummary,
    task::{CacheStatus, TaskSummary},
};

/// OpenTelemetry-based observer implementation.
struct OtelObserver {
    handle: turborepo_otel::Handle,
}

impl RunObserver for OtelObserver {
    fn record(&self, summary: &RunSummary<'_>) {
        if let Some(payload) = build_payload(summary) {
            self.handle.record_run(&payload);
        }
    }

    fn shutdown(&self) {
        // `shutdown` consumes the handle. Clone the cheap, Arc-backed handle first.
        self.handle.clone().shutdown();
    }
}

/// Initialize an OpenTelemetry observability handle from configuration options.
/// Returns `None` if observability is disabled or misconfigured.
pub(crate) fn try_init_otel(
    options: &ExperimentalOtelOptions,
    token: Option<&turborepo_types::Credential>,
) -> Option<Handle> {
    let generic_token = token
        .filter(|token| !token.is_saved_vercel())
        .map(|token| token.expose());
    let config = config_from_options(options, generic_token)?;
    let protected = token.filter(|token| token.is_saved_vercel());
    let protected = protected
        .filter(|_| {
            !config
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("authorization"))
        })
        .cloned();

    match turborepo_otel::Handle::try_new_with_credential(config, protected) {
        Ok(handle) => Some(Handle {
            inner: Arc::new(OtelObserver { handle }),
        }),
        Err(e) => {
            tracing::warn!("Failed to initialize OTel exporter: {}", e);
            None
        }
    }
}

fn config_from_options(
    options: &ExperimentalOtelOptions,
    token: Option<&str>,
) -> Option<turborepo_otel::Config> {
    if options.enabled.is_some_and(|enabled| !enabled) {
        return None;
    }

    let endpoint = options.endpoint.as_ref()?.trim();
    if endpoint.is_empty() {
        return None;
    }
    if !is_valid_https_endpoint(endpoint) {
        tracing::warn!(
            "Ignoring experimentalObservability.otel endpoint because it must be a valid HTTPS \
             URL without userinfo, private IPs, or metadata endpoints."
        );
        return None;
    }
    let endpoint = endpoint.to_string();

    // ExperimentalOtelProtocol is a re-export of turborepo_otel::Protocol,
    // so no conversion is needed.
    let protocol = options.protocol.unwrap_or_default();

    let headers = options.headers.clone().unwrap_or_default();
    let resource_attributes = options.resource.clone().unwrap_or_default();
    let metrics = metrics_config(options.metrics.as_ref());
    let timeout = Duration::from_millis(options.timeout_ms.unwrap_or(10_000));
    let interval = Duration::from_millis(options.interval_ms.unwrap_or(15_000));

    let mut config = turborepo_otel::Config {
        endpoint,
        protocol,
        headers,
        timeout,
        interval,
        resource_attributes,
        metrics,
    };

    apply_auth_token(&mut config, token);

    Some(config)
}

fn apply_auth_token(config: &mut turborepo_otel::Config, token: Option<&str>) {
    if config
        .headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("Authorization"))
    {
        return;
    }
    if let Some(token) = token {
        config
            .headers
            .insert("Authorization".to_string(), format!("Bearer {}", token));
    }
}

fn is_valid_https_endpoint(endpoint: &str) -> bool {
    let Ok(url) = Url::parse(endpoint) else {
        return false;
    };

    if url.scheme() != "https" || has_userinfo(&url) {
        return false;
    }

    let Some(host) = url.host() else {
        return false;
    };

    !is_blocked_otel_host(host)
}

fn has_userinfo(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

fn is_blocked_otel_host(host: Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => is_metadata_domain(domain),
        Host::Ipv4(addr) => is_blocked_ipv4(addr),
        Host::Ipv6(addr) => is_blocked_ipv6(addr),
    }
}

fn is_metadata_domain(domain: &str) -> bool {
    domain.eq_ignore_ascii_case("metadata.google.internal")
        || domain.eq_ignore_ascii_case("metadata.google.internal.")
        || domain.eq_ignore_ascii_case("metadata.azure.net")
        || domain.to_ascii_lowercase().ends_with(".metadata.azure.net")
}

fn is_blocked_ipv4(addr: Ipv4Addr) -> bool {
    let octets = addr.octets();

    addr.is_private()
        || addr.is_loopback()
        || addr.is_link_local()
        || addr.is_unspecified()
        || addr.is_broadcast()
        || addr.is_documentation()
        || addr.is_multicast()
        || octets[0] == 0
        || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        || addr == Ipv4Addr::new(100, 100, 100, 200)
}

fn is_blocked_ipv6(addr: Ipv6Addr) -> bool {
    // IPv4-mapped IPv6 addresses (::ffff:x.x.x.x) must be checked against IPv4
    // rules to prevent SSRF bypass via e.g. [::ffff:169.254.169.254] or
    // [::ffff:127.0.0.1].
    if let Some(mapped) = addr.to_ipv4_mapped() {
        return is_blocked_ipv4(mapped);
    }

    let segments = addr.segments();
    let first = segments[0];

    addr.is_loopback()
        || addr.is_unspecified()
        || (first & 0xfe00) == 0xfc00
        || (first & 0xffc0) == 0xfe80
        || (first & 0xff00) == 0xff00
        || (first == 0x2001 && segments[1] == 0x0db8)
}

fn metrics_config(
    options: Option<&ExperimentalOtelMetricsOptions>,
) -> turborepo_otel::MetricsConfig {
    let run_summary = options.and_then(|opts| opts.run_summary).unwrap_or(true);
    let task_details = options.and_then(|opts| opts.task_details).unwrap_or(false);
    let run_attributes = options
        .and_then(|opts| opts.run_attributes.as_ref())
        .map(|attrs| turborepo_otel::RunAttributesConfig {
            id: attrs.id.unwrap_or(false),
            scm_revision: attrs.scm_revision.unwrap_or(false),
        })
        .unwrap_or_default();
    let task_attributes = options
        .and_then(|opts| opts.task_attributes.as_ref())
        .map(|attrs| turborepo_otel::TaskAttributesConfig {
            id: attrs.id.unwrap_or(false),
            hashes: attrs.hashes.unwrap_or(false),
        })
        .unwrap_or_default();
    turborepo_otel::MetricsConfig {
        run_summary,
        task_details,
        run_attributes,
        task_attributes,
    }
}

fn build_payload(summary: &RunSummary<'_>) -> Option<RunMetricsPayload> {
    let execution = summary.execution_summary()?;
    let duration_ms = (execution.end_time - execution.start_time) as f64;
    let attempted_tasks = execution.attempted() as u64;
    let failed_tasks = execution.failed() as u64;
    let cached_tasks = execution.cached() as u64;

    let tasks = summary
        .tasks()
        .iter()
        .map(build_task_payload)
        .collect::<Vec<_>>();

    let scm = summary.scm_state();

    Some(RunMetricsPayload {
        run_id: summary.id().to_string(),
        turbo_version: summary.turbo_version().to_string(),
        duration_ms,
        attempted_tasks,
        failed_tasks,
        cached_tasks,
        exit_code: execution.exit_code,
        scm_branch: scm.branch().map(|s| s.to_string()),
        scm_revision: scm.sha().map(|s| s.to_string()),
        tasks,
    })
}

fn build_task_payload(task: &TaskSummary) -> TaskMetricsPayload {
    let duration_ms = task
        .shared
        .execution
        .as_ref()
        .map(|exec| (exec.end_time - exec.start_time) as f64);
    let exit_code = task
        .shared
        .execution
        .as_ref()
        .and_then(|exec| exec.exit_code);
    let cache_status = match task.shared.cache.status() {
        CacheStatus::Hit => TaskCacheStatus::Hit,
        CacheStatus::Miss => TaskCacheStatus::Miss,
    };
    let cache_source = task
        .shared
        .cache
        .cache_source_label()
        .map(|label| label.to_string());

    TaskMetricsPayload {
        task_id: task.task_id.to_string(),
        task: task.task.clone(),
        package: task.package.clone(),
        hash: task
            .shared
            .hash
            .as_ref()
            .map_or_else(String::new, ToString::to_string),
        external_inputs_hash: task.shared.hash_of_external_dependencies.clone(),
        // TODO: Keep passthrough CLI args out of OTEL payloads until we define
        // a sensitive-data redaction policy for `cli_arguments`.
        command: task.shared.command.clone(),
        duration_ms,
        cache_status,
        cache_source,
        exit_code,
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use turborepo_config::ExperimentalOtelProtocol;
    use turborepo_task_id::TaskId;
    use turborepo_types::EnvMode;

    use super::*;
    use crate::task::{
        SharedTaskSummary, TaskCacheSummary, TaskEnvConfiguration, TaskEnvVarSummary,
        TaskExecutionSummary, TaskSummaryTaskDefinition,
    };

    fn make_config(headers: BTreeMap<String, String>) -> turborepo_otel::Config {
        turborepo_otel::Config {
            endpoint: "https://example.com/otel".to_string(),
            protocol: turborepo_otel::Protocol::Grpc,
            headers,
            timeout: Duration::from_millis(10_000),
            interval: Duration::from_millis(15_000),
            resource_attributes: BTreeMap::new(),
            metrics: turborepo_otel::MetricsConfig {
                run_summary: true,
                task_details: false,
                run_attributes: turborepo_otel::RunAttributesConfig::default(),
                task_attributes: turborepo_otel::TaskAttributesConfig::default(),
            },
        }
    }

    #[test]
    fn config_from_options_returns_none_for_invalid_configs() {
        let cases: &[(&str, ExperimentalOtelOptions)] = &[
            (
                "explicitly disabled",
                ExperimentalOtelOptions {
                    enabled: Some(false),
                    endpoint: Some("https://example.com".to_string()),
                    ..Default::default()
                },
            ),
            ("no endpoint", ExperimentalOtelOptions::default()),
            (
                "empty endpoint",
                ExperimentalOtelOptions {
                    endpoint: Some("".to_string()),
                    ..Default::default()
                },
            ),
            (
                "whitespace endpoint",
                ExperimentalOtelOptions {
                    endpoint: Some("   ".to_string()),
                    ..Default::default()
                },
            ),
            (
                "insecure http endpoint",
                ExperimentalOtelOptions {
                    endpoint: Some("http://collector.example.com:4317".to_string()),
                    ..Default::default()
                },
            ),
            (
                "malformed https endpoint",
                ExperimentalOtelOptions {
                    endpoint: Some("https://".to_string()),
                    ..Default::default()
                },
            ),
            (
                "userinfo endpoint",
                ExperimentalOtelOptions {
                    endpoint: Some("https://token@collector.example.com/otel".to_string()),
                    ..Default::default()
                },
            ),
            (
                "userinfo endpoint with password",
                ExperimentalOtelOptions {
                    endpoint: Some("https://user:pass@collector.example.com/otel".to_string()),
                    ..Default::default()
                },
            ),
            (
                "userinfo host bypass endpoint",
                ExperimentalOtelOptions {
                    endpoint: Some("https://api.vercel.com:443@attacker.example/otel".to_string()),
                    ..Default::default()
                },
            ),
            (
                "loopback IPv4 endpoint",
                ExperimentalOtelOptions {
                    endpoint: Some("https://127.0.0.1:4318".to_string()),
                    ..Default::default()
                },
            ),
            (
                "private IPv4 endpoint",
                ExperimentalOtelOptions {
                    endpoint: Some("https://10.0.0.1:4318".to_string()),
                    ..Default::default()
                },
            ),
            (
                "link-local metadata endpoint",
                ExperimentalOtelOptions {
                    endpoint: Some("https://169.254.169.254/latest/meta-data/".to_string()),
                    ..Default::default()
                },
            ),
            (
                "loopback IPv6 endpoint",
                ExperimentalOtelOptions {
                    endpoint: Some("https://[::1]:4318".to_string()),
                    ..Default::default()
                },
            ),
            (
                "GCP metadata hostname",
                ExperimentalOtelOptions {
                    endpoint: Some(
                        "https://metadata.google.internal/computeMetadata/v1".to_string(),
                    ),
                    ..Default::default()
                },
            ),
            (
                "Azure metadata hostname",
                ExperimentalOtelOptions {
                    endpoint: Some("https://instance.metadata.azure.net/metadata".to_string()),
                    ..Default::default()
                },
            ),
        ];

        for (name, options) in cases {
            assert!(
                config_from_options(options, None).is_none(),
                "case '{}': expected None",
                name
            );
        }
    }

    #[test]
    fn endpoint_validation_rejects_blocked_ip_ranges() {
        let blocked = [
            "https://0.0.0.1:4318",
            "https://10.0.0.1:4318",
            "https://172.16.0.1:4318",
            "https://172.31.255.255:4318",
            "https://192.168.0.1:4318",
            "https://100.64.0.1:4318",
            "https://100.100.100.200:4318",
            "https://169.254.170.2:4318",
            "https://224.0.0.1:4318",
            "https://255.255.255.255:4318",
            "https://[fc00::1]:4318",
            "https://[fe80::1]:4318",
            "https://[ff02::1]:4318",
            "https://[2001:db8::1]:4318",
            // IPv4-mapped IPv6 bypass vectors
            "https://[::ffff:169.254.169.254]/latest/meta-data/",
            "https://[::ffff:127.0.0.1]:4318",
            "https://[::ffff:10.0.0.1]:4318",
            "https://[::ffff:192.168.1.1]:4318",
            "https://[::ffff:100.100.100.200]:4318",
        ];

        for endpoint in blocked {
            assert!(
                !is_valid_https_endpoint(endpoint),
                "expected blocked endpoint: {endpoint}"
            );
        }
    }

    #[test]
    fn endpoint_validation_allows_localhost_domain_for_local_collectors() {
        assert!(is_valid_https_endpoint("https://localhost:4318"));
    }

    #[test]
    fn config_from_options_applies_defaults() {
        let options = ExperimentalOtelOptions {
            endpoint: Some("https://example.com/otel".to_string()),
            ..Default::default()
        };

        let config = config_from_options(&options, None).expect("should create config");

        assert_eq!(config.endpoint, "https://example.com/otel");
        assert_eq!(config.protocol, turborepo_otel::Protocol::Grpc);
        assert_eq!(config.timeout.as_millis(), 10_000);
        assert_eq!(config.interval.as_millis(), 15_000);
        assert!(config.headers.is_empty());
        assert!(config.resource_attributes.is_empty());
        assert!(config.metrics.run_summary);
        assert!(!config.metrics.task_details);
        assert!(!config.metrics.run_attributes.id);
        assert!(!config.metrics.run_attributes.scm_revision);
        assert!(!config.metrics.task_attributes.id);
        assert!(!config.metrics.task_attributes.hashes);
    }

    #[test]
    fn config_from_options_respects_custom_values() {
        let mut headers = BTreeMap::new();
        headers.insert("X-Custom".to_string(), "value".to_string());
        let mut resource = BTreeMap::new();
        resource.insert("service.name".to_string(), "my-service".to_string());

        let options = ExperimentalOtelOptions {
            endpoint: Some("  https://example.com/otel  ".to_string()),
            protocol: Some(ExperimentalOtelProtocol::HttpProtobuf),
            timeout_ms: Some(5000),
            interval_ms: Some(30000),
            headers: Some(headers),
            resource: Some(resource),
            metrics: Some(ExperimentalOtelMetricsOptions {
                run_summary: Some(false),
                task_details: Some(true),
                run_attributes: None,
                task_attributes: None,
            }),
            ..Default::default()
        };

        let config = config_from_options(&options, None).expect("should create config");

        assert_eq!(config.endpoint, "https://example.com/otel");
        assert_eq!(config.protocol, turborepo_otel::Protocol::HttpProtobuf);
        assert_eq!(config.timeout.as_millis(), 5000);
        assert_eq!(config.interval.as_millis(), 30000);
        assert_eq!(config.headers.get("X-Custom"), Some(&"value".to_string()));
        assert_eq!(
            config.resource_attributes.get("service.name"),
            Some(&"my-service".to_string())
        );
        assert!(!config.metrics.run_summary);
        assert!(config.metrics.task_details);
    }

    #[test]
    fn metrics_config_applies_defaults_and_overrides() {
        struct MetricsCase {
            name: &'static str,
            options: Option<ExperimentalOtelMetricsOptions>,
            expected: turborepo_otel::MetricsConfig,
        }

        fn expected_metrics(
            run_summary: bool,
            task_details: bool,
            run_id: bool,
            run_scm_revision: bool,
            task_id: bool,
            task_hashes: bool,
        ) -> turborepo_otel::MetricsConfig {
            turborepo_otel::MetricsConfig {
                run_summary,
                task_details,
                run_attributes: turborepo_otel::RunAttributesConfig {
                    id: run_id,
                    scm_revision: run_scm_revision,
                },
                task_attributes: turborepo_otel::TaskAttributesConfig {
                    id: task_id,
                    hashes: task_hashes,
                },
            }
        }

        let cases = [
            MetricsCase {
                name: "defaults",
                options: None,
                expected: expected_metrics(true, false, false, false, false, false),
            },
            MetricsCase {
                name: "both overridden",
                options: Some(ExperimentalOtelMetricsOptions {
                    run_summary: Some(false),
                    task_details: Some(true),
                    run_attributes: None,
                    task_attributes: None,
                }),
                expected: expected_metrics(false, true, false, false, false, false),
            },
            MetricsCase {
                name: "only run_summary overridden",
                options: Some(ExperimentalOtelMetricsOptions {
                    run_summary: Some(false),
                    task_details: None,
                    run_attributes: None,
                    task_attributes: None,
                }),
                expected: expected_metrics(false, false, false, false, false, false),
            },
            MetricsCase {
                name: "only task_details overridden",
                options: Some(ExperimentalOtelMetricsOptions {
                    run_summary: None,
                    task_details: Some(true),
                    run_attributes: None,
                    task_attributes: None,
                }),
                expected: expected_metrics(true, true, false, false, false, false),
            },
            MetricsCase {
                name: "task_attributes overridden",
                options: Some(ExperimentalOtelMetricsOptions {
                    run_summary: None,
                    task_details: None,
                    run_attributes: None,
                    task_attributes: Some(
                        turborepo_config::ExperimentalOtelTaskAttributesOptions {
                            id: Some(true),
                            hashes: Some(true),
                        },
                    ),
                }),
                expected: expected_metrics(true, false, false, false, true, true),
            },
            MetricsCase {
                name: "run_attributes.id enabled",
                options: Some(ExperimentalOtelMetricsOptions {
                    run_summary: None,
                    task_details: None,
                    run_attributes: Some(turborepo_config::ExperimentalOtelRunAttributesOptions {
                        id: Some(true),
                        scm_revision: None,
                    }),
                    task_attributes: None,
                }),
                expected: expected_metrics(true, false, true, false, false, false),
            },
            MetricsCase {
                name: "run_attributes fully enabled",
                options: Some(ExperimentalOtelMetricsOptions {
                    run_summary: None,
                    task_details: None,
                    run_attributes: Some(turborepo_config::ExperimentalOtelRunAttributesOptions {
                        id: Some(true),
                        scm_revision: Some(true),
                    }),
                    task_attributes: None,
                }),
                expected: expected_metrics(true, false, true, true, false, false),
            },
        ];

        for case in cases {
            let result = metrics_config(case.options.as_ref());
            assert_eq!(
                result, case.expected,
                "case '{}': metrics mismatch",
                case.name
            );
        }
    }

    #[test]
    fn go_task_summary_facts_reach_otel_payload() {
        let task = TaskSummary {
            task_id: TaskId::from_static("example.com/api".to_string(), "build".to_string()),
            task: "build".to_string(),
            package: "example.com/api".to_string(),
            shared: SharedTaskSummary {
                hash: Some(Arc::from("task-hash")),
                hash_reason: None,
                inputs: BTreeMap::new(),
                hash_of_external_dependencies: "go-resolution-hash".to_string(),
                cache: TaskCacheSummary::cache_miss(),
                command: "go build -o dist/api .".to_string(),
                cli_arguments: Vec::new(),
                outputs: Some(vec!["dist/api".to_string()]),
                excluded_outputs: None,
                log_file: None,
                directory: Some("apps/api".to_string()),
                dependencies: Vec::new(),
                dependents: Vec::new(),
                with: Vec::new(),
                resolved_task_definition: TaskSummaryTaskDefinition::default(),
                expanded_outputs: Vec::new(),
                framework: String::new(),
                env_mode: EnvMode::Strict,
                environment_variables: TaskEnvVarSummary {
                    specified: TaskEnvConfiguration {
                        env: Vec::new(),
                        pass_through_env: None,
                    },
                    configured: Vec::new(),
                    inferred: Vec::new(),
                    pass_through: None,
                },
                execution: Some(TaskExecutionSummary {
                    start_time: 10,
                    end_time: 20,
                    error: None,
                    exit_code: Some(0),
                }),
                test_selection: None,
            },
        };

        let payload = build_task_payload(&task);
        assert_eq!(payload.task_id, "example.com/api#build");
        assert_eq!(payload.task, "build");
        assert_eq!(payload.package, "example.com/api");
        assert_eq!(payload.command, "go build -o dist/api .");
        assert_eq!(payload.hash, "task-hash");
        assert_eq!(payload.external_inputs_hash, "go-resolution-hash");
        assert_eq!(payload.duration_ms, Some(10.0));
        assert_eq!(payload.exit_code, Some(0));
    }

    #[test]
    fn config_from_options_applies_auth_token() {
        let options = ExperimentalOtelOptions {
            endpoint: Some("https://example.com/otel".to_string()),
            ..Default::default()
        };

        let config = config_from_options(&options, Some("my-token")).expect("should create config");

        assert_eq!(
            config.headers.get("Authorization"),
            Some(&"Bearer my-token".to_string())
        );
    }

    #[test]
    fn config_from_options_preserves_existing_auth_header() {
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_string(), "Bearer user-token".to_string());

        let options = ExperimentalOtelOptions {
            endpoint: Some("https://example.com/otel".to_string()),
            headers: Some(headers),
            ..Default::default()
        };

        let config = config_from_options(&options, Some("remote-cache-token"))
            .expect("should create config");

        assert_eq!(
            config.headers.get("Authorization"),
            Some(&"Bearer user-token".to_string()),
            "should preserve user-provided Authorization header"
        );
    }

    #[test]
    fn apply_auth_token_behavior() {
        struct Case {
            name: &'static str,
            existing_header: Option<(&'static str, &'static str)>,
            token: Option<&'static str>,
            expect_auth: Option<&'static str>,
        }

        let cases = [
            Case {
                name: "adds token when no existing header",
                existing_header: None,
                token: Some("my-token"),
                expect_auth: Some("Bearer my-token"),
            },
            Case {
                name: "skips when no token provided",
                existing_header: None,
                token: None,
                expect_auth: None,
            },
            Case {
                name: "preserves existing Authorization header",
                existing_header: Some(("Authorization", "Bearer existing")),
                token: Some("new-token"),
                expect_auth: Some("Bearer existing"),
            },
            Case {
                name: "case-insensitive: skips when lowercase authorization exists",
                existing_header: Some(("authorization", "Bearer existing")),
                token: Some("new-token"),
                // Case-insensitive check finds "authorization", so no new header is added.
                // We check for "Authorization" (capitalized) which won't exist since
                // the original was lowercase and we didn't add a new one.
                expect_auth: None,
            },
            Case {
                name: "case-insensitive: skips when AUTHORIZATION exists",
                existing_header: Some(("AUTHORIZATION", "Bearer existing")),
                token: Some("new-token"),
                // Case-insensitive check finds "AUTHORIZATION", so no new header is added.
                // We check for "Authorization" (mixed case) which won't exist since
                // the original was uppercase and we didn't add a new one.
                expect_auth: None,
            },
        ];

        for case in cases {
            let mut headers = BTreeMap::new();
            if let Some((key, value)) = case.existing_header {
                headers.insert(key.to_string(), value.to_string());
            }
            let mut config = make_config(headers);

            apply_auth_token(&mut config, case.token);

            assert_eq!(
                config.headers.get("Authorization").map(|s| s.as_str()),
                case.expect_auth,
                "case '{}': Authorization header mismatch",
                case.name
            );

            if let Some((key, value)) = case.existing_header {
                assert_eq!(
                    config.headers.get(key),
                    Some(&value.to_string()),
                    "case '{}': existing header should be preserved",
                    case.name
                );
            }
        }
    }
}
