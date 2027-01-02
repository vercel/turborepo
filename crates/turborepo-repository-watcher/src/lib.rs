//! Repository state derived from file events: changed packages, file hashes,
//! and changed outputs.
//!
//! The operating-system file watcher lives in `turborepo-filewatch`. These
//! watchers subscribe to its events and derive repository state from them.

#![deny(clippy::all)]
#![allow(clippy::mutable_key_type)]
#![allow(clippy::disallowed_macros)]

mod debouncer;
#[cfg(test)]
mod fresh_equivalence_tests;
pub mod globwatcher;
pub mod hash_watcher;
mod package_changes;
pub mod package_changes_watcher;
pub mod package_watcher;
mod repository_ignore;
mod scm_resource;
mod watch_stack;

pub use package_changes::{PackageChangeEvent, PackageChangesWatcher, RepositoryDiscoveryError};
pub use repository_ignore::RepositoryIgnore;
pub use watch_stack::{WatchStack, WatchStackError};
