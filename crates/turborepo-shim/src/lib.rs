//! Shim for invoking the correct turbo binary version.
//!
//! This crate handles the logic for finding and executing the correct version
//! of turbo based on the repository configuration. It supports:
//!
//! - Finding locally installed turbo in node_modules
//! - Handing off to the correct local turbo version
//! - Falling back to the global turbo when no local version is found
//!
//! `plan` decides what an invocation should do; `turborepo-cli` carries the
//! returned plan out.

mod args;
pub mod capabilities;
mod local_turbo_config;
mod local_turbo_state;
pub mod managed_run;
pub mod run;

// Re-exports
pub use args::{GlobalFlags, STARTUP_PATHS, STARTUP_SWITCHES, ShimArgs};
pub use local_turbo_state::turbo_version_has_shim;
pub use run::{
    Error, HandOffKind, INVOCATION_CWD_ENV_VAR, INVOCATION_DIR_ENV_VAR, Plan, PlanError,
    PlanResult, UpdateCheck, plan,
};
use turborepo_dirs::ConfigDirs;

/// Startup state the shim hands to the CLI when it runs this binary in-process.
///
/// This replaces handing state down through the process environment: the
/// config-directory overrides resolved once at startup, and the global-install
/// warning the CLI re-emits after its logger is ready.
#[derive(Debug, Clone, Default)]
pub struct Handoff {
    config_dirs: ConfigDirs,
    global_warning: Option<String>,
}

impl Handoff {
    /// Builds a handoff from the resolved config directories and an optional
    /// global-install warning.
    pub fn new(config_dirs: ConfigDirs, global_warning: Option<String>) -> Self {
        Self {
            config_dirs,
            global_warning,
        }
    }

    /// The config-directory overrides resolved at startup.
    pub fn config_dirs(&self) -> &ConfigDirs {
        &self.config_dirs
    }

    /// The global-install warning to re-emit once logging is initialized, if
    /// the shim selected the globally installed turbo.
    pub fn global_warning(&self) -> Option<&str> {
        self.global_warning.as_deref()
    }
}
