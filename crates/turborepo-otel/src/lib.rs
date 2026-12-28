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
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Request};
use thiserror::Error;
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

const SERVICE_NAME: &str = "service.name";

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
    Exporter(String),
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

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Value {
    Str(String),
    Int(i64),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Str(value) => f.write_str(value),
            Value::Int(value) => write!(f, "{value}"),
        }
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::Str(value.to_owned())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::Str(value)
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct KeyValue {
    key: String,
    value: Value,
}

impl KeyValue {
    fn new(key: impl Into<String>, value: impl Into<Value>) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
        }
    }
}

struct Resource {
    attributes: Vec<KeyValue>,
}

#[cfg(test)]
impl Resource {
    fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.attributes.iter().filter_map(|kv| match &kv.value {
            Value::Str(value) => Some((kv.key.as_str(), value.as_str())),
            Value::Int(_) => None,
        })
    }
}

struct HistogramPoint {
    count: u64,
    sum: f64,
    bucket_counts: Vec<u64>,
}

impl HistogramPoint {
    fn new(boundaries_len: usize) -> Self {
        Self {
            count: 0,
            sum: 0.0,
            bucket_counts: vec![0; boundaries_len + 1],
        }
    }

    fn record(&mut self, value: f64, boundaries: &[f64]) {
        self.count += 1;
        self.sum += value;
        let bucket = boundaries.partition_point(|bound| value > *bound);
        self.bucket_counts[bucket] += 1;
    }
}

#[derive(Default)]
struct Histogram {
    points: BTreeMap<Vec<KeyValue>, HistogramPoint>,
}

impl Histogram {
    fn record(&mut self, value: f64, attrs: Vec<KeyValue>, boundaries: &[f64]) {
        let point = self
            .points
            .entry(attrs)
            .or_insert_with(|| HistogramPoint::new(boundaries.len()));
        point.record(value, boundaries);
    }
}

#[derive(Default)]
struct Counter {
    points: BTreeMap<Vec<KeyValue>, u64>,
}

impl Counter {
    fn add(&mut self, value: u64, attrs: Vec<KeyValue>) {
        *self.points.entry(attrs).or_insert(0) += value;
    }
}

#[derive(Default)]
struct MetricData {
    run_duration: Histogram,
    run_attempted: Counter,
    run_failed: Counter,
    run_cached: Counter,
    task_duration: Histogram,
    task_cache: Counter,
}

impl MetricData {
    fn is_empty(&self) -> bool {
        self.run_duration.points.is_empty()
            && self.run_attempted.points.is_empty()
            && self.run_failed.points.is_empty()
            && self.run_cached.points.is_empty()
            && self.task_duration.points.is_empty()
            && self.task_cache.points.is_empty()
    }
}

struct Delta {
    start_time_unix_nano: u64,
    time_unix_nano: u64,
    data: MetricData,
}

struct MetricState {
    start_time_unix_nano: u64,
    data: MetricData,
}

struct Instruments {
    state: Mutex<MetricState>,
}

impl Instruments {
    fn new() -> Self {
        Self {
            state: Mutex::new(MetricState {
                start_time_unix_nano: unix_nanos(),
                data: MetricData::default(),
            }),
        }
    }

    fn record_run_summary(&self, run: &RunCompleted, metrics: MetricsConfig) {
        tracing::debug!(
            target: "turborepo_otel",
            "record_run_summary run_id={} duration_ms={} attempted={}",
            run.run_id,
            run.duration_ms,
            run.attempted_tasks
        );
        let attrs = build_run_attributes(run, metrics.run_attributes);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.data.run_duration.record(
            run.duration_ms as f64,
            attrs.clone(),
            DURATION_HISTOGRAM_BOUNDARIES_MS,
        );
        state
            .data
            .run_attempted
            .add(run.attempted_tasks, attrs.clone());
        state.data.run_failed.add(run.failed_tasks, attrs.clone());
        state.data.run_cached.add(run.cached_tasks, attrs);
    }

