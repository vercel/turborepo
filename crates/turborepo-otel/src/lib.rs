//! OpenTelemetry metrics exporter for Turborepo.
//!
//! This crate provides OTLP (OpenTelemetry Protocol) metrics export
//! functionality for Turborepo run summaries. It enables sending run and task
//! metrics to any OTLP-compatible observability backend (e.g., Grafana,
//! Datadog, Honeycomb).
//!
//! # Architecture
//!
//! The crate is organized around these core types:
//!
//! - [`Config`]: Resolved configuration for the exporter (endpoint, protocol,
//!   headers, etc.)
//! - [`Protocol`]: The transport protocol to use (gRPC or HTTP/Protobuf)
//! - [`Handle`]: A [`LogSink`] that records metrics from the run event stream;
//!   manages the OTLP exporter lifecycle
//! - [`MetricsConfig`]: Toggle which metric categories to emit (run summaries,
//!   task details)
//!
//! # Usage
//!
//! ```ignore
//! use turborepo_otel::{Config, Handle, MetricsConfig, Protocol};
//! use std::collections::BTreeMap;
//! use std::time::Duration;
//!
//! let config = Config {
//!     endpoint: "https://otel-collector.example.com:4317".to_string(),
//!     protocol: Protocol::Grpc,
//!     headers: BTreeMap::new(),
//!     timeout: Duration::from_secs(10),
//!     interval: Duration::from_secs(15),
//!     resource_attributes: BTreeMap::new(),
//!     metrics: MetricsConfig::default(),
//! };
//!
//! let handle = Handle::try_new(config)?;
//!
//! // Register `handle` on the run event stream; it records metrics when the
//! // run reports its completion.
//!
//! // On shutdown, flush pending metrics:
//! handle.shutdown();
//! ```
//!
//! # Feature Flags
//!
//! This crate is typically used behind the `otel` feature flag in
//! `turborepo-run-summary`. When the feature is disabled, a stub implementation
//! is used that does nothing.
//!
//! # Metrics Emitted
//!
//! When `run_summary` is enabled:
//! - `turbo.run.duration_ms` - Histogram of run durations
//! - `turbo.run.tasks.attempted` - Counter of attempted tasks per run
//! - `turbo.run.tasks.failed` - Counter of failed tasks per run
//! - `turbo.run.tasks.cached` - Counter of cache-hit tasks per run
//!
//! When `task_details` is enabled:
//! - `turbo.task.duration_ms` - Histogram of individual task durations
//! - `turbo.task.cache.events` - Counter of cache events with hit/miss status
//!
//! # Metric Attributes and Cardinality
//!
//! Attributes with unbounded cardinality (unique values grow without limit)
//! are gated behind opt-in config flags to avoid creating excessive metric
//! series in backends like Datadog that charge per unique series.
//!
//! **Always attached** (bounded cardinality):
//! - `turbo.run.exit_code`, `turbo.version`
//! - `turbo.task.name`, `turbo.task.package`, `turbo.task.command`
//! - `turbo.task.cache_status`
//!
//! **Attached when available** (bounded cardinality, omitted when the
//! underlying value is missing):
//! - `turbo.scm.branch`: omitted when SCM branch detection fails
//! - `turbo.task.cache_source`: omitted on cache misses
//! - `turbo.task.exit_code`: omitted when the task did not execute (for
//!   example, on a cache hit)
//!
//! **Gated by `run_attributes`** (unbounded, opt-in):
//! - `turbo.run.id`: unique KSUID per invocation
//! - `turbo.scm.revision`: full Git SHA, unique per commit (also omitted when
//!   SCM revision detection fails)
//!
//! **Gated by `task_attributes`** (unbounded, opt-in):
//! - `turbo.task.id`, `turbo.task.hash`, `turbo.task.external_inputs_hash`

mod auth_http;

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};

use opentelemetry::{
    KeyValue,
    metrics::{Counter, Histogram, Meter, MeterProvider as _},
};
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig, WithTonicConfig};
use opentelemetry_sdk::{
    Resource,
    metrics::{SdkMeterProvider, Temporality, periodic_reader_with_async_runtime},
    runtime::Tokio,
};
use opentelemetry_semantic_conventions::resource::SERVICE_NAME;
use thiserror::Error;
use tonic::metadata::{MetadataKey, MetadataMap, MetadataValue};
use tracing::debug;
use turborepo_log::{CacheOutcome, LogEvent, LogSink, RunCompleted, RunEvent};

const DURATION_HISTOGRAM_BOUNDARIES_MS: &[f64] = &[
    100.0,
    500.0,
    1_000.0,
    2_500.0,
    5_000.0,
    10_000.0,
    15_000.0,
    30_000.0,
    60_000.0,
    120_000.0,
    300_000.0,
    600_000.0,
    900_000.0,
    1_800_000.0,
    3_600_000.0,
];

