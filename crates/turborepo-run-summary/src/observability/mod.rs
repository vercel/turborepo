//! Observability abstraction layer for Turborepo runs.
//!
//! This module provides a generic interface for recording metrics and telemetry
//! from completed Turborepo runs. The public API consists of:
//!
//! - [`Handle`]: An opaque handle to an observability backend
//! - [`try_init`]: Factory function to initialize an observability backend
//!
//! Currently, only OpenTelemetry is supported as a backend. Additional backends
//! can be added by:
//!
//! 1. Creating a new submodule (e.g., `observability::prometheus`) that
//!    implements the internal `RunObserver` trait
//! 2. Adding a `try_init_*` function that returns `Option<Handle>`
//! 3. Updating `try_init` to dispatch to the appropriate backend based on
//!    config
//!
//! The abstraction ensures that callers only depend on the generic `Handle`
//! type and are not coupled to any specific observability implementation.
//! Observers are sinks on the run event stream.

use std::sync::Arc;

use turborepo_config::ExperimentalObservabilityOptions;
use turborepo_log::LogSink;

mod otel;

/// Trait for observing completed Turborepo runs, allowing different
/// observability backends like OpenTelemetry to be plugged in.
pub(crate) trait RunObserver: LogSink + Send + Sync {
    /// Shutdown the observer, flushing any pending metrics.
    /// This is called when the handle is dropped or explicitly shut down.
    fn shutdown(&self);
}

/// A generic handle to an observability backend.
///
/// This is the only type that callers need to know about.
/// The concrete backend implementation is hidden behind the `RunObserver`
/// trait.
#[derive(Clone)]
pub struct Handle {
    pub(crate) inner: Arc<dyn RunObserver>,
}

impl std::fmt::Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handle").finish_non_exhaustive()
    }
}

impl Handle {
    /// The observer as a sink for the run event stream.
    pub fn sink(&self) -> Arc<dyn LogSink> {
        self.inner.clone()
    }

    /// Shutdown the observer, flushing any pending metrics.
    pub fn shutdown(&self) {
        // We only have an Arc<dyn RunObserver>, so we delegate shutdown to the trait
        // and let the concrete implementation handle any shared references.
        self.inner.shutdown();
    }

    /// Initialize an observability handle from configuration options.
    ///
    /// Returns `None` if observability is disabled or misconfigured.
    ///
    /// Currently, this only supports OpenTelemetry backends configured via
    /// `ExperimentalObservabilityOptions` (from
    /// `experimentalObservability.otel` in turbo.json or via environment
    /// variables/CLI flags). In the future, this may dispatch to different
    /// backends based on the configuration provided.
    pub fn try_init(
        options: &ExperimentalObservabilityOptions,
        token: Option<&turborepo_secret::Credential>,
    ) -> Option<Self> {
        if let Some(otel_options) = options.otel.as_ref() {
            otel::try_init_otel(otel_options, token)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use turborepo_config::{ExperimentalObservabilityOptions, ExperimentalOtelOptions};

    use super::Handle;

    #[test]
    fn try_init_returns_none_when_otel_disabled() {
        let options = ExperimentalObservabilityOptions {
            otel: Some(ExperimentalOtelOptions {
                enabled: Some(false),
                endpoint: Some("https://localhost:4318".to_string()),
                ..Default::default()
            }),
        };

        assert!(Handle::try_init(&options, None).is_none());
    }

    #[test]
    fn try_init_returns_none_when_endpoint_missing() {
        let options = ExperimentalObservabilityOptions {
            otel: Some(ExperimentalOtelOptions {
                enabled: Some(true),
                ..Default::default()
            }),
        };

        assert!(Handle::try_init(&options, None).is_none());
    }
}