    fn record_task_details(&self, run: &RunCompleted, metrics: MetricsConfig) {
        tracing::debug!(
            target: "turborepo_otel",
            "record_task_details run_id={} task_count={}",
            run.run_id,
            run.tasks.len()
        );
        let base_attrs = build_run_attributes(run, metrics.run_attributes);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
                state.data.task_duration.record(
                    duration as f64,
                    attrs.clone(),
                    DURATION_HISTOGRAM_BOUNDARIES_MS,
                );
            }
            state.data.task_cache.add(1, attrs);
        }
    }

    fn take_delta(&self, now: u64) -> Delta {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let data = std::mem::take(&mut state.data);
        let start_time_unix_nano = state.start_time_unix_nano;
        state.start_time_unix_nano = now;
        Delta {
            start_time_unix_nano,
            time_unix_nano: now,
            data,
        }
    }
}

struct Exporter {
    protocol: Protocol,
    url: String,
    headers: HeaderMap,
    resource: Resource,
    client: auth_http::CredentialHttpClient,
}

impl Exporter {
    async fn send(&self, payload: Vec<u8>) -> Result<(), auth_http::HttpError> {
        let body = match self.protocol {
            Protocol::Grpc => {
                let mut framed = Vec::with_capacity(payload.len() + 5);
                framed.push(0);
                framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                framed.extend_from_slice(&payload);
                Bytes::from(framed)
            }
            Protocol::HttpProtobuf => Bytes::from(payload),
        };
        let mut request = Request::builder()
            .method(http::Method::POST)
            .uri(self.url.as_str())
            .body(body)?;
        request.headers_mut().insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static(match self.protocol {
                Protocol::Grpc => "application/grpc",
                Protocol::HttpProtobuf => "application/x-protobuf",
            }),
        );
        if self.protocol == Protocol::Grpc {
            request
                .headers_mut()
                .insert("te", HeaderValue::from_static("trailers"));
        }
        for (name, value) in &self.headers {
            request.headers_mut().insert(name.clone(), value.clone());
        }
        let response = self.client.send_bytes(request).await?;
        if !response.status().is_success() {
            return Err(Box::new(std::io::Error::other(format!(
                "OTLP endpoint returned HTTP {}",
                response.status()
            ))));
        }
        Ok(())
    }
}

struct HandleInner {
    exporter: Exporter,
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

        let exporter = build_exporter(&config, credential)?;
        let instruments = Arc::new(Instruments::new());

        tracing::debug!(
            target: "turborepo_otel",
            "initialized otel exporter: endpoint={} protocol={:?} run_summary={} task_details={}",
            config.endpoint,
            config.protocol,
            config.metrics.run_summary,
            config.metrics.task_details
        );

