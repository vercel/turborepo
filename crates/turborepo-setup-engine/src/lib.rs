//! Setup orchestration shared by setup, run, exec, watch and the shell hook:
//! trusted installation records, strict run authorization, the managed
//! execution environment, and setup's provisioning, planning, and checks.

#![allow(clippy::result_large_err)]

#[cfg(target_os = "macos")]
mod acl;
pub mod authorization;
#[cfg(windows)]
mod dacl;
pub mod managed;
pub mod setup;
pub mod trust;

pub use managed::{HostEnvironment, ManagedEnvironment, ManagedError, ManagedRun, ManagedTools};
