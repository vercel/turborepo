#![allow(clippy::disallowed_macros)]
// miette's derive macro causes false positives for this lint
#![allow(unused_assignments)]
#![allow(clippy::result_large_err)]

pub mod bootstrap;
pub mod change_knowledge;
pub mod change_mapper;
pub mod discovery;
pub mod external_resolution;
pub mod global_deps;
pub mod knowledge;
mod manifest_parser;
pub mod native_tasks;
pub mod package_graph;
pub mod package_json;
pub mod package_manager;
pub mod prune_knowledge;
pub mod relationships;
pub mod repo_description;
pub mod repo_files;
pub mod resolution_diff;
pub mod static_dependencies;
pub mod task_contracts;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod toolchain;
pub mod workspaces;