        Ok(Self {
            inner: Arc::new(HandleInner {
                exporter,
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
        let delta = self.inner.instruments.take_delta(unix_nanos());
        if delta.data.is_empty() {
            return;
        }
        let payload = encode_export_request(&self.inner.exporter.resource, &delta);
        let inner = Arc::clone(&self.inner);
        let result = std::thread::spawn(move || -> Result<(), String> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            runtime
                .block_on(inner.exporter.send(payload))
                .map_err(|error| error.to_string())
        })
        .join();
        match result {
            Ok(Ok(())) => {}
            Ok(Err(err)) => debug!(
                "otel exporter shutdown could not flush metrics (collector may be unreachable): \
                 {err}"
            ),
            Err(_) => {
                debug!("otel exporter shutdown could not flush metrics: export thread failed")
            }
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
        return Err(Error::InsecureTransport(endpoint.to_string()));
    }

    // Extract the scheme portion for a helpful error message.
    let scheme = endpoint
        .split_once("://")
        .map(|(s, _)| s)
        .unwrap_or(endpoint);
    Err(Error::UnsupportedTransport(scheme.to_string()))
}

fn build_exporter(
    config: &Config,
    credential: Option<turborepo_secret::Credential>,
) -> Result<Exporter, Error> {
    let resource = build_resource(config);
    let headers = build_metadata(&config.headers)?;
    let url = match config.protocol {
        Protocol::HttpProtobuf => {
            reqwest::Url::parse(&config.endpoint)
                .map_err(|error| Error::Exporter(error.to_string()))?;
            config.endpoint.clone()
        }
        Protocol::Grpc => {
            let mut url = reqwest::Url::parse(&config.endpoint)
                .map_err(|error| Error::Exporter(error.to_string()))?;
            url.set_path("/opentelemetry.proto.collector.metrics.v1.MetricsService/Export");
            url.set_query(None);
            url.set_fragment(None);
            url.to_string()
        }
    };
    let client_credential = match config.protocol {
        Protocol::HttpProtobuf => credential,
        Protocol::Grpc => None,
    };
    let client = auth_http::CredentialHttpClient::new(client_credential, config.timeout)?;
    Ok(Exporter {
        protocol: config.protocol,
        url,
        headers,
        resource,
        client,
    })
}

fn build_metadata(headers: &BTreeMap<String, String>) -> Result<HeaderMap, Error> {
    let mut map = HeaderMap::new();
    for (key, value) in headers {
        let metadata_key = HeaderName::from_bytes(key.as_bytes())
            .map_err(|_| Error::InvalidHeader(key.clone()))?;
        let metadata_value =
            HeaderValue::from_str(value).map_err(|_| Error::InvalidHeader(key.clone()))?;
        map.insert(metadata_key, metadata_value);
    }
    Ok(map)
}

fn build_resource(config: &Config) -> Resource {
    let mut attrs = Vec::with_capacity(config.resource_attributes.len() + 1);
    let service_name = config
        .resource_attributes
        .get(SERVICE_NAME)
        .cloned()
        .unwrap_or_else(|| "turborepo".to_string());
    attrs.push(KeyValue::new(SERVICE_NAME, service_name));
    for (key, value) in config.resource_attributes.iter() {
        if key == SERVICE_NAME {
            continue;
        }
        attrs.push(KeyValue::new(key.clone(), value.clone()));
    }
    Resource { attributes: attrs }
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

fn unix_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0)
}

fn encode_export_request(resource: &Resource, delta: &Delta) -> Vec<u8> {
    let mut scope = Vec::new();
    write_string(&mut scope, 1, "turborepo");

    let mut scope_metrics = Vec::new();
    write_message(&mut scope_metrics, 1, &scope);

    let start = delta.start_time_unix_nano;
    let time = delta.time_unix_nano;
    let data = &delta.data;

    if let Some(metric) = encode_histogram_metric(
        "turbo.run.duration_ms",
        "Turborepo run duration in milliseconds",
        "ms",
        &data.run_duration.points,
        start,
        time,
    ) {
        write_message(&mut scope_metrics, 2, &metric);
    }
    if let Some(metric) = encode_counter_metric(
        "turbo.run.tasks.attempted",
        "Tasks attempted per run",
        &data.run_attempted.points,
        start,
        time,
    ) {
        write_message(&mut scope_metrics, 2, &metric);
    }
    if let Some(metric) = encode_counter_metric(
        "turbo.run.tasks.failed",
        "Tasks failed per run",
        &data.run_failed.points,
        start,
        time,
    ) {
        write_message(&mut scope_metrics, 2, &metric);
    }
    if let Some(metric) = encode_counter_metric(
        "turbo.run.tasks.cached",
        "Tasks served from cache per run",
        &data.run_cached.points,
        start,
        time,
    ) {
        write_message(&mut scope_metrics, 2, &metric);
    }
    if let Some(metric) = encode_histogram_metric(
        "turbo.task.duration_ms",
        "Task execution duration in milliseconds",
        "ms",
        &data.task_duration.points,
        start,
        time,
    ) {
        write_message(&mut scope_metrics, 2, &metric);
    }
    if let Some(metric) = encode_counter_metric(
        "turbo.task.cache.events",
        "Cache hit/miss events",
        &data.task_cache.points,
        start,
        time,
    ) {
        write_message(&mut scope_metrics, 2, &metric);
    }

    let resource_message = encode_resource(resource);
    let mut resource_metrics = Vec::new();
    write_message(&mut resource_metrics, 1, &resource_message);
    write_message(&mut resource_metrics, 2, &scope_metrics);

    let mut request = Vec::new();
    write_message(&mut request, 1, &resource_metrics);
    request
}

fn encode_resource(resource: &Resource) -> Vec<u8> {
    let mut message = Vec::new();
    for attr in &resource.attributes {
        write_message(&mut message, 1, &encode_key_value(attr));
    }
    message
}

fn encode_key_value(attr: &KeyValue) -> Vec<u8> {
    let mut value = Vec::new();
    match &attr.value {
        Value::Str(string) => write_string(&mut value, 1, string),
        Value::Int(int) => write_varint_field(&mut value, 3, *int as u64),
    }
    let mut message = Vec::new();
    write_string(&mut message, 1, &attr.key);
    write_message(&mut message, 2, &value);
    message
}

fn encode_counter_metric(
    name: &str,
    description: &str,
    points: &BTreeMap<Vec<KeyValue>, u64>,
    start: u64,
    time: u64,
) -> Option<Vec<u8>> {
    if points.is_empty() {
        return None;
    }
    let mut sum = Vec::new();
    for (attrs, value) in points {
        let mut point = Vec::new();
        for attr in attrs {
            write_message(&mut point, 7, &encode_key_value(attr));
        }
        write_fixed64_field(&mut point, 2, start);
        write_fixed64_field(&mut point, 3, time);
        write_fixed64_field(&mut point, 6, *value);
        write_message(&mut sum, 1, &point);
    }
    write_varint_field(&mut sum, 2, 1);
    write_varint_field(&mut sum, 3, 1);

    let mut metric = Vec::new();
    write_string(&mut metric, 1, name);
    write_string(&mut metric, 2, description);
    write_message(&mut metric, 7, &sum);
    Some(metric)
}

fn encode_histogram_metric(
    name: &str,
    description: &str,
    unit: &str,
    points: &BTreeMap<Vec<KeyValue>, HistogramPoint>,
    start: u64,
    time: u64,
) -> Option<Vec<u8>> {
    if points.is_empty() {
        return None;
    }
    let mut bounds = Vec::with_capacity(DURATION_HISTOGRAM_BOUNDARIES_MS.len() * 8);
    for boundary in DURATION_HISTOGRAM_BOUNDARIES_MS {
        bounds.extend_from_slice(&boundary.to_le_bytes());
    }
    let mut histogram = Vec::new();
    for (attrs, point) in points {
        let mut data_point = Vec::new();
        for attr in attrs {
            write_message(&mut data_point, 9, &encode_key_value(attr));
        }
        write_fixed64_field(&mut data_point, 2, start);
        write_fixed64_field(&mut data_point, 3, time);
        write_fixed64_field(&mut data_point, 4, point.count);
        write_fixed64_field(&mut data_point, 5, point.sum.to_bits());
        let mut counts = Vec::with_capacity(point.bucket_counts.len() * 8);
        for count in &point.bucket_counts {
            counts.extend_from_slice(&count.to_le_bytes());
        }
        write_bytes(&mut data_point, 6, &counts);
        write_bytes(&mut data_point, 7, &bounds);
        write_message(&mut histogram, 1, &data_point);
    }
    write_varint_field(&mut histogram, 2, 1);

    let mut metric = Vec::new();
    write_string(&mut metric, 1, name);
    write_string(&mut metric, 2, description);
    write_string(&mut metric, 3, unit);
    write_message(&mut metric, 9, &histogram);
    Some(metric)
}

fn write_varint(buffer: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        buffer.push((value as u8) | 0x80);
        value >>= 7;
    }
    buffer.push(value as u8);
}

fn write_tag(buffer: &mut Vec<u8>, field: u32, wire_type: u32) {
    write_varint(buffer, u64::from((field << 3) | wire_type));
}

fn write_bytes(buffer: &mut Vec<u8>, field: u32, value: &[u8]) {
    write_tag(buffer, field, 2);
    write_varint(buffer, value.len() as u64);
    buffer.extend_from_slice(value);
}

fn write_string(buffer: &mut Vec<u8>, field: u32, value: &str) {
    write_bytes(buffer, field, value.as_bytes());
}

fn write_message(buffer: &mut Vec<u8>, field: u32, value: &[u8]) {
    write_bytes(buffer, field, value);
}

fn write_fixed64_field(buffer: &mut Vec<u8>, field: u32, value: u64) {
    write_tag(buffer, field, 1);
    buffer.extend_from_slice(&value.to_le_bytes());
}

fn write_varint_field(buffer: &mut Vec<u8>, field: u32, value: u64) {
    write_tag(buffer, field, 0);
    write_varint(buffer, value);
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
        let attrs: Vec<_> = resource.iter().collect();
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
        let attrs: Vec<_> = resource.iter().collect();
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
        let attrs: Vec<_> = resource.iter().collect();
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
        let attrs: Vec<_> = resource.iter().collect();
        let service_name_count = attrs.iter().filter(|(k, _)| *k == SERVICE_NAME).count();
        assert_eq!(service_name_count, 1);
        assert!(
            attrs
                .iter()
                .any(|(k, v)| *k == SERVICE_NAME && *v == "custom")
        );
    }

