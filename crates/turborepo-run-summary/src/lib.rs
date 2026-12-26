//! Run summary tracking and reporting for Turborepo.
//!
//! This crate provides types and traits for tracking task execution
//! and generating run summaries.
#![allow(clippy::disallowed_macros)]

mod duration;
mod execution;
mod global_hash;
pub mod observability;
mod scm;
mod summary_config;
mod task;
mod task_factory;
mod tracker;

pub use duration::TurboDuration;
pub use execution::{
    ExecutionSummary, ExecutionTracker, SummaryState, TaskState, TaskSummaryInfo, TaskTracker,
};
pub use global_hash::{GlobalEnvConfiguration, GlobalEnvVarSummary, GlobalHashSummary};
pub use observability::Handle as ObservabilityHandle;
pub use scm::SCMState;
pub use summary_config::SummaryConfig;
pub use task::{
    SharedTaskSummary, SinglePackageTaskSummary, TaskCacheSummary, TaskEnvConfiguration,
    TaskEnvVarSummary, TaskExecutionSummary, TaskSummary, TaskSummaryTaskDefinition,
};
pub use task_factory::{Error as TaskFactoryError, TaskSummaryFactory};
pub use tracker::{
    Error, RunReport, RunSummary, RunTracker, ScmStatePrefetch, SinglePackageRunSummary,
};
pub use turborepo_log::{CacheOutcome, CacheSource};
