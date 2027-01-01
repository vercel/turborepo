//! Task-level filtering and affected detection for Turborepo.

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]
#![allow(clippy::disallowed_macros)]

#[cfg(test)]
mod tag_selection_tests;
mod task_change_detector;
mod task_filter;

pub use task_change_detector::*;
pub use task_filter::*;
#[cfg(test)]
pub use turborepo_task_graph::Building;
pub use turborepo_task_graph::TaskNode;
use turborepo_task_graph::{Built, task_has_command};
use turborepo_types::TaskDefinition;

/// TaskGraph specialized with Turborepo task definitions.
pub type TaskGraph<S = Built> = turborepo_task_graph::TaskGraph<S, TaskDefinition>;

/// Error returned while resolving task filters.
#[derive(Debug)]
pub enum Error {
    Scm(turborepo_scm::Error),
    Scope(Box<turborepo_scope::ResolutionError>),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Scm(error) => error.fmt(f),
            Self::Scope(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Scm(error) => Some(error),
            Self::Scope(error) => Some(error.as_ref()),
        }
    }
}

impl From<turborepo_scm::Error> for Error {
    fn from(error: turborepo_scm::Error) -> Self {
        Self::Scm(error)
    }
}

impl From<turborepo_scope::ResolutionError> for Error {
    fn from(error: turborepo_scope::ResolutionError) -> Self {
        Self::Scope(Box::new(error))
    }
}