    fn test_handle(metrics: MetricsConfig) -> Handle {
        Handle::try_new(Config {
            endpoint: "https://example.com/v1/metrics".to_string(),
            protocol: Protocol::HttpProtobuf,
            headers: BTreeMap::new(),
            timeout: Duration::from_secs(1),
            interval: Duration::from_secs(15),
            resource_attributes: BTreeMap::new(),
            metrics,
        })
        .expect("test handle")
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

    fn kv_map(attrs: &[KeyValue]) -> BTreeMap<String, String> {
        attrs
            .iter()
            .map(|kv| (kv.key.clone(), kv.value.to_string()))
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
        let handle = test_handle(metrics);
        let run = completed_run();

        handle.run_event(&RunEvent::RunCompleted(run));
        handle.run_event(&RunEvent::CacheLookup {
            hash: "hash".to_string(),
            source: turborepo_log::CacheSource::Local,
            outcome: CacheOutcome::Hit,
            duration: 1,
        });
        handle.run_event(&RunEvent::TaskStarted {
            task: "pkg#build".to_string(),
        });

        let delta = handle.inner.instruments.take_delta(unix_nanos());
        assert!(!delta.data.is_empty());
        let expected_run_attrs: BTreeMap<String, String> = [
            ("turbo.run.id", "run-1"),
            ("turbo.run.exit_code", "1"),
            ("turbo.version", "2.0.0"),
            ("turbo.scm.branch", "main"),
            ("turbo.scm.revision", "abc123"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();

        let run_duration_points: Vec<_> = delta.data.run_duration.points.iter().collect();
        assert_eq!(run_duration_points.len(), 1, "one run point");
        let (run_attrs, run_point) = run_duration_points[0];
        assert_eq!(run_point.sum, 1500.0);
        assert_eq!(run_point.count, 1);
        assert_eq!(
            run_point.bucket_counts[3], 1,
            "1500ms is in the 2500ms bucket"
        );
        assert_eq!(kv_map(run_attrs), expected_run_attrs);

        for (name, points, expected) in [
            (
                "turbo.run.tasks.attempted",
                delta.data.run_attempted.points.iter().collect::<Vec<_>>(),
                3u64,
            ),
            (
                "turbo.run.tasks.failed",
                delta.data.run_failed.points.iter().collect::<Vec<_>>(),
                1,
            ),
            (
                "turbo.run.tasks.cached",
                delta.data.run_cached.points.iter().collect::<Vec<_>>(),
                1,
            ),
        ] {
            assert_eq!(points.len(), 1, "one point for {name}");
            assert_eq!(*points[0].1, expected);
            assert_eq!(kv_map(points[0].0), expected_run_attrs);
        }

        let task_duration_points: Vec<_> = delta.data.task_duration.points.iter().collect();
        assert_eq!(
            task_duration_points.len(),
            1,
            "only the executed task has a duration"
        );
        let (task_attrs, task_point) = task_duration_points[0];
        assert_eq!(task_point.sum, 20.0);
        assert_eq!(task_point.count, 1);
        assert_eq!(task_point.bucket_counts[0], 1);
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
        assert_eq!(kv_map(task_attrs), expected_task_attrs);

        let task_cache_points: Vec<_> = delta.data.task_cache.points.iter().collect();
        assert_eq!(
            task_cache_points.len(),
            2,
            "one point per task cache status"
        );
        let hit = task_cache_points
            .iter()
            .find(|(attrs, _)| {
                kv_map(attrs).get("turbo.task.name").map(String::as_str) == Some("build")
            })
            .expect("hit task point");
        assert_eq!(*hit.1, 1);
        assert_eq!(kv_map(hit.0), expected_task_attrs);
        let miss = task_cache_points
            .iter()
            .find(|(attrs, _)| {
                kv_map(attrs).get("turbo.task.name").map(String::as_str) == Some("test")
            })
            .expect("miss task point");
        assert_eq!(*miss.1, 1);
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
        assert_eq!(kv_map(miss.0), expected_miss_attrs);

        let payload = encode_export_request(&handle.inner.exporter.resource, &delta);
        assert!(
            payload
                .windows("turbo.run.duration_ms".len())
                .any(|window| window == b"turbo.run.duration_ms")
        );

        let second = handle.inner.instruments.take_delta(unix_nanos());
        assert!(second.data.is_empty(), "delta clears exported points");
    }
}