/// Protocol supported by the OTLP exporter.
///
/// Both gRPC and HTTP transports use `https://` endpoints - see
/// [`validate_endpoint`] for details.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    Hash,
    PartialOrd,
    Ord,
    serde::Deserialize,
    serde::Serialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
    #[default]
    #[serde(alias = "grpc")]
    Grpc,
    #[serde(alias = "http")]
    #[serde(alias = "http/protobuf")]
    HttpProtobuf,
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Protocol::Grpc => write!(f, "grpc"),
            Protocol::HttpProtobuf => write!(f, "http/protobuf"),
        }
    }
}

/// Error returned when parsing an invalid protocol string.
#[derive(Debug)]
pub struct ParseProtocolError(pub String);

impl std::fmt::Display for ParseProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Unsupported protocol `{}`. Use `grpc` or `http/protobuf`.",
            self.0
        )
    }
}

impl std::error::Error for ParseProtocolError {}

impl std::str::FromStr for Protocol {
    type Err = ParseProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "grpc" => Ok(Self::Grpc),
            "http" | "http/protobuf" | "http_protobuf" | "http-protobuf" => Ok(Self::HttpProtobuf),
            _ => Err(ParseProtocolError(s.to_string())),
        }
    }
}

/// Controls which attributes are attached to run-level metrics.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RunAttributesConfig {
    pub id: bool,
    pub scm_revision: bool,
}

/// Controls which attributes are attached to per-task metrics.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TaskAttributesConfig {
    pub id: bool,
    pub hashes: bool,
}

/// Metric toggle configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MetricsConfig {
    pub run_summary: bool,
    pub task_details: bool,
    pub run_attributes: RunAttributesConfig,
    pub task_attributes: TaskAttributesConfig,
}

/// Resolved configuration for the exporter.
#[derive(Debug, Clone)]
pub struct Config {
    pub endpoint: String,
    pub protocol: Protocol,
    pub headers: BTreeMap<String, String>,
    pub timeout: Duration,
    pub interval: Duration,
    pub resource_attributes: BTreeMap<String, String>,
    pub metrics: MetricsConfig,
}

/// Errors that can occur while configuring or using the exporter.
#[derive(Error, Debug)]
pub enum Error {
    #[error("experimentalOtel requires an endpoint")]
    MissingEndpoint,
    #[error("insecure OTLP endpoint `{0}`: endpoint must start with https://")]
    InsecureTransport(String),
    #[error("unsupported OTLP transport scheme `{0}`: endpoint must start with https://")]
    UnsupportedTransport(String),
    #[error("failed to build OTLP exporter: {0}")]
    Exporter(opentelemetry_otlp::ExporterBuildError),
    #[error("invalid OTLP header `{0}`")]
    InvalidHeader(String),
    #[error(
        "Saved Vercel cache credentials cannot be injected into the gRPC OTEL exporter. Use \
         HTTP/protobuf for guarded credential injection."
    )]
    ProtectedGrpcCredential,
    #[error(transparent)]
    HttpClient(#[from] reqwest::Error),
}

struct Instruments {
    run_duration: Histogram<f64>,
    run_attempted: Counter<u64>,
    run_failed: Counter<u64>,
    run_cached: Counter<u64>,
    task_duration: Histogram<f64>,
    task_cache: Counter<u64>,
}

struct HandleInner {
    provider: SdkMeterProvider,
    instruments: Arc<Instruments>,
    metrics: MetricsConfig,
}

/// Handle to the configured exporter.
#[derive(Clone)]
pub struct Handle {
    inner: Arc<HandleInner>,
}

impl std::fmt::Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handle").finish_non_exhaustive()
    }
}

impl Handle {
    pub fn try_new(config: Config) -> Result<Self, Error> {
        Self::try_new_with_credential(config, None)
    }

    pub fn try_new_with_credential(
        mut config: Config,
        credential: Option<turborepo_secret::Credential>,
    ) -> Result<Self, Error> {
        if config.protocol == Protocol::Grpc
            && credential
                .as_ref()
                .is_some_and(|credential| credential.is_saved_vercel())
        {
            return Err(Error::ProtectedGrpcCredential);
        }
        if config.protocol == Protocol::Grpc
            && !config
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("authorization"))
            && let Some(credential) = &credential
        {
            config.headers.insert(
                "Authorization".to_owned(),
                format!("Bearer {}", credential.expose()),
            );
        }
        validate_endpoint(&config.endpoint)?;

        let provider = build_provider(&config, credential)?;
        let meter = provider.meter("turborepo");
        let instruments = Arc::new(create_instruments(&meter));

        tracing::debug!(
            target: "turborepo_otel",
            "initialized otel exporter: endpoint={} protocol={:?} run_summary={} task_details={}",
            loggable_endpoint(&config.endpoint),
            config.protocol,
            config.metrics.run_summary,
            config.metrics.task_details
        );

