//! Setup orchestration shared by setup, run, exec, watch and the shell hook:
//! trusted installation records, strict run authorization and the managed
//! execution environment.

#[cfg(target_os = "macos")]
mod acl;
pub mod authorization;
#[cfg(windows)]
mod dacl;
pub mod managed;
pub mod trust;

pub use managed::{HostEnvironment, ManagedEnvironment, ManagedError, ManagedRun, ManagedTools};
