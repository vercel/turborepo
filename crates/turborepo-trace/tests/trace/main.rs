//! Integration tests for `turborepo-trace`, compiled as one program.
//!
//! `crates/turborepo-trace/Cargo.toml` sets `autotests = false` and registers
//! this file as the `trace` target: a `.rs` file beside it is a module of this
//! program, not a program of its own, and `support` compiles the helpers once
//! for every module that spawns the harness. A platform gate stays on the
//! tests it covers, so a module compiles the same way it did alone.

mod support;

mod affected;
mod affected_alias;
mod affected_anchors;
mod affected_barrels;
mod affected_base;
mod affected_cargo;
mod affected_changed_exports;
mod affected_configs;
mod affected_cwd_frameworks;
mod affected_depcfg;
mod affected_deps;
mod affected_dynload;
mod affected_entry_paths;
mod affected_env;
mod affected_env_made_require;
mod affected_env_mirror;
mod affected_env_place;
mod affected_env_shared;
mod affected_erase;
mod affected_exports;
mod affected_floor;
mod affected_flow;
mod affected_fwconfig;
mod affected_goanchors;
mod affected_gomod;
mod affected_gonames;
mod affected_governors;
mod affected_loads;
mod affected_loads_declared;
mod affected_lockfile;
mod affected_mocks;
mod affected_names;
mod affected_names_package;
mod affected_names_runner;
mod affected_nextjest;
mod affected_patharg;
mod affected_rustnames;
mod affected_rusttests;
mod affected_scan;
mod affected_scopes;
mod affected_services;
mod affected_shaders;
mod affected_sharedlibs;
mod affected_shell_budget;
mod affected_steering;
mod affected_task_cwd;
mod affected_task_selection;
mod affected_tasks;
mod affected_tmp;
mod affected_tsconfig;
mod affected_vitest_inputs;
mod affected_workflows;
mod affected_xfile;
mod cache_files;
mod lint;
mod location;
mod root_relative;
mod why;