        Ok(Self {
            inner: Arc::new(HandleInner {
                provider,
                instruments,
                metrics: config.metrics,
            }),
        })
    }

    fn record_completed_run(&self, run: &RunCompleted) {
        tracing::debug!(
            target: "turborepo_otel",
            "record_run payload: run_id={} attempted={} failed={} cached={}",
            run.run_id,
            run.attempted_tasks,
            run.failed_tasks,
            run.cached_tasks
        );
        if self.inner.metrics.run_summary {
            self.inner
                .instruments
                .record_run_summary(run, self.inner.metrics);
        }
        if self.inner.metrics.task_details {
            self.inner
                .instruments
                .record_task_details(run, self.inner.metrics);
        }
    }

    /// Shutdown the exporter, flushing any pending metrics.
    ///
    /// This triggers a final export of any buffered metrics before shutting
    /// down. The operation respects the configured `timeout` from
    /// [`Config`] - if the network is unresponsive, the export will fail
    /// after that timeout expires (default 10 seconds). This prevents CI
    /// pipelines from hanging indefinitely on network issues.
    ///
    /// If more control over shutdown timing is needed, adjust `timeout_ms` in
    /// the turbo.json `experimentalOtel` configuration.
    pub fn shutdown(self) {
        tracing::debug!(target: "turborepo_otel", "shutting down otel exporter");
        // SdkMeterProvider::shutdown flushes pending metrics and shuts down the
        // exporter. The configured timeout applies to the final export operation,
        // ensuring we don't hang indefinitely on network issues.
        if let Err(err) = self.inner.provider.shutdown() {
            debug!(
                "otel exporter shutdown could not flush metrics (collector may be unreachable): \
                 {err}"
            );
        }
    }
}

impl LogSink for Handle {
    fn emit(&self, _event: &LogEvent) {}

    fn run_event(&self, event: &RunEvent) {
        if let RunEvent::RunCompleted(run) = event {
            self.record_completed_run(run);
        }
    }
}

impl Instruments {
    fn record_run_summary(&self, run: &RunCompleted, metrics: MetricsConfig) {
        tracing::debug!(
            target: "turborepo_otel",
            "record_run_summary run_id={} duration_ms={} attempted={}",
            run.run_id,
            run.duration_ms,
            run.attempted_tasks
        );
        let attrs = build_run_attributes(run, metrics.run_attributes);
        let duration_ms = run.duration_ms as f64;
        self.run_duration.record(duration_ms, &attrs);
        self.run_attempted.add(run.attempted_tasks, &attrs);
        self.run_failed.add(run.failed_tasks, &attrs);
        self.run_cached.add(run.cached_tasks, &attrs);
    }

    fn record_task_details(&self, run: &RunCompleted, metrics: MetricsConfig) {
        tracing::debug!(
            target: "turborepo_otel",
            "record_task_details run_id={} task_count={}",
            run.run_id,
            run.tasks.len()
        );
        let base_attrs = build_run_attributes(run, metrics.run_attributes);
        for task in run.tasks.iter() {
            let mut attrs = base_attrs.clone();
            attrs.push(KeyValue::new("turbo.task.name", task.task.clone()));
            attrs.push(KeyValue::new("turbo.task.package", task.package.clone()));
            attrs.push(KeyValue::new("turbo.task.command", task.command.clone()));
            if metrics.task_attributes.id {
                attrs.push(KeyValue::new("turbo.task.id", task.task_id.clone()));
            }
            if metrics.task_attributes.hashes {
                attrs.push(KeyValue::new("turbo.task.hash", task.hash.clone()));
                attrs.push(KeyValue::new(
                    "turbo.task.external_inputs_hash",
                    task.external_inputs_hash.clone(),
                ));
            }
            let cache_status = match task.cache_status {
                CacheOutcome::Hit => "hit",
                CacheOutcome::Miss => "miss",
            };
            attrs.push(KeyValue::new("turbo.task.cache_status", cache_status));
            if let Some(source) = task.cache_source {
                let label = match source {
                    turborepo_log::CacheSource::Local => "LOCAL",
                    turborepo_log::CacheSource::Remote => "REMOTE",
                };
                attrs.push(KeyValue::new("turbo.task.cache_source", label));
            }
            if let Some(exit_code) = task.exit_code {
                attrs.push(KeyValue::new("turbo.task.exit_code", exit_code as i64));
            }
            if let Some(duration) = task.duration_ms {
                self.task_duration.record(duration as f64, &attrs);
            }
            self.task_cache.add(1, &attrs);
        }
    }
}

