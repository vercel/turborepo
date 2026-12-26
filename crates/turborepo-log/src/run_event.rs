//! Typed run-domain events carried beside log and task lifecycle events.
//!
//! Producers emit these through
//! [`Logger::run_event`](crate::Logger::run_event); sinks receive them in
//! [`LogSink::run_event`](crate::LogSink::run_event).

use std::sync::Arc;

use serde::Serialize;

use crate::{Logger, logger::SinkRegistration, sink::LogSink};

/// Whether a cache lookup found an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum CacheOutcome {
    /// An entry was found and restored.
    Hit,
    /// No entry was found.
    Miss,
}

/// Which cache answered a lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum CacheSource {
    /// The local filesystem cache.
    Local,
    /// The remote cache.
    Remote,
}

/// How a task ended, as recorded by the run summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskOutcome {
    /// The task ran and succeeded.
    Success {
        /// The task's exit code.
        exit_code: i32,
    },
    /// The task's result came from the cache.
    CacheHit,
    /// The task ran and failed.
    Failed {
        /// The task's exit code, when one was observed.
        exit_code: Option<i32>,
        /// The failure message shown to the user.
        error: String,
    },
    /// The task was stopped without producing an execution result.
    Canceled,
    /// The task was only checked for cache existence in a dry run.
    DryRun,
}

/// One typed event in a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEvent {
    /// A task started executing.
    TaskStarted {
        /// The task identifier, as used in task output and lifecycle events.
        task: String,
    },
    /// A task reached its terminal outcome.
    TaskFinished {
        /// The task identifier.
        task: String,
        /// How the task ended.
        outcome: TaskOutcome,
    },
    /// A cache store resolved a lookup.
    CacheLookup {
        /// The artifact hash looked up.
        hash: String,
        /// Which cache answered the lookup.
        source: CacheSource,
        /// Whether the lookup found an entry.
        outcome: CacheOutcome,
        /// The cached task duration, or zero for a miss.
        duration: u64,
    },
}

/// A handle for emitting run events to a logger's sinks.
#[derive(Clone, Debug)]
pub struct RunEventSender {
    logger: Arc<Logger>,
}

impl RunEventSender {
    /// Wrap a logger as a run-event stream.
    pub fn new(logger: Arc<Logger>) -> Self {
        Self { logger }
    }

    /// The logger behind this stream.
    pub fn logger(&self) -> Arc<Logger> {
        Arc::clone(&self.logger)
    }

    /// Dispatch an event to every registered sink.
    pub fn emit(&self, event: RunEvent) {
        self.logger.run_event(&event);
    }

    /// Attach a sink for the lifetime of the returned registration.
    pub fn add_sink(&self, sink: Arc<dyn LogSink>) -> SinkRegistration {
        self.logger.add_sink(sink)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn cache_vocabulary_serializes_as_the_wire_values() {
        for (value, expected) in [
            (CacheOutcome::Hit, json!("HIT")),
            (CacheOutcome::Miss, json!("MISS")),
        ] {
            assert_eq!(serde_json::to_value(value).unwrap(), expected);
        }
        for (value, expected) in [
            (CacheSource::Local, json!("LOCAL")),
            (CacheSource::Remote, json!("REMOTE")),
        ] {
            assert_eq!(serde_json::to_value(value).unwrap(), expected);
        }
    }
}
