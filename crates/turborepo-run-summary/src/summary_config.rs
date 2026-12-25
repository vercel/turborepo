//! What a run summary needs from a run's resolved options.

use turborepo_types::DryRunMode;

/// The resolved options a run summary reads.
///
/// A run builds this once, so the summary takes plain values instead of the
/// command line's option type.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SummaryConfig {
    /// The dry-run mode, or `None` for a real run.
    pub dry_run: Option<DryRunMode>,
    /// Whether the summary is written to `.turbo/runs`.
    pub should_save: bool,
    /// Whether this is a single-package (non-monorepo) run.
    pub single_package: bool,
    /// Whether the framework is inferred for each workspace.
    pub framework_inference: bool,
    /// Arguments passed through to the tasks this run requested.
    pub pass_through_args: Vec<String>,
}