/// Formats an endpoint for diagnostics: scheme, host, and port only, dropping
/// userinfo, path, query, and fragment. Falls back to a placeholder when the
/// endpoint cannot be parsed.
fn loggable_endpoint(endpoint: &str) -> String {
    let Ok(url) = url::Url::parse(endpoint.trim()) else {
        return "<configured otel endpoint>".to_string();
    };
    let Some(host) = url.host_str() else {
        return "<configured otel endpoint>".to_string();
    };
    match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

/// Validates that the endpoint is non-empty and uses a secure OTLP transport
/// URL scheme.
///
/// Turborepo requires OTLP endpoints to use TLS (`https://`).
fn validate_endpoint(endpoint: &str) -> Result<(), Error> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return Err(Error::MissingEndpoint);
    }

    let lower = endpoint.to_lowercase();
    if lower.starts_with("https://") {
        return Ok(());
    }

    if lower.starts_with("http://") {
        return Err(Error::InsecureTransport(loggable_endpoint(endpoint)));
    }

    // Extract the scheme portion for a helpful error message.
    let scheme = endpoint
        .split_once("://")
        .map(|(s, _)| s)
        .unwrap_or(endpoint);
    Err(Error::UnsupportedTransport(scheme.to_string()))
}

fn build_provider(
    config: &Config,
    credential: Option<turborepo_secret::Credential>,
) -> Result<SdkMeterProvider, Error> {
    let resource = build_resource(config);

    let temporality = default_temporality();
    let exporter = match config.protocol {
        Protocol::Grpc => {
            let export_config = opentelemetry_otlp::ExportConfig {
                endpoint: Some(config.endpoint.clone()),
                protocol: opentelemetry_otlp::Protocol::Grpc,
                timeout: Some(config.timeout),
            };
            let mut builder = opentelemetry_otlp::MetricExporter::builder()
                .with_tonic()
                .with_temporality(temporality)
                .with_export_config(export_config);
            if !config.headers.is_empty() {
                builder = builder.with_metadata(build_metadata(&config.headers)?);
            }
            builder.build().map_err(Error::Exporter)?
        }
        Protocol::HttpProtobuf => {
            let export_config = opentelemetry_otlp::ExportConfig {
                endpoint: Some(config.endpoint.clone()),
                protocol: opentelemetry_otlp::Protocol::HttpBinary,
                timeout: Some(config.timeout),
            };
            let mut builder = opentelemetry_otlp::MetricExporter::builder()
                .with_http()
                .with_http_client(auth_http::CredentialHttpClient::new(
                    credential,
                    config.timeout,
                )?)
                .with_temporality(temporality)
                .with_export_config(export_config);
            if !config.headers.is_empty() {
                let headers: HashMap<_, _> = config.headers.clone().into_iter().collect();
                builder = builder.with_headers(headers);
            }
            builder.build().map_err(Error::Exporter)?
        }
    };

    let reader = periodic_reader_with_async_runtime::PeriodicReader::builder(exporter, Tokio)
        .with_interval(config.interval)
        .build();

    Ok(SdkMeterProvider::builder()
        .with_resource(resource)
        .with_reader(reader)
        .build())
}

fn build_metadata(headers: &BTreeMap<String, String>) -> Result<MetadataMap, Error> {
    let mut map = MetadataMap::new();
    for (key, value) in headers {
        let metadata_key = MetadataKey::from_bytes(key.as_bytes())
            .map_err(|_| Error::InvalidHeader(key.clone()))?;
        let metadata_value = MetadataValue::try_from(value.as_str())
            .map_err(|_| Error::InvalidHeader(key.clone()))?;
        map.insert(metadata_key, metadata_value);
    }
    Ok(map)
}

fn build_resource(config: &Config) -> Resource {
    let mut attrs = Vec::with_capacity(config.resource_attributes.len() + 1);
    let service_name = config
        .resource_attributes
        .get("service.name")
        .cloned()
        .unwrap_or_else(|| "turborepo".to_string());
    attrs.push(KeyValue::new(SERVICE_NAME, service_name));
    for (key, value) in config.resource_attributes.iter() {
        if key == "service.name" {
            continue;
        }
        attrs.push(KeyValue::new(key.clone(), value.clone()));
    }
    Resource::builder_empty().with_attributes(attrs).build()
}

fn default_temporality() -> Temporality {
    Temporality::Delta
}

fn create_instruments(meter: &Meter) -> Instruments {
    let run_duration = meter
        .f64_histogram("turbo.run.duration_ms")
        .with_description("Turborepo run duration in milliseconds")
        .with_unit("ms")
        .with_boundaries(DURATION_HISTOGRAM_BOUNDARIES_MS.to_vec())
        .build();
    let run_attempted = meter
        .u64_counter("turbo.run.tasks.attempted")
        .with_description("Tasks attempted per run")
        .build();
    let run_failed = meter
        .u64_counter("turbo.run.tasks.failed")
        .with_description("Tasks failed per run")
        .build();
    let run_cached = meter
        .u64_counter("turbo.run.tasks.cached")
        .with_description("Tasks served from cache per run")
        .build();
    let task_duration = meter
        .f64_histogram("turbo.task.duration_ms")
        .with_description("Task execution duration in milliseconds")
        .with_unit("ms")
        .with_boundaries(DURATION_HISTOGRAM_BOUNDARIES_MS.to_vec())
        .build();
    let task_cache = meter
        .u64_counter("turbo.task.cache.events")
        .with_description("Cache hit/miss events")
        .build();

    Instruments {
        run_duration,
        run_attempted,
        run_failed,
        run_cached,
        task_duration,
        task_cache,
    }
}

