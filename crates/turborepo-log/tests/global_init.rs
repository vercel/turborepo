//! Integration tests for the global logger lifecycle.
//!
//! Each `tests/*.rs` file is compiled as a separate binary, so the
//! `OnceLock`-based global logger can be tested without conflicting
//! with other test files.

use std::sync::Arc;

use turborepo_log::{Logger, Source, Subsystem, flush, init, log, sinks::collector::CollectorSink};

#[test]
fn full_lifecycle() {
    let collector = Arc::new(CollectorSink::new());

    let early_handle = log(Source::turbo(Subsystem::Cache));
    early_handle.warn("before init").emit();
    assert_eq!(collector.events().len(), 0);

    let early_builder = early_handle.warn("built before init");

    let early_free = turborepo_log::warn(Source::turbo(Subsystem::Cache), "free before init");

    assert!(init(Logger::new(vec![Box::new(collector.clone())])).is_ok());

    let handle = log(Source::turbo(Subsystem::Cache));
    handle.warn("test warning").field("key", "value").emit();
    assert_eq!(collector.events().len(), 1);
    assert_eq!(collector.events()[0].message(), "test warning");

    early_handle.info("now works").emit();
    assert_eq!(collector.events().len(), 2);

    early_builder.emit();
    assert_eq!(collector.events().len(), 3);
    assert_eq!(collector.events()[2].message(), "built before init");

    early_free.emit();
    assert_eq!(collector.events().len(), 4);
    assert_eq!(collector.events()[3].message(), "free before init");

    let result = init(Logger::new(vec![]));
    assert!(result.is_err());

    turborepo_log::warn(Source::turbo(Subsystem::Cache), "free warning").emit();
    assert_eq!(collector.events().len(), 5);

    turborepo_log::info(Source::turbo(Subsystem::Cache), "info").emit();
    turborepo_log::error(Source::turbo(Subsystem::Cache), "error").emit();
    assert_eq!(collector.events().len(), 7);

    flush();
}
