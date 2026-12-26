//! Integration tests for the `turbo` CLI, compiled as one program.
//!
//! `crates/turborepo/Cargo.toml` sets `autotests = false` and registers this
//! file as the `cli` target. A test that needs its own process gets an explicit
//! `[[test]]` entry there instead of living in this program.

// A feature gate only applies at the crate root, so the one the Windows
// cancellation and process parity modules need lives here instead of beside
// the tests.
#![cfg_attr(windows, feature(windows_process_extensions_show_window))]

#[path = "../common/mod.rs"]
mod common;

mod absolute_path_error_test;
mod affected_head_test;
mod affected_rdeps_test;
mod affected_test;
mod allow_no_root_turbo_test;
mod bad_turbo_json_test;
mod big_status_test;
mod boundaries;
mod bun_patch_caching;
mod cargo_workspace_test;
mod closed_pipe_test;
mod colocated_task_logs_test;
mod command_bin_test;
mod command_config_test;
mod command_devtools_test;
mod command_docs_test;
mod command_generate_test;
mod command_get_mfe_port_test;
mod command_link_test;
mod command_logout_test;
mod command_ls_test;
mod command_query_test;
mod command_scan_test;
mod command_telemetry_test;
mod command_test;
mod completion;
mod config_test;
mod daemon_test;
mod dry_json;
mod dry_run_test;
mod edit_turbo_json;
mod engines_test;
mod exec;
mod exec_managed_test;
mod executable_permissions;
mod experimental_otel_test;
// Give libtest a distinct filter: `trace_test::` also matches
// `turbo_trace_test::`.
#[path = "trace_test.rs"]
mod experimental_trace_test;
mod filter_run_test;
mod final_hash_contract;
mod find_correct_turbo_test;
mod find_turbo_test;
mod framework_inference_test;
mod generate_foreground_test;
mod gitignored_inputs_test;
mod global_command_test;
mod global_deps_test;
mod global_env_test;
mod global_inputs_test;
mod globs_test;
mod go_workspace_test;
mod graceful_shutdown_test;
mod graph_test;
mod infer_pkg_test;
mod info;
mod interactive_test;
mod invalid_package_json_test;
mod jsonc_test;
mod lockfile_new_package_test;
mod ls;
mod managed_info_exits;
mod managed_run_capabilities_test;
mod managed_run_pin_test;
mod managed_run_selection_test;
mod missing_tasks_test;
mod no_args_test;
mod no_root_turbo_test;
mod package_manager_test;
mod path_with_spaces_test;
mod pkg_inference_test;
mod pkg_task_entry_test;
mod process_launcher_test;
mod profile_test;
mod prune_test;
mod query;
mod query_experimental_ci_test;
mod query_plan_test;
mod query_scriptless_tasks_test;
mod query_tag_filters_test;
mod query_tag_metadata_test;
mod query_test;
mod relationship_projection_contract;
mod repository_bootstrap_test;
mod run_logging;
mod run_summary;
mod saved_credential_egress;
mod setup;
mod setup_cancellation_test;
mod setup_ci;
mod setup_git;
mod setup_lock_affected_test;
mod setup_run_ecosystems;
mod setup_run_journey;
mod setup_windows_cancellation_test;
mod shell_hook_test;
mod shell_hook_windows_test;
mod shim_errors_test;
mod single_package_dry_run_test;
mod single_package_graph_test;
mod single_package_run_test;
mod single_package_with_deps_test;
mod stdin_eof_startup_test;
mod strict_env_vars;
mod structured_logging;
mod task_command_test;
mod task_entrypoints_test;
mod task_filter_package_scope_test;
mod telemetry_close_test;
mod toolchain_scope_test;
mod trace_task_definitions_test;
mod tui_test;
mod turbo_trace_test;
mod unnamed_packages_test;
mod untracked_scoping_test;
mod uv_workspace_test;
mod watch_test;
mod windows_exec_parity_test;
mod windows_process_parity_test;