fn build_run_attributes(run: &RunCompleted, run_attributes: RunAttributesConfig) -> Vec<KeyValue> {
    let mut attrs = Vec::with_capacity(6);
    if run_attributes.id {
        attrs.push(KeyValue::new("turbo.run.id", run.run_id.clone()));
    }
    attrs.push(KeyValue::new(
        "turbo.run.exit_code",
        run.exit_code.to_string(),
    ));
    attrs.push(KeyValue::new("turbo.version", run.turbo_version.clone()));
    if let Some(branch) = &run.scm_branch {
        attrs.push(KeyValue::new("turbo.scm.branch", branch.clone()));
    }
    if run_attributes.scm_revision
        && let Some(revision) = &run.scm_revision
    {
        attrs.push(KeyValue::new("turbo.scm.revision", revision.clone()));
    }
    attrs
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use turborepo_log::CompletedTask;

    use super::*;

    #[test]
    fn test_handle_try_new_empty_endpoint() {
        let config = Config {
            endpoint: "".to_string(),
            protocol: Protocol::Grpc,
            headers: BTreeMap::new(),
            timeout: Duration::from_secs(10),
            interval: Duration::from_secs(15),
            resource_attributes: BTreeMap::new(),
            metrics: MetricsConfig::default(),
        };
        let result = Handle::try_new(config);
        assert!(result.is_err());
        match result.unwrap_err() {
            Error::MissingEndpoint => {}
            _ => panic!("Expected MissingEndpoint error"),
        }
    }

    #[test]
    fn test_handle_try_new_whitespace_endpoint() {
        let config = Config {
            endpoint: "   ".to_string(),
            protocol: Protocol::Grpc,
            headers: BTreeMap::new(),
            timeout: Duration::from_secs(10),
            interval: Duration::from_secs(15),
            resource_attributes: BTreeMap::new(),
            metrics: MetricsConfig::default(),
        };
        let result = Handle::try_new(config);
        assert!(result.is_err());
        match result.unwrap_err() {
            Error::MissingEndpoint => {}
            _ => panic!("Expected MissingEndpoint error"),
        }
    }

    #[test]
    fn test_validate_endpoint_unsupported_grpc_scheme() {
        // grpc:// is not a valid URL scheme for OTLP - use https://
        let result = validate_endpoint("grpc://localhost:4317");
        assert!(result.is_err());
        match result.unwrap_err() {
            Error::UnsupportedTransport(scheme) => {
                assert_eq!(scheme, "grpc");
            }
            _ => panic!("Expected UnsupportedTransport error"),
        }
    }

    #[test]
    fn test_validate_endpoint_unsupported_ftp_scheme() {
        let result = validate_endpoint("ftp://example.com");
        assert!(result.is_err());
        match result.unwrap_err() {
            Error::UnsupportedTransport(scheme) => {
                assert_eq!(scheme, "ftp");
            }
            _ => panic!("Expected UnsupportedTransport error"),
        }
    }

    #[test]
    fn test_validate_endpoint_no_scheme() {
        // Endpoint without a scheme should be rejected
        let result = validate_endpoint("localhost:4317");
        assert!(result.is_err());
        match result.unwrap_err() {
            Error::UnsupportedTransport(scheme) => {
                assert_eq!(scheme, "localhost:4317");
            }
            _ => panic!("Expected UnsupportedTransport error"),
        }
    }

    #[test]
    fn test_validate_endpoint_rejects_http() {
        let result = validate_endpoint("http://localhost:4318");
        assert!(result.is_err());
        match result.unwrap_err() {
            Error::InsecureTransport(endpoint) => {
                assert_eq!(endpoint, "http://localhost:4318");
            }
            _ => panic!("Expected InsecureTransport error"),
        }
    }

    #[test]
    fn test_validate_endpoint_valid_https() {
        let result = validate_endpoint("https://otel-collector.example.com:4317");
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_endpoint_case_insensitive() {
        // Scheme validation should be case-insensitive
        assert!(matches!(
            validate_endpoint("HTTP://localhost:4318"),
            Err(Error::InsecureTransport(_))
        ));
        assert!(validate_endpoint("HTTPS://localhost:4317").is_ok());
        assert!(matches!(
            validate_endpoint("Http://localhost:4318"),
            Err(Error::InsecureTransport(_))
        ));
    }

    #[test]
    fn test_loggable_endpoint_strips_credentials_and_path() {
        let endpoint =
            "https://otel-user:otel-pass@collector.example.com:4318/v1/metrics?token=query-secret#fragment-secret";
        let formatted = loggable_endpoint(endpoint);
        assert_eq!(formatted, "https://collector.example.com:4318");
        for secret in [
            "otel-user",
            "otel-pass",
            "v1/metrics",
            "query-secret",
            "fragment-secret",
        ] {
            assert!(!formatted.contains(secret), "{formatted}");
        }
    }

    #[test]
    fn test_loggable_endpoint_falls_back_for_unparseable_url() {
        assert_eq!(
            loggable_endpoint("not a url ?token=query-secret"),
            "<configured otel endpoint>"
        );
    }

    #[test]
    fn test_validate_endpoint_rejects_http_without_leaking_query_token() {
        let result = validate_endpoint("http://localhost:4318?token=synthetic-otel-token");
        match result.unwrap_err() {
            Error::InsecureTransport(endpoint) => {
                assert_eq!(endpoint, "http://localhost:4318");
                assert!(!endpoint.contains("synthetic-otel-token"));
            }
            _ => panic!("Expected InsecureTransport error"),
        }
    }

    #[test]
    fn test_build_metadata_valid() {
        let mut headers = BTreeMap::new();
        headers.insert("authorization".to_string(), "Bearer token123".to_string());
        headers.insert("x-custom-header".to_string(), "value".to_string());

        let result = build_metadata(&headers);
        assert!(result.is_ok());
        let metadata = result.unwrap();
        assert_eq!(metadata.len(), 2);
    }

    #[test]
    fn test_build_metadata_invalid_key() {
        let mut headers = BTreeMap::new();
        headers.insert("\0invalid".to_string(), "value".to_string());

        let result = build_metadata(&headers);
        assert!(result.is_err());
        match result.unwrap_err() {
            Error::InvalidHeader(key) => {
                assert_eq!(key, "\0invalid");
            }
            _ => panic!("Expected InvalidHeader error"),
        }
    }

    #[test]
    fn test_build_metadata_invalid_value() {
        let mut headers = BTreeMap::new();
        headers.insert("valid-key".to_string(), "\0invalid-value".to_string());

        let result = build_metadata(&headers);
        assert!(result.is_err());
        match result.unwrap_err() {
            Error::InvalidHeader(key) => {
                assert_eq!(key, "valid-key");
            }
            _ => panic!("Expected InvalidHeader error"),
        }
    }

    #[test]
    fn test_duration_histogram_boundaries_cover_build_durations() {
        assert!(
            DURATION_HISTOGRAM_BOUNDARIES_MS
                .windows(2)
                .all(|w| w[0] < w[1])
        );
        assert!(DURATION_HISTOGRAM_BOUNDARIES_MS.contains(&10_000.0));
        assert!(DURATION_HISTOGRAM_BOUNDARIES_MS.contains(&120_000.0));
        assert!(DURATION_HISTOGRAM_BOUNDARIES_MS.contains(&300_000.0));
        assert_eq!(DURATION_HISTOGRAM_BOUNDARIES_MS.last(), Some(&3_600_000.0));
    }

    #[test]
    fn test_build_resource_default_service_name() {
        let config = Config {
            endpoint: "https://example.com".to_string(),
            protocol: Protocol::Grpc,
            headers: BTreeMap::new(),
            timeout: Duration::from_secs(10),
            interval: Duration::from_secs(15),
            resource_attributes: BTreeMap::new(),
            metrics: MetricsConfig::default(),
        };
        let resource = build_resource(&config);
        let attrs: Vec<_> = resource
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert!(
            attrs
                .iter()
                .any(|(k, v)| *k == SERVICE_NAME && *v == "turborepo")
        );
    }

    #[test]
    fn test_build_resource_custom_service_name() {
        let mut resource_attrs = BTreeMap::new();
        resource_attrs.insert("service.name".to_string(), "my-service".to_string());
        let config = Config {
            endpoint: "https://example.com".to_string(),
            protocol: Protocol::Grpc,
            headers: BTreeMap::new(),
            timeout: Duration::from_secs(10),
            interval: Duration::from_secs(15),
            resource_attributes: resource_attrs,
            metrics: MetricsConfig::default(),
        };
        let resource = build_resource(&config);
        let attrs: Vec<_> = resource
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert!(
            attrs
                .iter()
                .any(|(k, v)| *k == SERVICE_NAME && *v == "my-service")
        );
    }

    #[test]
    fn test_build_resource_additional_attributes() {
        let mut resource_attrs = BTreeMap::new();
        resource_attrs.insert("env".to_string(), "production".to_string());
        resource_attrs.insert("version".to_string(), "1.0.0".to_string());
        let config = Config {
            endpoint: "https://example.com".to_string(),
            protocol: Protocol::Grpc,
            headers: BTreeMap::new(),
            timeout: Duration::from_secs(10),
            interval: Duration::from_secs(15),
            resource_attributes: resource_attrs,
            metrics: MetricsConfig::default(),
        };
        let resource = build_resource(&config);
        let attrs: Vec<_> = resource
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(attrs.len(), 3);
        assert!(
            attrs
                .iter()
                .any(|(k, v)| *k == SERVICE_NAME && *v == "turborepo")
        );
        assert!(attrs.iter().any(|(k, v)| *k == "env" && *v == "production"));
        assert!(attrs.iter().any(|(k, v)| *k == "version" && *v == "1.0.0"));
    }

    #[test]
    fn test_build_resource_no_duplicate_service_name() {
        let mut resource_attrs = BTreeMap::new();
        resource_attrs.insert("service.name".to_string(), "custom".to_string());
        resource_attrs.insert("env".to_string(), "production".to_string());
        let config = Config {
            endpoint: "https://example.com".to_string(),
            protocol: Protocol::Grpc,
            headers: BTreeMap::new(),
            timeout: Duration::from_secs(10),
            interval: Duration::from_secs(15),
            resource_attributes: resource_attrs,
            metrics: MetricsConfig::default(),
        };
        let resource = build_resource(&config);
        let attrs: Vec<_> = resource
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let service_name_count = attrs.iter().filter(|(k, _)| *k == SERVICE_NAME).count();
        assert_eq!(service_name_count, 1);
        assert!(
            attrs
                .iter()
                .any(|(k, v)| *k == SERVICE_NAME && *v == "custom")
        );
    }

    fn test_handle(
        metrics: MetricsConfig,
    ) -> (Handle, opentelemetry_sdk::metrics::InMemoryMetricExporter) {
        let exporter = opentelemetry_sdk::metrics::InMemoryMetricExporter::default();
        let reader = opentelemetry_sdk::metrics::PeriodicReader::builder(exporter.clone()).build();
        let provider = SdkMeterProvider::builder().with_reader(reader).build();
        let meter = provider.meter("turborepo");
        let instruments = Arc::new(create_instruments(&meter));
        (
            Handle {
                inner: Arc::new(HandleInner {
                    provider,
                    instruments,
                    metrics,
                }),
            },
            exporter,
        )
    }

    fn completed_run() -> RunCompleted {
        RunCompleted {
            run_id: "run-1".to_string(),
            turbo_version: "2.0.0".to_string(),
            duration_ms: 1500,
            attempted_tasks: 3,
            failed_tasks: 1,
            cached_tasks: 1,
            exit_code: 1,
            scm_branch: Some("main".to_string()),
            scm_revision: Some("abc123".to_string()),
            tasks: vec![
                CompletedTask {
                    task_id: "pkg#build".to_string(),
                    task: "build".to_string(),
                    package: "pkg".to_string(),
                    hash: "task-hash".to_string(),
                    external_inputs_hash: "deps-hash".to_string(),
                    command: "echo build".to_string(),
                    duration_ms: Some(20),
                    cache_status: CacheOutcome::Hit,
                    cache_source: Some(turborepo_log::CacheSource::Local),
                    exit_code: Some(0),
                },
                CompletedTask {
                    task_id: "pkg#test".to_string(),
                    task: "test".to_string(),
                    package: "pkg".to_string(),
                    hash: "test-hash".to_string(),
                    external_inputs_hash: "deps-hash".to_string(),
                    command: "echo test".to_string(),
                    duration_ms: None,
                    cache_status: CacheOutcome::Miss,
                    cache_source: None,
                    exit_code: None,
                },
            ],
        }
    }

    fn kv_map<'a>(
        attrs: impl Iterator<Item = &'a KeyValue>,
    ) -> std::collections::BTreeMap<String, String> {
        attrs
            .map(|kv| (kv.key.as_str().to_string(), kv.value.to_string()))
            .collect()
    }

    fn metric_names(data: &opentelemetry_sdk::metrics::data::ResourceMetrics) -> Vec<String> {
        data.scope_metrics()
            .flat_map(|scope| scope.metrics().map(|metric| metric.name().to_string()))
            .collect()
    }

    #[test]
    fn run_completed_event_records_metrics_without_duplicates() {
        let metrics = MetricsConfig {
            run_summary: true,
            task_details: true,
            run_attributes: RunAttributesConfig {
                id: true,
                scm_revision: true,
            },
            task_attributes: TaskAttributesConfig {
                id: true,
                hashes: true,
            },
        };
        let (handle, exporter) = test_handle(metrics);
        let run = completed_run();

        handle.run_event(&RunEvent::RunCompleted(run.clone()));
        // Events other than a completed run record nothing.
        handle.run_event(&RunEvent::CacheLookup {
            hash: "hash".to_string(),
            source: turborepo_log::CacheSource::Local,
            outcome: CacheOutcome::Hit,
            duration: 1,
        });
        handle.run_event(&RunEvent::TaskStarted {
            task: "pkg#build".to_string(),
        });
        drop(run);

        handle.inner.provider.force_flush().unwrap();
        let finished = exporter.get_finished_metrics().unwrap();
        let collected = finished.last().expect("metrics were exported");
        let names = metric_names(collected);
        for expected in [
            "turbo.run.duration_ms",
            "turbo.run.tasks.attempted",
            "turbo.run.tasks.failed",
            "turbo.run.tasks.cached",
            "turbo.task.duration_ms",
            "turbo.task.cache.events",
        ] {
            assert!(names.contains(&expected.to_string()), "missing {expected}");
        }

        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};

        let find_metric = |name: &str| -> &opentelemetry_sdk::metrics::data::Metric {
            collected
                .scope_metrics()
                .flat_map(|scope| scope.metrics())
                .find(|metric| metric.name() == name)
                .unwrap_or_else(|| panic!("metric {name} was not exported"))
        };
        let expected_run_attrs: std::collections::BTreeMap<String, String> = [
            ("turbo.run.id", "run-1"),
            ("turbo.run.exit_code", "1"),
            ("turbo.version", "2.0.0"),
            ("turbo.scm.branch", "main"),
            ("turbo.scm.revision", "abc123"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();

        let run_duration = find_metric("turbo.run.duration_ms");
        let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = run_duration.data() else {
            panic!("run duration is a histogram");
        };
        let points: Vec<_> = histogram.data_points().collect();
        assert_eq!(points.len(), 1, "one run point");
        assert_eq!(points[0].sum(), 1500.0);
        assert_eq!(kv_map(points[0].attributes()), expected_run_attrs);

        for (name, expected) in [
            ("turbo.run.tasks.attempted", 3u64),
            ("turbo.run.tasks.failed", 1),
            ("turbo.run.tasks.cached", 1),
        ] {
            let metric = find_metric(name);
            let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                panic!("{name} is a sum");
            };
            let points: Vec<_> = sum.data_points().collect();
            assert_eq!(points.len(), 1, "one point for {name}");
            assert_eq!(points[0].value(), expected);
            assert_eq!(kv_map(points[0].attributes()), expected_run_attrs);
        }

        let task_duration = find_metric("turbo.task.duration_ms");
        let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = task_duration.data() else {
            panic!("task duration is a histogram");
        };
        let points: Vec<_> = histogram.data_points().collect();
        assert_eq!(points.len(), 1, "only the executed task has a duration");
        assert_eq!(points[0].sum(), 20.0);
        let mut expected_task_attrs = expected_run_attrs.clone();
        expected_task_attrs.extend([
            ("turbo.task.name".to_string(), "build".to_string()),
            ("turbo.task.package".to_string(), "pkg".to_string()),
            ("turbo.task.command".to_string(), "echo build".to_string()),
            ("turbo.task.id".to_string(), "pkg#build".to_string()),
            ("turbo.task.hash".to_string(), "task-hash".to_string()),
            (
                "turbo.task.external_inputs_hash".to_string(),
                "deps-hash".to_string(),
            ),
            ("turbo.task.cache_status".to_string(), "hit".to_string()),
            ("turbo.task.cache_source".to_string(), "LOCAL".to_string()),
            ("turbo.task.exit_code".to_string(), "0".to_string()),
        ]);
        assert_eq!(kv_map(points[0].attributes()), expected_task_attrs);

        let task_cache = find_metric("turbo.task.cache.events");
        let AggregatedMetrics::U64(MetricData::Sum(sum)) = task_cache.data() else {
            panic!("task cache events is a sum");
        };
        let points: Vec<_> = sum.data_points().collect();
        assert_eq!(points.len(), 2, "one point per task cache status");
        let hit = points
            .iter()
            .find(|point| {
                kv_map(point.attributes()).get("turbo.task.name") == Some(&"build".to_string())
            })
            .expect("hit task point");
        assert_eq!(hit.value(), 1);
        assert_eq!(kv_map(hit.attributes()), expected_task_attrs);
        let miss = points
            .iter()
            .find(|point| {
                kv_map(point.attributes()).get("turbo.task.name") == Some(&"test".to_string())
            })
            .expect("miss task point");
        assert_eq!(miss.value(), 1);
        let mut expected_miss_attrs = expected_run_attrs;
        expected_miss_attrs.extend([
            ("turbo.task.name".to_string(), "test".to_string()),
            ("turbo.task.package".to_string(), "pkg".to_string()),
            ("turbo.task.command".to_string(), "echo test".to_string()),
            ("turbo.task.id".to_string(), "pkg#test".to_string()),
            ("turbo.task.hash".to_string(), "test-hash".to_string()),
            (
                "turbo.task.external_inputs_hash".to_string(),
                "deps-hash".to_string(),
            ),
            ("turbo.task.cache_status".to_string(), "miss".to_string()),
        ]);
        assert_eq!(kv_map(miss.attributes()), expected_miss_attrs);

        drop(handle);
    }
}
