//! Integration tests for `turborepo-trace-store`, compiled as one program.
//!
//! `crates/turborepo-trace-store/Cargo.toml` sets `autotests = false` and
//! registers this file as the `store` target: a `.rs` file beside it is a
//! module of this program, not a program of its own, and `support` compiles the
//! synthetic monorepo once for every module that builds on it. A platform gate
//! stays on the test it covers, so a module compiles the same way it did alone.

mod support;

mod artifact;
mod bound_specs;
mod compose;
mod cutoff;
mod env_registry;
mod lockfile_importer;
mod noop_fixed_point;
mod output_listings;
mod output_package;
mod proptest_regressions;
mod reuse;
mod shared_hubs;
mod tasks_refresh;
mod types_fallback;
mod untrusted_store;
mod workspace_link;
mod written_paths;
