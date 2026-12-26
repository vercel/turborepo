//! Integration tests for the command-line crate.

pub use turborepo_testkit::check_json_output;

mod boundaries;
mod exec;
mod exec_managed_test;
mod setup;
mod setup_git;
mod setup_run_ecosystems;
mod setup_run_journey;
mod shell_hook_test;
mod shell_hook_windows_test;
