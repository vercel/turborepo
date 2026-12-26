//! Repository state derived from file events: changed packages, file hashes,
//! and changed outputs.
//!
//! The operating-system file watcher lives in `turborepo-filewatch`. These
//! watchers subscribe to its events and derive repository state from them.
//!
//! It's important to note that when implementing a watcher, you should aim to
//! make file change event processing as fast as possible. There should be
//! almost no slow code in the main event loop. Otherwise, the receiver will lag
//! behind, and return a `Lagged` event.
//!
//! A common pattern that we use to avoid lag is having a separate event thread
//! that processes events and accumulates them into a data structure, say a
//! `Trie` for changed files, or a `HashSet` for changed packages. From there, a
//! second thread is responsible for actually taking that accumulated data and
//! processing it. This second thread can do slower tasks like executing a run
//! or mapping files to changed packages. It can either be parked and awoken
//! using `tokio::sync::Notify` or it can run periodically using
//! `tokio::time::interval`.

#![deny(clippy::all)]
#![allow(clippy::mutable_key_type)]
#![allow(clippy::disallowed_macros)]

mod debouncer;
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
